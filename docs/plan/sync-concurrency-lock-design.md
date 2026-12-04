# sync 并发与锁设计（下一阶段任务）

> 日期：2026-12-04
> 基线：main（v0.5.0 + fix sync + sync-issues-and-fixes 合入）
> 来源：`sync-issues-and-fixes.md` I-10 当时以"文档声明"搁置；本文将其升级为正式设计任务，
> 并补充调查中发现的更严重交叠缺陷（mirror 删除在途 `.part`、Windows 文件锁 noop）。
> 范围：`src/sync.rs`、`src/transfer.rs`、`src/manifest.rs`、`src/utils.rs`、`src/config.rs`、`src/known_hosts.rs`

## 1. 现状盘点（共享写点）

| # | 共享资源 | 位置 | 现有保护 | 缺口 |
|---|---|---|---|---|
| C-1 | 远端 manifest `.ssh-wrapper-sync.json` | `sync.rs write_remote_manifest` | 写 `<manifest>.tmp` + rename | tmp 名固定、无进程间互斥、无冲突检测 |
| C-2 | 远端上传断点 `{target}.part` / `.part.meta` | `transfer.rs temporary_remote_path` | resume meta 弱校验 | 名固定，双进程同目标上传互相踩流 |
| C-3 | 远端文件树（mirror 删除） | `sync.rs read_remote_file_set/mirror_deletes` | `--allow-delete` 人工闸门 | 过滤只排 `*.tmp`，**不排 `*.part*`** → 会删并发进程在途文件 |
| C-4 | swap 暂存/备份目录 `.ssh-wrapper-new.<sha>` / `-prev` | `bundle.rs deploy` | 脚本失败时 rm -rf | kill -9 残留无人回收；双 deploy 交叠未定义 |
| C-5 | 本地 `config.json` 重写（密码迁移） | `config.rs MigrationLock` | flock | `utils::lock_file_exclusive` 在 `cfg(not(unix))` 是 **noop**，Windows 无保护 |
| C-6 | 本地 `known_hosts.json` / `secrets.json` | `known_hosts.rs save_store`、`utils::write_private_file` | tmp+rename 原子 | 无锁 read-modify-write（丢更新）；`with_extension("tmp")` 名字固定 |
| C-7 | daemon 启停 | `daemon.rs DaemonStartLock` | flock | 同 C-5 的 Windows noop |

## 2. 触发场景分析

### 2.1 AI agent 使用（高频、非人类节奏）

- **A1 并行子任务**：agent 同时派发 `sync bundle <p>` 与 `sync incremental <p>`（或两个 profile 指向同一 remoteRoot）。
  后果链：双方各自读到旧 `previous` → C-1 同名 `.tmp` 互踩 → 后发布者把错误基线写回；
  bundle swap 把 root rename 走后，incremental 的 fd 仍写旧 inode → 文件"消失"；incremental 的 mirror 又把 bundle 在途 `.part` 删掉（C-3）→ bundle 上传失败。
- **A2 超时盲目重试**：agent shell 超时 ≠ 本地进程被杀。重试形成同 profile 双进程，进入 A1 全部后果，且第二进程对用户/agent 不可见。
- **A3 跨机器**：CI runner 与开发机 agent 共用 profile。本地互斥无效，必须远端可见的机制（lease 或 CAS）。
- **A4 agent 无法消化含糊错误**：当前冲突表现为随机 rename/remove 失败信息，agent 倾向原样重试 → 放大损坏。需要稳定的错误码与"重试是否安全"的指引。

### 2.2 旧进程未释放（kill -9 / 崩溃 / 断电）

- **L1 本地锁**：flock 随进程死亡自动释放——因此本地互斥应选 flock 语义而非 pidfile（pidfile 有 stale 死锁问题）。Windows 需 LockFileEx 等价语义（进程句柄关闭即释放）。
- **L2 远端残留**：`.tmp`、`.part(.meta)`、`.ssh-wrapper-new.<sha>` 无人回收。下次 mirror 的删除集与残留纠缠（见 C-3）；swap 残留占盘。
- **L3 远端 lease**：若引入远端锁文件，被 kill 的持有者不会自动释放 → lease 必须带 TTL 与抢占规则 + 人工 `--break-lock` 出路。
- **L4 半途 manifest**：rename 已保证 manifest 本体原子，但"写对了却是**陈旧基线**"（崩溃前读的 previous，恢复后才写）仍可能标记已删除/未上传的文件为存在 → 需要写前重读校验缩小窗口。

## 3. 设计目标 / 非目标

目标：同机双进程互斥（G1）；跨机冲突可检测、不静默损坏（G2）；崩溃残留有自动或有界回收（G3）；agent 拿到可判定的错误码（G4）；Windows 上锁真正生效（G5）。
非目标：不提供跨机严格互斥的分布式共识（lease+CAS 只是尽力而为）；不支持两活跃 writer 合并（冲突即中止）；不引入服务端组件。

## 4. 方案

### S-A（P0）本地 profile 互斥锁

- 锁文件 `<config dir>/locks/sync-<profile>.lock`；`sync`（全部 mode）执行前 `LOCK_EX|LOCK_NB` 获取，占用即报错退出（不阻塞——agent 重试节奏下阻塞会堆进程）。
- 错误语义：`{"error":"sync-lock-held","profile":"mtl","hint":"another sync is running (or a stale process); check 'sync status'"}`；退出码新增 `4 = 并发冲突`（区别于 1=一般错误）。
- 实现：unix 走现有 flock；**Windows 补 `LockFileEx`（LCK_EXCLUSIVE|LCK_FAIL_IMMEDIATELY，经 windows-sys，dev 依赖走 `cfg(windows)`，与 interprocess 同层）**。`utils::lock_file_exclusive/_nb` 提供跨平台门面，`MigrationLock`/`DaemonStartLock`/known_hosts 顺带修复（G5）。
- 纯函数 + 单测：锁路径派生（profile 名净化，参照 daemon socket 名替换规则）。

### S-B（P0）temp 命名唯一化 + mirror 排除修复

- `write_remote_manifest`：`<manifest>.<pid>.<unix-ms>.tmp`。双进程不再互踩同一 tmp；发布语义不变。
- `read_remote_file_set` 过滤补 `*.part`、`*.part.meta`（修 C-3：mirror 不再杀在途上传）。残留 `.part*` 的回收交给 S-E，不靠 mirror 误伤。
- 单测：过滤函数提纯 `is_remote_scratch(name) -> bool`，覆盖全部排除项。

### S-C（P1）manifest 写前冲突检测（跨机 CAS 近似）

- `previous` 读取时记录 `remoteFingerprint = (size, mtime)`（SFTP metadata 已有）。
- `write_remote_manifest` 前重读指纹：变化 → 中止，错误 `{"error":"sync-baseline-changed",...}`（退出码 4）。窗口缩小到"重读与 rename 之间"，跨机场景从"静默损坏"降为"可检测失败"。
- 局限（文档化）：SFTP 无真 CAS；两进程同时通过检查仍可能后写覆盖先写——由 S-D lease 进一步收窄。

### S-D（P1）远端 lease 锁（尽力而为）

- `<remoteRoot>/.ssh-wrapper-sync.lock`：内容 `{holder, host, pid, ts, nonce}`；用 SFTP `CREATE|EXCL` 抢（已存在即失败）。
- TTL：默认 30 min（profile 可配 `lockTtlSecs`）。存在且未过期 → 报错并回显 holder；过期 → 允许抢占（重写内容 + nonce 复核）。释放 = 删除自己 nonce 的文件（nonce 不符则不删，防误删他人 lease）。
- `--break-lock`：显式人工破锁；`sync status` 回显 lease 状态。
- kill -9 的持有者由 TTL 兜底（L3）。

### S-E（P1）残留回收

- 远端：`write_remote_manifest` 与 deploy 前顺带 best-effort 删除同 profile 名下、mtime 超 TTL 的 `<manifest>.*.tmp` / `.ssh-wrapper-new.*` / `.ssh-wrapper-prev.*`（非 keep_prev 时）/ `*.part*`；只删带自身命名空间前缀的条目，绝不碰业务文件。
- 本地：启动时清扫 `%TEMP%`/`/tmp` 下 `ssh-wrapper-bundle-*` 且超 24h 者（当前只有正常路径清理，L2 的本地半边）。
- 阈值常量 + 纯函数（`is_stale_scratch(name, now_ms, ttl)`）便于单测。

### S-F（P2）agent 面向输出

- `--json` 下错误统一 `{"error": <code>, ...details}`；文档化 `4=并发冲突可等待重试 / 1=其他`。
- `sync status` 增列：本地锁、远端 lease、残留 scratch 文件数。
- AGENTS.md 增加 agent 守则：同 profile 串行；shell 超时后先 `sync status` 再重试。

## 5. 分阶段与验收

| 阶段 | 内容 | 涉及 | 验收 |
|---|---|---|---|
| P0 | S-A 本地锁（含 Windows 真实化）+ S-B | utils/sync/config/daemon/known_hosts | 双终端同 profile：第二个立刻 exit 4；Windows 交叉验证；mirror 不再删 `.part`；新增纯函数单测 |
| P1 | S-C + S-D + S-E | sync/bundle | 跨机模拟（两机共用 remoteRoot）：基线漂移可检测；lease 抢占/过期/破锁路径手工验证；残留有界 |
| P2 | S-F | sync/main/AGENTS.md | JSON 错误码稳定；status 信息完整 |

## 6. 风险与开放问题

- SFTP `CREATE|EXCL` 在个别 server 实现上语义宽松 → lease 是"尽力而为"，S-C 的指纹检测是必要补位而非可选。
- lease 抢占与 S-C 重读之间存在理论竞态（两进程同时判过期）；接受（G2 是"可检测不损坏"，lease 把概率窗口压到秒级）。
- Windows LockFileEx 与网络盘（SMB 映射的 config dir）行为差异需一次实测；必要时锁文件降级为 O_EXCL create + TTL 的保守方案。
- `.part` resume 与并发命名空间化后，跨进程续传失效——视为正确行为（跨进程续传本就是 C-2 的事故源）。
