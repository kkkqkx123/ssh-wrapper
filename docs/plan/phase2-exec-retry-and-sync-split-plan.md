# Phase 2：exec 重试幂等、池 per-key 串行化与 sync.rs 拆分

> 日期：2026-12-11
> 基线：main（7a2178d "update daemon-mcp"，Phase 1 已合入）
> 来源：`daemon-mcp-improvements-plan.md` §0/§2 的"非目标"清单升级为本次实施任务。
> 范围：`src/ssh.rs`、`src/error.rs`、`src/daemon.rs`、`src/sync.rs` → `src/sync/`、
> `AGENTS.md`、`docs/user-guide/`

## 0. 任务清单与定稿决策

| # | 任务 | 定稿决策 |
|---|---|---|
| P2-1 | exec 失败自动重连重试可能重复执行非幂等命令（Phase 1 评审遗留） | 重试窗口收窄到**确定未执行**的阶段：仅当错误发生在 `channel_open_session()`（会话通道尚未建立，命令必然未送达）时才允许重连重试；PTY 请求、exec 请求、输出读取阶段的任何错误一律直接报错。判定通过结构化错误码传递，不依赖消息文本 |
| P2-2 | daemon 同 key 并发请求各自建一条连接，浪费且行为不经济（Phase 1 §2.5 的"非目标"项） | 引入 **per-key 互斥**：同一连接 key 的请求在 prepare→execute→put-back 全周期串行；不同 key 仍然并发。per-key 锁的获取不持有全局状态锁，避免死锁 |
| P2-3 | `sync.rs` 2209 行、单文件承载配置模型/锁协议/四种模式/远端操作 | 拆分为 `src/sync/` 目录：`mod.rs`（入口与编排）、`profile.rs`（配置模型）、`lock.rs`（本地锁 + 远端 lease）、`remote.rs`（远端文件与 manifest 操作）、`modes.rs`（四种模式）、`hooks.rs`（前后置命令）、`summary.rs`（汇总结构）。公共入口路径（`sync::run/parse_sync_args/HELP_SYNC`）不变 |
| P2-4 | MCP 进程内自持连接池（daemon 不可用时的零依赖方案） | **继续搁置**（Phase 3）：回退路径使用频率低，进程内池需要独立的 TTL/断线管理，复杂度收益比不佳；当前"daemon 优先 + 回退直连"已满足语义 |

## 1. P2-1：exec 重试幂等保护

### 1.1 现状与风险

daemon 的 exec 路径（`execute_prepared` 的 `"execute"` 分支）在任何错误后都会断开旧连接、
重连并重试一次。若错误发生在命令已被远端接受之后（如输出读取中途断线），重试会把非幂等
命令再执行一遍——对部署/删除类命令是真实风险。

### 1.2 设计

`exec_capture`（ssh.rs:360）的执行管线有明确的阶段边界：

| 阶段 | 失败语义 | 允许重试 |
|---|---|---|
| `channel_open_session()` | 会话通道未建立，**命令必然未送达** | ✅ |
| `request_pty()` / `channel.exec()` | 请求被拒绝或传输中断，命令**可能已送达** | ❌ |
| 输出读取循环 | 命令大概率已执行 | ❌ |

实现：

1. `error.rs` 新增：
   ```rust
   pub const CODE_EXEC_CHANNEL_OPEN_FAILED: &str = "exec-channel-open-failed";
   ```
   `AppError::exec_channel_open_failed()` 构造器 + `is_exec_channel_open_failed()` 判定
   （与 `daemon_connection_closed` 同一模式：单一产生点、码判定、禁止文本匹配）。
2. `exec_capture` 的 `channel_open_session` 错误改用该构造器（消息不变）。
3. daemon 的 `"execute"` 分支：`match` 加 guard ——
   `Err(error) if error.is_exec_channel_open_failed() => {重连重试}`，
   其余 `Err(error) => return Err(error)`。
4. 非零退出码错误（`[exit code] N`）使用 generic code，天然不满足判定，不会触发重试
   （与旧行为一致：退出码错误本来就不应重试）。

行为差异：连接失效场景（池中 session 被服务器掐断，下次 exec 时 channel 打开失败）仍然
自动重连重试，用户体验不变；执行中途断线改为明确报错，由调用方决定是否重跑。

## 2. P2-2：连接池 per-key 串行化

### 2.1 现状

Phase 1 的并发模型下，同一 key 的并发请求在 prepare 阶段都发现池为空，各自建连；
put-back 时后者覆盖前者，被覆盖的 session 在锁外断开。语义正确但不经济。

### 2.2 设计

锁层次：

| 锁 | 保护对象 | 持有跨度 |
|---|---|---|
| 全局状态锁（已有） | 池表、config 快照、per-key 锁注册表 | 短临界区 |
| per-key 锁（新增） | 同一连接 key 的请求全周期 | prepare→execute→put-back |

`DaemonShared` 增加 `per_key_guards: HashMap<String, Arc<Mutex<()>>>`。请求管线：

```
prepare（全局锁，不 checkout）
  → 取 per-key Arc（全局锁内 or_insert + clone）
  → lock per-key（全局锁外阻塞等待）          ← 不持全局锁等待，避免死锁
  → checkout_entry（全局锁内 remove；池空则锁外建连）
  → execute（无锁）
  → put_back（全局锁）
  → drop per-key guard；引用计数为 1 时从注册表移除（全局锁）
```

关键点：
- `checkout_entry` 中建连发生在 per-key 锁内、全局锁外——同 key 因互斥不会重复建连，
  不同 key 的建连不再互相阻塞（Phase 1 中建连在全局锁内，是隐藏的串行点，一并消除）。
- 池空时 checkout 返回未注册的 entry，put-back 时才 insert；TTL/activity 戳在 put-back 统一更新。
- 引用计数清理：release 时若 `Arc::strong_count == 1`（仅注册表持有）则 remove，
  注册表不随 key 数量增长。
- Windows 与 Unix 共用同一 `serve_worker`/管线代码，无平台差异。

### 2.3 语义影响

- 同 key 请求从"并发执行（各建一条连接）"变为"串行复用（FIFO 排队）"。
  第二个请求的等待时间 = 第一个请求的剩余执行时间；对同一 SSH 连接的操作本就该串行
  （russh 多路复用虽支持，但 daemon 语义是连接池复用而非并发通道）。
- `--cache-ttl`、TTL 过期、配置热重载、stop 语义不变。

## 3. P2-3：sync.rs 拆分

### 3.1 模块划分

| 新模块 | 内容（原 sync.rs 行段） |
|---|---|
| `sync/mod.rs` | HELP_SYNC、SyncCli、parse_sync_args/take_value/empty_global_args、run/run_inner、execute_async、run_sync_body、模式调度、心跳常量与 `heartbeat_interval_ms`、tests（全量保留，`use super::*` 不变） |
| `sync/profile.rs` | SYNC_CONFIG_VERSION、SyncConfigFile/SyncProfile/VerifyConfig/BundleConfig、validate_glob_patterns、load_sync_config、default_sync_config_path、effective_staging、warn_shared_staging、reject_shared_staging_for_bundle、DEFAULT_LOCK_TTL_SECS |
| `sync/lock.rs` | REMOTE_LEASE_FILE、should_take_local_lock/should_take_remote_lease、profile_lock_path/acquire_profile_lock、LeaseRecord/RemoteLease/new_nonce/lease_expired/baseline_changed/lease_path/read_lease_record/lease_conflict、acquire/refresh/release_remote_lease、LEASE_READ_RETRIES |
| `sync/remote.rs` | read_lease_status、remote_parent、read_remote_file_set、is_remote_scratch、mirror_deletes、read/write_remote_manifest、remote_scratch_patterns/list_stale/cleanup、ensure_remote_dirs、verify_uploaded_files、prune_remote_empty_dirs、is_within_root |
| `sync/modes.rs` | bundle_mode/incremental_mode/artifact_mode/status_mode、local_root、mirror_first_run_warning、LEASE_REFRESH_* 常量 |
| `sync/hooks.rs` | run_commands、should_run_hooks、should_run_post_hooks |
| `sync/summary.rs` | SyncSummary/ConcurrencyStatus/LeaseStatus、print_summary |

### 3.2 可见性与兼容

- 子模块内部函数提升为 `pub(crate)`/`pub(super)`；mod.rs 通过 `use` 子模块符号保持
  原文件内的裸调用不变。
- 公共 API 路径不变：`sync::run` / `sync::parse_sync_args` / `sync::HELP_SYNC` /
  `sync::is_remote_scratch` / `sync::REMOTE_LEASE_FILE` 等经 mod.rs re-export。
- 测试整体留在 `mod.rs`，`use super::*` 覆盖全部 re-export，测试代码零改动。
- 外部唯一调用方 main.rs 不需要任何修改。

### 3.3 不做的事

- 不改任何函数签名/行为，纯移动 + 可见性调整；
- 不借此机会重构函数内部（留给后续按模块独立演进）。

## 4. 测试与验收

- 全量 `cargo test` 通过（测试数不变或只增）。
- 新增测试：
  - `AppError` exec-channel-open 判定（构造/判定/非匹配路径三态）；
  - per-key 注册表的引用计数清理（acquire→release→remove）；
  - sync 拆分后所有原测试原样通过（零改动即验收标准）。
- 手工冒烟：`sync --help`、`tool list`、`help` 输出与拆分前一致。

## 5. 实施顺序

1. error.rs + ssh.rs + daemon.rs（P2-1）
2. daemon.rs per-key 管线（P2-2）
3. sync 拆分（P2-3）
4. 文档同步（AGENTS.md 不变量、user-guide 如涉及）
5. 全量测试 + patch
