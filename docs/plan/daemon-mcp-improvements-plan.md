# daemon / MCP 执行模式改进设计

> 日期：2026-12-11
> 基线：main（6c70a35, v0.5.0）
> 来源：对执行模式的整体评审（CLI 直连 / daemon 连接池 / tool·MCP / sync 四条路径），
> 评审结论为"整体合理，短板集中在并发与演进性"。本文将结论转化为可实施任务，
> Phase 1 为本次落地范围，Phase 2 为后续演进项。
> 范围：`src/daemon.rs`、`src/error.rs`、`src/mcp/handler.rs`、`src/tool/cli.rs`、
> `src/main.rs`、`docs/user-guide/`

## 0. 问题清单与决策

评审发现的 6 个可行动问题及定稿决策：

| # | 问题 | 定稿决策 |
|---|---|---|
| P-1 | daemon 路径下 upload 用 `block_on` **无超时**（daemon.rs），download 却套 `request.timeout.unwrap_or(30000)`；transfer 请求不携带 timeout，大文件 download 30s 必挂。帮助文本与实现矛盾 | 引入 `DAEMON_TRANSFER_TIMEOUT_MS`（与请求读超时同为 24h），upload/download 统一使用；不再借用 exec 的 30s 默认。AGENTS.md "download 无总超时" 的语义由 daemon 客户端 socket 读超时（24h）兜底 |
| P-2 | daemon 重试判定靠错误文本精确匹配 `"Daemon connection closed unexpectedly"`，两处字符串必须人工保持一致 | `error.rs` 新增 `AppError::daemon_connection_closed()` 构造器与 `is_daemon_connection_closed()` 判定；`read_daemon_response` 是唯一产生该错误的位置，两处使用点全部改为调用判定方法。AGENTS.md 中"两处必须一致"的脆弱约束随之消除 |
| P-3 | IPC 健康检查（ping）无版本信息；二进制升级后残留旧 daemon 会被新客户端复用，字段不匹配时才报错 | `DaemonResponse` 增加可选 `version` 字段；健康检查改用帧协议读取（`read_daemon_response`）并校验版本一致。旧 daemon 无 `version` 字段 → 视为不健康 → 客户端重新拉起。旧客户端（serde 默认忽略未知字段）不受新 daemon 影响 |
| P-4 | MCP 每次 `call_tool` 重新加载配置并新建 SSH 连接（完整 TCP+SSH 握手+认证），不复用 daemon 连接池；TOFU 写 `known_hosts.json` 存在并发窗口 | MCP 的 `run_remote_tool` 改为走 `request_daemon_tool`（daemon 已具备 tool 执行路径与池化）；daemon 不可用时回退直连（与 `tool run` CLI 相同策略）。阻塞 IPC 调用包进 `tokio::task::spawn_blocking`，避免卡住 axum worker |
| P-5 | daemon 单线程串行处理请求：一个大文件 upload 会阻塞所有后续 client | 请求处理移入 per-connection 线程；`DaemonState` 收敛进 `Arc<Mutex<>>`，远程执行阶段不持锁（沿用现有 take-entry/put-back 模式）。同 key 并发请求各自建连（put-back 覆盖，被覆盖的 session 在锁外断开），浪费可接受、语义正确。stop 通过共享标志通知主循环 |
| P-6 | daemon 中 tool 的 dry_run 分支与普通分支逐行重复（daemon.rs:713-745） | 随 P-5 拆分重构合并：dry_run 仅影响 `ToolContext`，超时错误映射与审计行为两分支共用 |

## 1. 目标 / 非目标

**目标（Phase 1，本次实施）**
1. transfer 超时语义对称、有界（P-1）。
2. daemon 连接关闭错误结构化，消除文本匹配约束（P-2）。
3. 健康检查携带协议版本，升级后自动替换旧 daemon（P-3）。
4. MCP 复用 daemon 连接池，降低 Agent 高频调用延迟（P-4）。
5. daemon 并发处理请求，长传输不再阻塞其他 client（P-5）。
6. 消除 dry_run 重复分支（P-6）。

**非目标（Phase 2，后续计划）**
- exec 失败自动重连重试的幂等保护：重试可能在命令已送达后造成双重执行，需要 russh 侧可区分"channel 建立失败"与"执行中途断开"才能安全收紧，本次不动语义。
- `sync.rs`（2209 行）按配置模型 / 锁协议 / 模式编排拆分。
- 连接池 per-key 串行化与 FIFO 排队（当前"并发即各建一条连接"已正确，只是不经济）。
- MCP server 进程内自持连接池（若 daemon 在受限环境不可用时的零依赖方案）。

## 2. 详细设计

### 2.1 transfer 超时（P-1）

```rust
const DAEMON_TRANSFER_TIMEOUT_MS: u64 = 86_400_000; // 与 DAEMON_REQUEST_TIMEOUT_MS 同级
```

- `upload`：`state.runtime.block_on(...)` → `state.run_with_timeout(DAEMON_TRANSFER_TIMEOUT_MS, upload_file_with_session_async(...))`。
- `download`：`request.timeout.unwrap_or(30000)` → `DAEMON_TRANSFER_TIMEOUT_MS`。
- `request.timeout` 是 exec 语义的参数（请求侧 transfer 不携带它），transfer 路径不再读取。
- 续传/断点语义不变：超时后重跑 upload 依赖 `.part` 恢复。

### 2.2 结构化连接关闭错误（P-2）

```rust
// error.rs
pub const CODE_DAEMON_CONNECTION_CLOSED: &str = "daemon-connection-closed";

impl AppError {
    pub fn daemon_connection_closed() -> Self {
        Self::coded(CODE_DAEMON_CONNECTION_CLOSED, "Daemon connection closed unexpectedly")
    }
    pub fn is_daemon_connection_closed(&self) -> bool {
        self.code == CODE_DAEMON_CONNECTION_CLOSED
    }
}
```

- `read_daemon_response` 的 `UnexpectedEof` 分支改用构造器（错误消息不变，外部可观测行为兼容）。
- `request_daemon` 的重试判定与 `matches_empty_daemon_response` 一并替换；后者删除。
- 重试逻辑本身保持不变（EOF → ensure_daemon → 重发一次）。

### 2.3 IPC 版本握手（P-3）

```rust
pub struct DaemonResponse {
    // ... 现有字段
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}
```

- daemon 每个响应填充 `version: Some(env!("CARGO_PKG_VERSION"))`。
- 客户端 `daemon_is_healthy` / `wait_for_daemon` 改用 `read_daemon_response`（帧协议）读取 ping 响应，并要求 `version == env!("CARGO_PKG_VERSION")`；同时修正旧实现用 `read_line_from_socket` 读帧格式响应的脆弱读法（依赖"daemon 写完立即 drop 连接"的时序竞争）。
- 版本不一致 → 健康检查失败 → `ensure_daemon` 走既有"unlink + 重新 spawn"路径；旧 daemon 因 socket 被摘除而失去新连接来源，按空闲 TTL 自行退出。

### 2.4 MCP 走 daemon（P-4）

`McpServerHandler::run_remote_tool` 重写为：

1. 首选 `request_daemon_tool(...)`（`spawn_blocking` 包裹），成功 → 按 `success` 字段渲染 CallToolResult。
2. 失败 → stderr 警告（`[mcp] daemon unavailable (...), falling back to direct connection`）→ 回退现有直连路径（保持不变）。
3. `dry_run=false`、`max_output_bytes=None`、`insecure_skip_host_key=false`，与直连路径语义一致；审计行由 daemon 侧统一落盘。

行为差异：连接来源从"MCP 进程新建"变为"daemon 池复用"；超时仍按工具默认/`timeout_ms` 参数生效（daemon tool 路径用 `run_with_timeout` 实现，超时即断开该 session，语义等价）。

### 2.5 daemon 并发处理（P-5）

**线程模型**：主循环保留非阻塞 `accept` + 空闲/过期巡检；每个已接受连接 spawn 一个 worker 线程。

**状态收敛**：

```rust
pub struct DaemonShared {
    pub state: DaemonState,              // runtime / snapshot / configs / connections
    pub last_activity_at: Instant,
    pub stop_requested: bool,
}
type SharedState = Arc<Mutex<DaemonShared>>;
```

**请求管线**（`handle_daemon_stream` 拆分为三段，消除"远程执行持锁"）：

| 阶段 | 持锁 | 职责 |
|---|---|---|
| `prepare` | 是 | 解析请求、ping/stop 短路、config 路径校验、热重载、密码 ref 解析、命令策略校验、连接 key 计算、池中 take entry（无则建连） |
| `execute` | 否 | exec（含失败重连重试）/ upload / download / tool（含 dry_run 与超时断连），返回 `(DaemonResponse, Option<PoolEntry>)` |
| `put_back` | 是 | 归还 entry（更新 last_used_at / ttl）；若 put-back 覆盖了新插入的同 key entry，旧 session 在锁外 disconnect |

`prepare` 返回的 `PreparedRequest` 携带执行所需的 `configs.clone()` / `connection.clone()` / `host_key`，执行阶段不触碰共享状态。

**生命周期**：
- `stop` 响应 → worker 置 `stop_requested`；主循环检测后退出并 unlink socket。
- 空闲退出判定移入锁内：`connections.is_empty() && last_activity.elapsed() >= 180s`。
- `expire_connections` 与 `next_daemon_wait_ms` 改为锁内计算。
- Windows 实现同步改为 per-connection 线程（阻塞 accept 保持不变，巡检在每轮 accept 后进行）。

### 2.6 dry_run 分支合并（P-6）

tool 执行统一为：

```rust
let ctx = base_ctx;                    // dry_run / max_output_bytes 已并入
let result = match run_with_timeout(...) { ... 超时 → ToolResult::fail(Timeout) };
log_tool_audit(...);
if timed_out { disconnect session; 不归还 } else { 归还 }
```

dry_run 与真实执行的唯一差异收敛到 `ctx.dry_run`（executor 内部已处理），超时映射、审计、归还策略共用一段代码。

## 3. 兼容性

| 面 | 影响 |
|---|---|
| IPC 协议 | 请求格式不变；响应新增可选 `version` 字段。旧客户端读新 daemon：serde 忽略未知字段，兼容 |
| 错误文本 | `"Daemon connection closed unexpectedly"` 消息保持不变，匹配方式从文本升级为错误码 |
| 超时 | daemon download 从"30s 默认"放宽为 24h 上限；upload 从无限变为 24h 上限。均长于合理传输时长，且有续传兜底 |
| MCP | 工具语义/响应形状不变；连接建立方式变化对调用方透明 |
| daemon 生命周期 | stop / 空闲退出 / 配置热重载语义不变；并发请求下同一连接可能各建一条，结果等价 |

## 4. 测试与验收

- 既有单测全绿：`cargo test`（daemon 帧往返、启动锁串行化、MCP schema/profile/timeout 等不受影响）。
- 新增单测：
  - `AppError::daemon_connection_closed()` 的 code/判定一致性；
  - ping 响应版本校验（一致/缺失/不一致三态）；
  - transfer 超时常量与 exec 默认值分离的守护断言。
- 手工验收项（无远端环境下以 `ssh-wrapper help` / `list` 冒烟）：并发 `exec` 不互相阻塞、升级残留旧 daemon 被自动替换。

## 5. 实施顺序

1. error.rs（构造器/判定）→ daemon.rs 文本匹配替换（P-2）
2. DaemonResponse.version + 健康检查帧化（P-3）
3. transfer 超时（P-1）
4. daemon 并发拆分 + dry_run 合并（P-5、P-6）
5. MCP 走 daemon + 回退（P-4）
6. 文档同步：AGENTS.md 相关不变量、`docs/user-guide/` 如有面向用户的语义变化
