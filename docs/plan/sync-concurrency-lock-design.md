# sync 并发与锁设计（已评审并落地）

> 日期：2026-12-04
> 基线：main（v0.5.0 + fix sync + sync-issues-and-fixes 合入）
> 来源：`sync-issues-and-fixes.md` I-10 当时以"文档声明"搁置；本文将其升级为正式设计任务，
> 并补充调查中发现的更严重交叠缺陷（mirror 删除在途 `.part`、Windows 文件锁 noop）。
> 范围：`src/sync.rs`、`src/transfer.rs`、`src/manifest.rs`、`src/utils.rs`、`src/config.rs`、
> `src/known_hosts.rs`、`src/bundle.rs`、`src/error.rs`、`src/main.rs`

## 0. 评审结论与决策修订

初版设计方向正确（本地互斥 → 跨机可检测 → 崩溃可恢复 → agent 可判定），但存在 6 处自相矛盾或
落地缺口，均已在本版修正。以下为**已定稿决策**，后续实现以本节为准：

| # | 初版问题 | 定稿决策 |
|---|---|---|
| D-1 | S-A 要求"全部 mode 加排他锁"，但 S-F 又要求超时后先跑 `sync status`，两者互斥 | `status` 是只读诊断，**不获取本地排他锁、不获取远端 lease**；仅探测并回显锁/lease 状态。除 `status` 外的模式才加锁 |
| D-2 | 初版把 Windows `LockFileEx` 依赖写成"dev 依赖" | 锁是运行时能力，不能用 dev-dependency。本实现直接在 `cfg(windows)` 下绑定 kernel32 `LockFileEx/UnlockFileEx`，避免新增依赖层（等价语义，进程句柄关闭即释放） |
| D-3 | S-B 标题写"temp 命名唯一化"，但只改了 manifest tmp；`.part` 是否命名空间化前后矛盾 | **manifest/原子写 tmp 唯一化**（`<name>.<pid>.<ms>.tmp`）；`.part`/`.part.meta` 保持**固定名**以保留续传语义，其并发安全由 D-4 的单写者保证，并由 mirror 过滤保证不被误删。不做 `.part` 命名空间化 |
| D-4 | 远端 lease 无续租，30 min 可能短于大 bundle | lease 默认 TTL 30 min、profile 可配 `lockTtlSecs`；在**上传前、deploy 前、写 manifest 前**按 nonce 校验后刷新 `ts`。超长单步操作应调大 TTL（文档化为已知边界） |
| D-5 | S-C 用 `(size, mtime)` 作指纹，SFTP mtime 精度可能只有秒，同尺寸同秒会漏检 | 指纹改为**manifest 内容 SHA-256**（读取时计算、写前重读比较）；`None↔Some` 也算变化。比元数据指纹更准且成本可忽略 |
| D-6 | S-E 复用 30 min 锁 TTL 删 `.part`/staging，可能误删慢速在途任务 | 引入独立常量：远端 scratch TTL = 6 h、本地 bundle 临时目录 = 24 h；远端回收**仅在持有 lease 时执行**，且只匹配本工具命名空间 |
| D-7 | 错误码/退出码缺少基础设施说明；`AppError` 是纯字符串，`main` 一律 exit 1 | `AppError` 升级为携带 `code`/`exit_code`/`details`/`suppressed`；`main` 按 `exit_code` 退出；`--json` 下错误以结构化 JSON 写到 stderr |
| D-8 | 只提 `write_remote_manifest` 的原子性，bundle 直写 manifest/BUILD_INFO 仍非原子 | 统一 `transfer::upload_bytes_atomic`（唯一 tmp + rename，含无 POSIX overwrite 的回退），bundle 与 sync 共用 |
| D-9 | lease 文件本身未从 mirror/bundle 扫描排除 | `is_remote_scratch` 显式排除 `.ssh-wrapper-sync.lock`、manifest、BUILD_INFO、`*.tmp`、`*.part`、`*.part.meta`、`.ssh-wrapper-new.*`/`-prev.*` 与 `.git` |
| D-10 | 锁粒度未说明 | 本地锁 key = `profile`；远端 lease key = 规范化后的 `remoteRoot`。两 profile 共用同一 root 时本地锁不互斥，由远端 lease 兜底；同 profile 天然只有一个 root |
| D-11 | `--break-lock` 的确认语义不清 | `--break-lock` 本身即人工显式确认（不再额外要求交互 `--yes`）；执行时先删除旧 lease 再按正常流程抢占，并在 `status`/错误详情回显旧 holder |
| D-12 | dry-run 是否持锁未定义 | `--dry-run` 为只读，**不持远端 lease、不持本地锁**；但 mirror dry-run 的删除集可能与真实并发运行略有偏差，文档化接受 |

## 1. 现状盘点（共享写点）

| # | 共享资源 | 位置 | 现有保护 | 缺口 |
|---|---|---|---|---|
| C-1 | 远端 manifest `.ssh-wrapper-sync.json` | `sync.rs write_remote_manifest`、`bundle.rs deploy` | 写 `<manifest>.tmp` + rename；bundle 直写（非原子） | tmp 名固定、无进程间互斥、无写前冲突检测；bundle 路径非原子 |
| C-2 | 远端上传断点 `{target}.part` / `.part.meta` | `transfer.rs temporary_remote_path` | resume meta 弱校验 | 名固定；双进程同目标上传互相踩流（由本地锁/lease 排除） |
| C-3 | 远端文件树（mirror 删除） | `sync.rs read_remote_file_set/mirror_deletes` | `--allow-delete` 人工闸门 | 过滤只排 `*.tmp`，**不排 `*.part*`** → 会删并发进程在途文件 |
| C-4 | swap 暂存/备份目录 `.ssh-wrapper-new.<sha>` / `-prev` | `bundle.rs deploy` | 脚本失败时 rm -rf | kill -9 残留无人回收；双 deploy 交叠由 lease 排除 |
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

- **L1 本地锁**：flock / LockFileEx 随进程句柄关闭自动释放——因此本地互斥应选内核锁语义而非 pidfile（pidfile 有 stale 死锁问题）。
- **L2 远端残留**：`.tmp`、`.part(.meta)`、`.ssh-wrapper-new.<sha>` 无人回收。下次 mirror 的删除集与残留纠缠（见 C-3）；swap 残留占盘。
- **L3 远端 lease**：若引入远端锁文件，被 kill 的持有者不会自动释放 → lease 必须带 TTL 与抢占规则 + 人工 `--break-lock` 出路。
- **L4 半途 manifest**：rename 已保证 manifest 本体原子，但"写对了却是**陈旧基线**"（崩溃前读的 previous，恢复后才写）仍可能标记已删除/未上传的文件为存在 → 需要写前重读校验缩小窗口。

## 3. 设计目标 / 非目标

目标：同机双进程互斥（G1）；跨机冲突可检测、不静默损坏（G2）；崩溃残留有自动或有界回收（G3）；
agent 拿到可判定的错误码（G4）；Windows 上锁真正生效（G5）。
非目标：不提供跨机严格互斥的分布式共识（lease+CAS 只是尽力而为）；不支持两活跃 writer 合并（冲突即中止）；
不引入服务端组件；不做 `.part` 跨进程命名空间化（D-3）。

## 4. 方案

### S-A（P0）本地 profile 互斥锁

- 锁文件 `<config dir>/locks/sync-<profile>.lock`；profile 名用 `utils::sanitize_component` 净化
  （非 `[A-Za-z0-9_-]` 替换为 `-`）。
- 除 `status` 外的全部 mode 在执行前 `LOCK_EX|LOCK_NB` 获取；占用即报错退出（不阻塞——agent 重试节奏下阻塞会堆进程）。
- 错误语义：`{"error":"sync-lock-held","profile":"mtl","hint":"another sync is running (or a stale process); check 'sync status'"}`；
  退出码 `4 = 并发冲突`（区别于 `1 = 一般错误`）。
- 实现：`utils::FileLockGuard` 提供跨平台门面（`try_acquire`/`acquire_blocking`）。
  unix 用 flock；windows 用 kernel32 `LockFileEx`（`LOCKFILE_EXCLUSIVE_LOCK|LOCKFILE_FAIL_IMMEDIATELY`，
  直接 FFI，不新增依赖）+ `UnlockFileEx`。`MigrationLock`/`DaemonStartLock`/`known_hosts` 共用该实现（G5）。
- `status` 只读：不获取锁，仅探测锁文件是否被占用并回显（D-1）。

### S-B（P0）原子写 temp 唯一化 + mirror 排除修复

- 统一 `transfer::upload_bytes_atomic`：`<target>.<pid>.<unix-ms>.<serial>.tmp` + rename；
  rename 失败（服务端不支持 overwrite rename）时 remove 目标后重试。`write_remote_manifest` 与 bundle 的
  manifest/BUILD_INFO 写入全部走该函数（D-8）。serial 为进程内自增，避免同毫秒碰撞。
- `read_remote_file_set` 用纯函数 `is_remote_scratch(relative) -> bool` 过滤（D-9）：
  manifest、BUILD_INFO、`.ssh-wrapper-sync.lock`、`*.tmp`、`*.part`、`*.part.meta`、
  `.ssh-wrapper-new.*`、`.ssh-wrapper-prev.*`、`.git`。mirror 不再杀在途上传（修 C-3）。
- `.part`/`.part.meta` 保持固定名，续传语义不变（D-3）；并发互斥由 S-A/S-D 保证。
- 单测：`is_remote_scratch` 覆盖全部排除项与业务文件反例；原子 tmp 名含 pid 且逐次不同。

### S-C（P1）manifest 写前冲突检测（跨机 CAS 近似）

- `read_remote_manifest` 同时返回 `manifestFingerprint = sha256(raw bytes)`（无 manifest → `None`）。
- `write_remote_manifest` 前重读指纹：`Some↔None` 或 hash 不等 → 中止，错误
  `{"error":"sync-baseline-changed",...}`（退出码 4）。窗口缩小到"重读与 rename 之间"。
- 局限（文档化）：SFTP 无真 CAS；两进程同时通过检查仍可能后写覆盖先写——由 S-D lease 进一步收窄。

### S-D（P1）远端 lease 锁（尽力而为）

- `<remoteRoot>/.ssh-wrapper-sync.lock`：内容 `{holder, host, pid, tsMs, ttlSecs, nonce}`；
  用 SFTP `CREATE|EXCL` 抢（已存在即失败）。
- TTL：默认 30 min（profile 可配 `lockTtlSecs`）。存在且未过期 → 报错 `sync-lease-held` 并回显 holder；
  过期 → 覆盖写入新 nonce，**随后回读校验 nonce 归属**，不符则退避报冲突。
- 续租：上传前、deploy 前、写 manifest 前，读取校验 nonce 后重写 `tsMs`（D-4）。
- 释放：读取并校验 nonce，仅删除自己持有的 lease（nonce 不符不删，防误删他人）。
- `--break-lock`：显式人工破锁（D-11）；`sync status` 回显 lease 状态与是否过期。
- kill -9 的持有者由 TTL 兜底（L3）。lease 文件本身已从 mirror/bundle 扫描排除（D-9）。

### S-E（P1）残留回收

- 远端（仅在持有 lease 时，D-6）：删除超 `SCRATCH_TTL_MS = 6h` 的
  `<manifest>.*.tmp` / `*.part` / `*.part.meta`（仅本工具命名空间）。staging 下的
  `.ssh-wrapper-new.*` / `.ssh-wrapper-prev.*`（非 keep_prev 时）由 `bundle::deploy` 用
  `find -maxdepth 1 -mmin +N -exec rm -rf` 在本次 deploy 前清理。
- 本地：`sync` 启动时清扫 `%TEMP%`/`/tmp` 下 `ssh-wrapper-bundle-*` 且超 `LOCAL_TEMP_TTL_MS = 24h` 者。
- 阈值常量 + 纯函数 `is_stale_scratch(name, mtime_ms, now_ms, ttl_ms)` 便于单测；绝不匹配业务文件。

### S-F（P2）agent 面向输出

- `--json` 下错误统一 `{"error": <code>, "message": ..., ...details}`（stderr），
  退出码 `4=并发冲突可等待重试 / 1=其他`。
- `sync status` 增列 `concurrency`：`localLockHeld`、`localLockPath`、`remoteLease{holder,host,pid,acquiredAtMs,expiresAtMs,expired}`、`staleScratch`。
- AGENTS.md 增加 agent 守则：同 profile 串行；`shell` 超时后先 `sync status`，再决定是否重试；收到 exit 4 不要原样立即重试。

## 5. 分阶段与验收

| 阶段 | 内容 | 涉及 | 验收 |
|---|---|---|---|
| P0 | 错误码基础设施 + S-A 本地锁（含 Windows 真实化）+ S-B | error/utils/sync/config/daemon/known_hosts/transfer | 双终端同 profile：第二个立刻 exit 4；Windows 交叉验证；mirror 不再删 `.part`；纯函数单测通过 |
| P1 | S-C + S-D + S-E | sync/transfer/bundle | 跨机模拟（两机共用 remoteRoot）：基线漂移可检测；lease 抢占/过期/破锁路径手工验证；残留有界 |
| P2 | S-F | sync/main/AGENTS.md | JSON 错误码稳定；status 信息完整 |

## 6. 风险与开放问题

- SFTP `CREATE|EXCL` 在个别 server 实现上语义宽松 → lease 是"尽力而为"，S-C 的指纹检测是必要补位而非可选。
- lease 抢占与 S-C 重读之间存在理论竞态（两进程同时判过期）；接受（G2 是"可检测不损坏"，lease 把概率窗口压到秒级）。
- Windows `LockFileEx` 与网络盘（SMB 映射的 config dir）行为差异需一次实机验证；若失败，可退化为 O_EXCL create + TTL 的保守方案。
- lease 续租只发生在检查点，不设后台心跳：单个超长操作（如数十 GB 包上传）可能超过 TTL。应通过 `lockTtlSecs` 调大 TTL，或在未来引入心跳。
- `.part` 保持固定名：跨进程续传在**单写者互斥**前提下是安全的（meta 校验 size/mtime/chunk），但与"两个活进程同时续传"不兼容——后者本就被 S-A/S-D 禁止，属正确行为。

## 7. 实现落地对照

| 内容 | 代码位置 |
|---|---|
| 稳定错误码 / 退出码 / JSON 详情 | `error.rs`（`AppError::{coded,conflict,with_detail,suppressed,to_json}`）、`main.rs` |
| 跨平台内核锁 + RAII | `utils::FileLockGuard`、`try_lock_file_exclusive`、`win_lock`（cfg(windows)） |
| 本地 profile 互斥 | `sync::profile_lock_path`、`acquire_profile_lock`、`should_take_local_lock` |
| 原子唯一 tmp | `utils::unique_tmp_tag`、`transfer::upload_bytes_atomic`、`write_private_file` |
| mirror 排除 scratch | `sync::is_remote_scratch`、`read_remote_file_set` |
| manifest SHA-256 指纹 CAS | `sync::read_remote_manifest`、`baseline_changed`、`incremental_mode` 写前复核 |
| 远端 lease（获取/TTL/抢占/续租/释放/破锁） | `sync::{acquire_remote_lease,refresh_remote_lease,release_remote_lease,lease_expired}`、`--break-lock` |
| 残留回收 | `sync::{list_stale_remote_scratch,cleanup_remote_scratch}`、`bundle::cleanup_staging_scratch`、`utils::sweep_stale_local_temp_dirs` |
| status 并发信息 | `sync::ConcurrencyStatus`、`LeaseStatus`、`status_mode`、`print_summary` |
| known_hosts 读改写加锁 | `known_hosts::verify_host_key` |
| 文档/守则 | 本文、`AGENTS.md` |

测试：`cargo test` 全部通过（含新增纯函数/锁竞争/指纹/租约边界用例）；`cargo build` 通过。
Windows 锁代码已按 `LockFileEx` 语义实现，但本环境缺少 mingw 交叉工具链，未完成 Windows 目标的交叉编译验证（留作实机验收项）。