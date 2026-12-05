# sync 遗留任务设计

> 日期：2026-12-06
> 基线：`sync-concurrency-lock-followup.md §7` 实测之后
> 范围：`src/sync.rs`、`src/bundle.rs`、`src/config.rs`、`src/daemon.rs`、`src/utils.rs`

## 0. 结论

六类遗留按三档处理：P0 本次必做（心跳、共享 staging 强约束、锁统一），
P1 本次验证（swap/artifact/mirror 缺口用例，有 bug 才改码），
P2 只给步骤不强求一次合入（Windows 完整编、c588 双向、Green End 兼容）。

## 1. R1 单文件超 TTL 心跳

目标：单个远端步骤超过 TTL 也不丢 lease，把窗口从“整个 deploy”压到心跳间隔。

- 在已有检查点续租之外，于整个 mutating body 并发跑一条心跳：间隔取 TTL 三分之一，
  上下钳制在数秒到数分钟之间，避免 TTL 极小或极大时过密或过稀。
- 心跳与 body 共享同一 SSH 会话开独立 SFTP 通道，只做 nonce 校验后重写时间戳；
  冲突即判 lease 丢失，取消 body 并按现有 lease 冲突码退出。
- body 结束（成功或失败）即停心跳再释放 lease，释放前再校验一次 nonce；
  无 lease 的 status 与 dry-run 不起心跳。
- 单文件上传循环内已有按文件数与流逝续租，心跳与其正交，重复刷新无害。

## 2. R2 共享 staging 由警告收紧为错误

目标：默认 sibling 布局下同 staging 同前缀的互删不再只靠人眼。

- 仅 bundle 且非 dry-run 才强约束：同 staging 同非空前缀出现多 profile，
  且其中任一保留包数大于零时直接拒绝执行并指明改 staging 或改前缀。
- status 与 dry-run 保持只读警告不阻断，mirror 与 incremental 不用 staging 不参与判定。
- 不改默认 staging 路径，避免静默迁移造成旧包孤儿；隔离目录作为后续项。

## 3. R3 Windows 完整编（环境）

目标：在真 Windows 上编出完整二进制，复用已有跨进程锁验证。

- 瓶颈是 `aws-lc-sys` 要 NASM，宿主机已有 choco，直接装 NASM 后重编重测。
- 若 choco 源不可达，退路是只测最小锁 crate（已通过），完整同步仍记为环境遗留。

## 4. R4 c588 双向（环境）

目标：如实记录两条路的阻塞与复现步骤，不为适配改协议。

- 作远端：Green End `gesftpserver` 与 `russh-sftp` 初始化超时，判定为不支持的远端实现，
  复现为 WSL 直连 SFTP 超时；建议换 OpenSSH `sftp-server` 的远端。
- 作客户端：Arch 编出的 glibc 2.39 二进制在 Buildroot 旧 libc 上无法启动；
  正解是 musl 静态或旧 glibc 容器重编，需 sudo 装工具链，本次无条件则只给步骤。

## 5. R5 缺口用例补齐

目标：把未 e2e 的三条路各跑一次，有 bug 才改码。

- swap 加 preserve 加保留上一版，验证换根回滚与保留拷贝。
- artifact 大文件集验证循环续租不丢 lease。
- mirror 在途 `.part` 与 lease 在删除集之外，dry-run 可见。

## 6. R6 锁统一与临时名唯一化

目标：去掉 Windows 真实化之后仍残留的手写重复。

- `MigrationLock` 与 `DaemonStartLock` 改用共享 guard，语义保持阻塞等待不变。
- 配置重写固定 `tmp` 改走唯一临时名，与密钥与 known_hosts 对齐；
  原处于阻塞锁临界区故原先安全，改后只是更一致。

## 7. 本次验证记录

- 单测 79 通过（含心跳钳制与共享 staging 强约束两新增）。
- R1 心跳：TTL 15 秒配 40~60MB 包，远端 lease `tsMs` 在 deploy 中途出现 3~4 个不同值后释放；
  单文件长传已有检查点加心跳双覆盖。
- R2 强约束：同 staging 同前缀双 profile，bundle mutating 直接拒绝（exit 1），
  status 与 dry-run 仅警告放行；`keep_packages=0` 放行。
- R5 缺口用例：swap 加 preserve 加 keep-prev 成功，旧 keepme 保留且 prev 保留；
  artifact 60 文件 TTL 20 成功；mirror dry-run 只删真孤儿，不删 `.part`。
- swap 修复：换根脚本现把 lease 拷贝回新 root；CAS 按 overlay（换后比对）与 swap（换前比对）区分，
  否则 swap 必误报且换后刷新找不到 lease。
- Windows：choco 装 NASM 后完整编过，`cargo test` 通过；同源 `LockFileEx` 双进程已验；
  Windows 二进制（tar 格式）直连 bingo 成功；WSL 长包占 lease 时 Windows 快包 exit 4，
  反向手动 lease Windows 同样 exit 4，跨 OS 互斥成立。
- c588：远端 Green End 与 `russh-sftp` 握手超时，判不支持；aarch64 需 musl/旧 glibc，
  本次无 sudo 只给步骤未出二进制。
