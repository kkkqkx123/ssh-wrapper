# 远程工具执行设计方案（Remote Tool Execution）

> 版本：v0.6.0 计划
> 日期：2026-12-04
> 基线：main 分支 `c246811`（v0.5.0，`add project sync`）
> 参考实现：`wf-agent`（Rust 模块化 Agent 框架）工具执行子系统
> 目标：让 ssh-wrapper 从"命令/文件原语集合"升级为"可被 Agent/LLM 结构化调用、可审计、可授权、可被 MCP 消费的远程工具执行层"

---

## 1. 结论摘要

1. **现状本质是"三条命令原语"，不是"工具层"。**
   `exec` / `upload` / `download` 已能完成任意远程操作（`ssh.rs:342` 的 `execute_remote_command_with_session_async` + `transfer.rs` 的 SFTP 原语），
   但对外只吐"一个字符串"：`stdout`/`stderr`/`exit_code` 不分离，非零退出被塞进 `Err(String)`（`ssh.rs:383-397`），
   `AppError` 无错误码（`error.rs:2`），`--json` 全局 flag 是空操作（`args.rs:19`）。**Agent 无法据此做结构化判断与重试。**

2. **wf-agent 的可借鉴点是"注册表 + 可替换执行器 + 引擎级协调器"的三层结构，而不是它的全部代码。**
   wf-agent 有完整的 Tool/Registry/Executor/审批/沙箱/MCP，但它是重量级 Agent 框架；ssh-wrapper 只应吸收其**抽象骨架**：
   - 工具定义单一来源（schema 驱动，同时产出"给 LLM 的声明"与"给人看的帮助"）；
   - `ToolExecutor` trait 作为唯一执行入口；
   - 统一的结构化结果与失败信封（`error_code`/`retryable`/`truncated`/`output_path`）。

3. **ssh-wrapper 的"执行器"天然就是"远程执行器"。**
   与 wf-agent 需区分本地 `Shell`/`Sandbox` 不同，ssh-wrapper 的每一次工具执行都要经 SSH（exec）或 SFTP。
   因此内建一个 `RemoteToolExecutor` 即可覆盖全部工具，**无需本地/远程双实现**——这是它比 wf-agent 更简单的优势。

4. **最重要的落地形态：把工具注册表同时暴露为 CLI 与 MCP Server。**
   - **CLI 形态**：`ssh-wrapper tool list|run`，配合真正实现的 `--json`，供脚本/人类直接调用；
   - **MCP 形态**：`ssh-wrapper mcp-serve`，把远端能力以 MCP 工具形式暴露，**恰好对接 wf-agent 的 MCP client**（`wf-tools::mcp` 的 stdio/streamable-http 传输）。
   这样 ssh-wrapper 成为"远程执行后端"，wf-agent 成为"决策前端"，二者通过 MCP 无缝组合，即"远程工具执行"的完整闭环。

5. **需同步修复的安全缺陷（v0.5.0 已识别）：**
   现有 `commandWhitelist/Blacklist` 对"整条 shell 命令字符串"做正则（`config.rs:423`），不是"工具名 + 结构化参数"授权；
   工具化后必须升级为**工具级 allow/deny + 参数作用域（路径/命令模板）双层校验**，否则等于把自由 shell 直接开放给 LLM。

---

## 2. 背景与目标

### 2.1 为什么需要"远程工具执行"

- **Agent 化诉求**：LLM/Agent 需要以"声明式工具 + JSON 参数"的方式操作远程主机（读文件、跑命令、列目录、传文件），
  而不是让模型拼 shell 字符串——后者不可审计、不可授权、结果不可解析。
- **wf-agent 的空白**：wf-agent 已有成熟的工具执行框架，但**没有"把单次工具执行委派到远程主机的执行器抽象"**：
  它的 `wf-shell`/`wf-sandbox` 都是本地进程；"远程"仅有整体服务级 SSH 隧道（`wf-client::SshTunnelConfig` 只拼 `ssh -L` 命令）
  和 MCP（跨进程工具）两种形态。**这正是 ssh-wrapper 的位置：为它提供"远程工具执行后端"。**

### 2.2 设计目标（DoD）

| 目标 | 衡量标准 |
|---|---|
| 结构化 | 任意工具调用返回 `exit_code/stdout/stderr/error_code/retryable/duration_ms` 等字段，非零退出不再丢失 |
| 可发现 | `tool list --json` 输出每个工具的 name/description/JSON-Schema/risk_level，可直接作为 LLM function-calling 声明 |
| 可授权 | 工具级 allow/deny + 参数级路径/命令模板约束，默认 fail-closed |
| 可审计 | daemon 与直连两条路径都产生统一的调用记录（工具名、参数摘要、结果码、耗时） |
| 可复用连接 | 走 daemon 连接池（`DaemonState.connections`），避免每次工具调用重连 |
| 可被消费 | 提供 MCP stdio server，wf-agent 等 MCP client 可直接挂载 |
| 向后兼容 | 现有 `exec/upload/download/shell/forward/sync` 行为与输出不变 |

### 2.3 非目标

- 不引入 LLM 推理/Agent 循环（那是 wf-agent 的职责）；ssh-wrapper 只做"执行后端"。
- 不实现本地沙箱/seccomp（远端隔离由远端主机策略负责；本方案只做"授权门"）。
- 不替换现有 SSH 传输层（`connect_russh`/`known_hosts` 完整可用，零改动复用）。

---

## 3. wf-agent 参考设计分析

### 3.1 三层结构

```
┌─────────────────────────────────────────────────────────────┐
│ 引擎级协调器  ToolExecutionCoordinator (wf-agent)            │
│  曝光门 → 审批门 → hook → 失败保护 → 检查点 → 超时/取消 → 并发 │
├─────────────────────────────────────────────────────────────┤
│ 工具注册/执行  ToolRegistry (wf-tools)                       │
│   ToolRegistry.execute_tool(id, params, options, ctx)       │
│      └─ get_executor(tool) → executor.execute_with_timeout  │
├─────────────────────────────────────────────────────────────┤
│ 可替换执行器  ToolExecutor trait                             │
│   Stateless / Stateful / Builtin / Rest / Cli / Mcp         │
└─────────────────────────────────────────────────────────────┘
```

### 3.2 关键类型与映射

| wf-agent 类型 | 位置 | 语义 | ssh-wrapper 对应设计 |
|---|---|---|---|
| `ToolExecutor` (trait) | `wf-tools/src/executor/trait_def.rs` | `execute(tool, params, options, ctx) -> ToolExecutionResult` | `ToolExecutor`（唯一实现 `RemoteToolExecutor`） |
| `ToolExecutorExt` | 同上 | `execute_with_timeout` / `execute_with_retry` 默认实现 | 复用同名扩展 trait |
| `ToolExecutionContext` | 同上 | 携带 `execution_id/cancellation/file_scope/metadata` | `ToolContext`（携带 connection、cancellation、output_limit、dry_run） |
| `ToolExecutionResult` | `wf-types/src/tool/execution.rs` | `success/result/error/error_code/retry_count/retryable/truncated/output_path` | `ToolResult`（见 §5.3） |
| `ToolRiskLevel` | `wf-types/src/tool/risk_level.rs` | ReadOnly/Write/Execute/Mcp/Network/System/Interaction | 直接沿用该分级 |
| `ToolApprovalCoordinator` | `wf-tools/src/approval.rs` | 调用前放行判定（路径授权/命令三态/风险分级） | `ToolPolicy`（工具级授权门，见 §7） |
| `tool_failure.rs` 信封 | `wf-tools/src/tool_failure.rs` | 模型可见统一 JSON 错误信封 | `ToolError` 枚举 + JSON 信封（见 §6） |
| `McpConnectionManager` | `wf-tools/src/mcp/connection.rs` | live client + lazy/eager/keepalive + 互斥连接 | **反向复用**：ssh-wrapper 做 MCP **server**，daemon 连接池类比 live client |
| `McpServerRegistry`/`registration.rs` | `wf-tools/src/mcp/` | 把 MCP 工具注册进注册表、`inputSchema`→参数 schema | `ToolRegistry`（把远端能力注册为工具）+ schema 生成 |

### 3.3 可直接借鉴的五条经验

1. **schema 单一来源**：wf-agent 的 `predefined/schema.rs` 用 `tool_def()` 同时派生"注册用 Tool"与"LLM 用 ToolDescriptionData"，保证二者永不漂移。
   → ssh-wrapper 用一份 `ToolDefinition` 常量表同时生成 CLI 帮助、`tool list --json`、MCP `tools/list`。
2. **结果结构统一**：所有执行器都返回 `ToolExecutionResult`，协调器无需感知具体执行器。
   → ssh-wrapper 所有工具都返回 `ToolResult`，CLI/MCP/daemon 三处共用。
3. **失败分类而非字符串**：`error_code` + `retryable` 位承载协议语义，`error` 文本只管给人看。
   → ssh-wrapper 引入 `ErrorCode` 枚举（见 §6），修复 `AppError(String)` 的单类问题。
4. **超时分级**：执行器级（默认 30s）+ 引擎级（120s + 30s 安全边界）双层。
   → ssh-wrapper 区分 connect-timeout（连接池握手）与 exec-timeout（单次执行），见 §8。
5. **输出截断与落盘**：`truncated` + `output_path` 让长输出不撑爆上下文，完整内容可回读。
   → ssh-wrapper 增加 `max_output_bytes` + 溢出落盘（daemon 侧临时文件），见 §8.3。

### 3.4 不应照搬的部分

- wf-agent 的 `CheckpointSession`、`ParentLink`、`general_invoker`、`BuiltinExecutor` 等都是 Agent 引擎内部概念，ssh-wrapper 无对应需求，**不引入**。
- wf-agent 的审批是"人在环"交互式（`ToolApprovalHandler::request_approval`）；ssh-wrapper 的授权应是**静态策略 + 可选非交互确认**，避免给 CLI 引入交互复杂度。

---

## 4. ssh-wrapper 现状盘点与差距

### 4.1 可零改动复用的能力

| 能力 | 现有实现 | 复用方式 |
|---|---|---|
| 连接/认证/keepalive/跳板/SOCKS5 | `ssh::connect_russh`（`ssh.rs:169`） | 工具执行器直接持有 `Handle<RusshClient>` |
| host-key TOFU | `known_hosts::HostKeyContext` + `verify_host_key` | 上下文透传 |
| 底层 exec 事件循环 | `execute_remote_command_with_session_async`（`ssh.rs:342`） | **提取为内部 `exec_capture`，返回结构化结果**（见 §5.2） |
| daemon 连接池 + IPC framing | `DaemonState`/`PoolEntry`/`build_connection_key`/8 字节 hex 长度头（`daemon.rs:54/60/422/443`） | 新增 `operation:"tool"` 分支，复用池与 framing |
| 配置加载/加密 secrets | `load_config_for_connection`（`config.rs:385`）、`decrypt_password`（`config.rs:582`） | 原样复用 |
| SFTP 文件原语 | `open_sftp_session`（`ssh.rs:432`）、`upload_bytes_with_sftp_async`（`transfer.rs:255`）、`download_file_with_sftp_async`（`transfer.rs:291`） | 直接封装文件工具 |
| 安全引用/路径 | `shell_single_quote`（`utils.rs:43`）、`ensure_remote_relative`（`utils.rs:76`）、`ensure_local_path_allowed`（`utils.rs:134`） | 参数拼装与作用域校验 |
| 超时 | `run_with_timeout`（`utils.rs:198`） | daemon 内复用 `DaemonState.runtime` |

### 4.2 必须补齐的差距

| # | 差距 | 现状证据 | 影响 |
|---|---|---|---|
| G1 | 无结构化结果 | `ssh.rs:383-397` 只返回 `AppResult<String>` | LLM 拿不到 `exit_code`/`stderr`，无法判断失败原因 |
| G2 | 无错误码 | `error.rs:2` `AppError(String)` | 无法区分超时/认证/host-key/非零退出/授权拒绝 |
| G3 | 无工具注册表/schema | 命令靠手拼 | Agent 无法发现可用能力 |
| G4 | 授权是"整条命令正则" | `config.rs:423` `validate_command` | 无法按工具/参数精细化授权，开放给 LLM 有注入风险 |
| G5 | daemon 协议只认 `execute/upload/download` | `daemon.rs:676` `match request.operation` | 工具调用无通道 |
| G6 | `--json` 空操作 | `args.rs:19` | 无机器可读输出 |
| G7 | 输出无上限/无截断 | `ssh.rs` 全量 `Vec` | 大输出撑爆上下文/内存 |
| G8 | 超时粒度粗、每次新建 runtime | `utils.rs:198-205` | 高频工具调用开销大，超时语义不可区分 |
| G9 | 无 MCP 接口 | — | Agent 无法直接挂载 |

---

## 5. 总体架构设计

### 5.1 分层视图

```
┌──────────────────────────── 接口层 (Interfaces) ────────────────────────────┐
│  CLI: tool list | tool run | --json        MCP Server: mcp-serve (stdio)     │
│        \____________________ 共用 ToolRegistry / ToolResult ________________/ │
└──────────────────────────────────────┬──────────────────────────────────────┘
                                       │
┌──────────────────────────── 工具层 (Tool Layer) ─────────────────────────────┐
│  ToolDefinition(单一来源) → ToolRegistry(name→executor)                       │
│  ToolPolicy(授权门: allow/deny + 路径/命令作用域) → 审计记录                  │
│  ToolResult(结构化结果) + ToolError(错误码)                                   │
└──────────────────────────────────────┬──────────────────────────────────────┘
                                       │
┌──────────────────────────── 执行层 (Executor) ───────────────────────────────┐
│  RemoteToolExecutor (唯一实现，所有工具都远程执行)                            │
│    ├─ CommandExecutor   → ssh::exec_capture(结构化)                          │
│    ├─ FileExecutors     → SFTP 原语(read_file/write_file/list_dir/stat/remove)│
│    └─ TransferExecutors → upload/download 原语                                │
└──────────────────────────────────────┬──────────────────────────────────────┘
                                       │
┌──────────────────────────── 传输层 (Transport, 零改动复用) ───────────────────┐
│  daemon 连接池 (默认)  ── operation:"tool" ──┐                                │
│  --no-cache 直连 (调试) ─────────────────────┴─→ ssh::connect_russh + exec/SFTP │
└──────────────────────────────────────────────────────────────────────────────┘
```

### 5.2 关键改造点：`exec_capture`

现有 `execute_remote_command_with_session_async` 的事件循环是正确的，只是返回类型不够。新增内部函数（不改旧函数签名，旧函数改为薄包装）：

```rust
// src/ssh.rs 新增（位于现有 exec 函数旁）
#[derive(Debug, Clone, Serialize)]
pub struct ExecOutcome {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub truncated: bool,
    pub duration_ms: u64,
    /// 当输出超过上限时，完整输出落盘的远端路径
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_path: Option<String>,
}

pub async fn exec_capture(
    session: &client::Handle<RusshClient>,
    connection: &Connection,
    remote_command: &str,
    pty: bool,
    max_output_bytes: usize,   // 0 = 不限
) -> AppResult<ExecOutcome> {
    // 复用现有事件循环；累计字节超过 max_output_bytes 时置 truncated，
    // 继续 drain 但不保留超出部分（可选：把完整内容写到远端临时文件 output_path）。
}

// 旧函数保持签名不变，降级包装新函数（保护 daemon/sync/bundle 现有调用点）：
pub async fn execute_remote_command_with_session_async(
    session: &client::Handle<RusshClient>,
    connection: &Connection,
    remote_command: &str,
    pty: bool,
) -> AppResult<String> {
    let out = exec_capture(session, connection, remote_command, pty, 0).await?;
    if out.exit_code != 0 {
        // 保持旧行为：非零 → Err(拼接字符串)
        return Err(AppError::new(/* stdout + [stderr] + [exit code] */));
    }
    Ok(out.stdout)
}
```

> 这样 `sync`/`bundle`/`daemon execute` 等既有调用点完全不受影响，工具层则统一走 `exec_capture` 拿结构化结果。

### 5.3 工具清单（内置工具定义）

| 工具名 | 参数（JSON Schema 摘要） | 风险级 | 执行原语 |
|---|---|---|---|
| `exec` | `command:string`, `directory?:string`, `pty?:bool`, `timeout_ms?:int` | Execute | `exec_capture` |
| `read_file` | `path:string`, `max_bytes?:int` | ReadOnly | SFTP `read`（或 `exec: cat`） |
| `write_file` | `path:string`, `content:string`, `create_dirs?:bool` | Write | SFTP `write`（`upload_bytes_with_sftp_async`） |
| `list_dir` | `path:string`, `recursive?:bool` | ReadOnly | SFTP `read_dir` |
| `stat` | `path:string` | ReadOnly | SFTP `metadata` |
| `remove` | `path:string`, `recursive?:bool` | Write（高危） | SFTP `remove_file/remove_dir` |
| `upload` | `local_path:string`, `remote_path:string` | Write | `upload_file_with_session_async` |
| `download` | `remote_path:string`, `local_path:string` | Write(本地) | `download_file_with_session_async` |
| `grep` | `pattern:string`, `path?:string`, `glob?:string` | ReadOnly | `exec: grep -rn`（参数单引号转义） |
| `glob` | `pattern:string`, `path?:string` | ReadOnly | `exec: find`（或 `ls`） |

> 工具集刻意保持"最小可用 + 可组合"，与 wf-agent 的文件系统类工具（`read_file/write_file/list_files/grep_search/glob_search`）对齐命名，降低 Agent 侧心智成本。

### 5.4 为什么不区分"本地执行器"

wf-agent 需要区分本地 `Shell`/`Sandbox` 与跨网 `Rest`/`Mcp`。ssh-wrapper 的语义域就是"一台远端主机"，所有工具都经同一 SSH 会话。
因此 `RemoteToolExecutor` 内按"工具类别"分派到 `CommandExecutor` / `FileExecutor` / `TransferExecutor` 三个子实现，对外仍是单一 trait。未来若需要"本地工具"（如本地文件预览），可另加 `LocalToolExecutor`，注册表天然支持多执行器。

---

## 6. 核心数据结构设计

### 6.1 `ToolDefinition`（单一来源）

```rust
// src/tool/definition.rs
#[derive(Clone, Serialize)]
pub struct ToolDefinition {
    pub name: &'static str,
    pub description: &'static str,
    pub risk_level: ToolRiskLevel,      // 沿用 wf-agent 分级
    pub parameters: serde_json::Value,  // JSON Schema (draft-07 子集)
    #[serde(skip)]
    pub executor_kind: ExecutorKind,    // 内部分派用，不对外暴露
}
```

- `tool_definitions() -> &'static [ToolDefinition]` 作为**唯一来源**：
  - `tool list` 帮助 → 读取 name/description/parameters；
  - `tool list --json` → 直接 `serde_json::to_value`；
  - MCP `tools/list` → 映射为 `{name, description, inputSchema}`（见 §9.2）。

### 6.2 `ToolContext`

```rust
// src/tool/context.rs
pub struct ToolContext {
    pub connection: String,             // 连接名
    pub cancellation: Option<CancellationToken>,
    pub max_output_bytes: usize,
    pub dry_run: bool,                  // 只做授权与参数校验，不真正执行
}

pub struct ToolInvocation {
    pub tool: String,
    pub args: serde_json::Value,
    pub context: ToolContext,
    pub options: ToolExecutionOptions,  // timeout/retries/backoff
}
```

### 6.3 `ToolResult`（结构化结果）

```rust
// src/tool/result.rs
#[derive(Debug, Clone, Serialize)]
pub struct ToolResult {
    pub success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,   // 文件类工具的结构化返回（如 list_dir 的条目）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ToolError>,
    pub duration_ms: u64,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_path: Option<String>,
    pub retry_count: u32,
}
```

### 6.4 `ToolError` + `ErrorCode`（修复 G2）

```rust
// src/tool/error.rs
#[derive(Debug, Clone, Serialize)]
pub struct ToolError {
    pub code: ErrorCode,
    pub message: String,
    pub retryable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    NotFound,          // 工具/路径不存在
    ParamInvalid,      // 参数校验失败
    PolicyDenied,      // 授权门拒绝
    ApprovalRequired,  // 需人工确认（非交互模式下直接拒绝）
    HostKeyMismatch,   // host-key 不匹配
    AuthFailed,        // 认证失败
    ConnectFailed,     // 连接/跳板/代理失败
    Timeout,           // connect/exec 超时
    NonZeroExit,       // 命令非零退出
    PartialFailure,    // 部分成功（批量/目录操作）
    Truncated,         // 输出被截断（通常伴成功）
    IoError,           // SFTP/文件 IO 错误
    Internal,
}
```

> 模型可见信封统一为 `{"error":{"code","message","hint","retryable"}}`，与 wf-agent 的 `tool_failure.rs` 对齐。

---

## 7. 授权与策略设计（修复 G4）

### 7.1 双层授权

| 层 | 输入 | 判定 |
|---|---|---|
| 工具级 | 工具名 | 连接是否允许该工具（allow/deny 列表） |
| 参数级 | 工具 + JSON 参数 | 路径是否在允许根内；命令是否匹配 allow 模板 / 命中 deny 正则 |

### 7.2 配置结构（在现有 `Connection` 上扩展）

```jsonc
// config.json 每个 connection 新增可选字段
{
  "name": "dev-box",
  "host": "...",
  // 现有字段 commandWhitelist/commandBlacklist 保留（对 exec 工具的命令做兜底正则）
  "toolPolicy": {
    "allow": ["exec", "read_file", "list_dir", "stat", "grep", "glob"],
    "deny": ["remove"],
    "allowedPaths": ["~/project", "/tmp/work"],   // 文件类工具的路径作用域
    "commandAllowPatterns": ["^git ", "^cargo ", "^make ", "^ls ", "^cat "],
    "commandDenyPatterns": ["rm -rf /", ":(){:|:&};:"],
    "defaultDecision": "deny"                      // fail-closed
  }
}
```

### 7.3 判定顺序（fail-closed）

```
1. toolPolicy 缺失 → defaultDecision（默认 deny）
2. 工具在 deny 列表 → PolicyDenied
3. 工具不在 allow 列表 → PolicyDenied
4. risk_level == Write/Execute 且命中 protect 路径 → PolicyDenied
5. 文件类：目标路径不在 allowedPaths 根下 → PolicyDenied
6. exec 类：命令不匹配 commandAllowPatterns（若配置）→ PolicyDenied
           命中 commandDenyPatterns → PolicyDenied
7. 通过 → 进入执行器
```

> `dry_run` 模式下到第 7 步即返回"预检通过"，不执行——便于 Agent 先验证参数合法性。
> 兼容性：未配置 `toolPolicy` 的连接默认 **不允许任何工具**；但现有 `exec` 子命令仍走旧 `validate_command` 路径，行为不变。

---

## 8. 执行、超时、输出与并发

### 8.1 超时分两级

| 级别 | 默认 | 语义 |
|---|---|---|
| connect-timeout | 10000ms | 建立 SSH 会话（daemon 池命中则跳过） |
| exec-timeout | 30000ms（工具 schema 可覆盖） | 单次工具执行 |

直连路径复用 `utils::run_with_timeout`（`utils.rs:198`）；daemon 路径用 `DaemonState.runtime` + `tokio::time::timeout`，**不再每次新建 runtime**（修复 G8）。

### 8.2 取消

`ToolContext.cancellation: Option<CancellationToken>`，执行器在 `channel.wait()` 循环中 `select!` 监听取消信号，触发时 `channel.eof()` 并返回 `ErrorCode::Timeout`（或新增 `Cancelled`）。MCP 客户端断开即视为取消。

### 8.3 输出限流（修复 G7）

- `max_output_bytes` 默认 1 MiB（可配）。
- 超过上限：`truncated=true`，保留头部；完整输出由 daemon 写入远端临时文件 `<remote_tmp>/ssh-wrapper-tool-<id>.log`，`output_path` 返回该路径，Agent 可再调 `read_file` 分段读取。
- 二进制内容：`stdout` 用 `from_utf8_lossy` 展示，原始字节另存 `output_path`。

### 8.4 并发

- daemon 连接池 `DaemonState.connections` 已按连接名分桶，天然支持多连接并发。
- 同一连接的多个工具调用：SSH 支持多 channel 复用同一 session，执行器应**复用 session、每调用开新 channel**（`channel_open_session()`），避免串行阻塞。
- 可选批量：`tool run --batch <json-array>` 顺序/并行执行（参考 wf-agent `execute_parallel` + `JoinSet`）。

---

## 9. 接口层设计

### 9.1 CLI 子命令（修复 G6）

```
ssh-wrapper tool list [--json]                     # 列出工具与 schema
ssh-wrapper tool run <tool> --conn <name> \
    --args '{"command":"ls -la","directory":"~"}' [--json] [--dry-run]
ssh-wrapper tool schema <tool>                     # 单个工具 JSON Schema
```

- `--json` 真正生效：输出 `ToolResult` 的 JSON。
- 无 `--json` 时：人类可读摘要（成功/失败、exit_code、截断提示、耗时）。
- 参数解析复用 `args.rs` 的 `take_option`（`args.rs:56`）/`take_positional`（`args.rs:87`）。
- 注册位置：`main.rs:265 run()` 的 `match` 加 `"tool" => run_tool(args)`，`print_help`（`main.rs:296`）加映射，`HELP_SSH_WRAPPER`（`main.rs:27`）命令列表更新。

### 9.2 MCP Server（对齐 wf-agent MCP client）

```
ssh-wrapper mcp-serve [--conn <name>] [--transport stdio|http] [--port 7777]
```

- **stdio 传输**：stdin/stdout 上的 JSON-RPC 2.0（MCP 线协议），实现：
  - `initialize` → 返回 server info + capabilities `{tools:{}}`；
  - `tools/list` → 遍历 `tool_definitions()`，映射为 `{name, description, inputSchema}`；
  - `tools/call` → 解析 `{name, arguments}`，构造 `ToolInvocation`，执行后返回 MCP `content`（文本 + 可选 `structuredContent` 承载 `ToolResult.data`）。
- **HTTP 传输（可选）**：streamable HTTP，复用 `wf-agent` 同款语义，便于远程挂载。
- **与 wf-agent 对接**：wf-agent 的 `RmcpClient` 通过 `TokioChildProcess::new(command)` 启动 `ssh-wrapper mcp-serve --conn dev-box`，即可把远端工具注册进其 `ToolRegistry`（`mcp_{server}_{tool}`），从而 **Agent 决策 + ssh-wrapper 远程执行** 闭环。

> 依赖选择：优先引入 `rmcp`（与 wf-agent 同款）或轻量手写 JSON-RPC（仅 stdio，零额外依赖）。建议先用**手写 stdio JSON-RPC** 控制体积，后续需要 HTTP 再引 `rmcp`。

### 9.3 daemon 协议扩展（修复 G5）

新增 `operation:"tool"`，请求/响应向后兼容：

```rust
// DaemonRequest 新增可选字段（不破坏旧客户端）
pub struct DaemonRequest {
    pub operation: String,          // 新增取值 "tool"
    // ...现有字段...
    pub tool: Option<String>,               // 新增
    pub tool_args: Option<serde_json::Value>, // 新增
    pub max_output_bytes: Option<usize>,    // 新增
    pub dry_run: Option<bool>,              // 新增
}

// DaemonResponse 新增 result（保留 stdout/message 不变）
pub struct DaemonResponse {
    pub ok: bool,
    pub message: Option<String>,
    pub stdout: Option<String>,             // 保持不变
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,  // 新增：ToolResult 序列化
}
```

`handle_daemon_stream`（`daemon.rs:601`）的 `match request.operation`（`daemon.rs:676`）新增 `"tool"` 分支：
授权校验 → 取连接池 session → 构造 `ToolContext` → `registry.execute_tool(...)` → 返回 `result`。
8 字节 hex 长度头 framing（`daemon.rs:422/443`）已支持大 body（单测验证 200KB），无需改动。

---

## 10. 模块划分与文件结构

```
src/
├── main.rs                 # 加 "tool"/"mcp-serve" 分发 + 帮助
├── args.rs                 # 加 parse_tool_args / parse_mcp_args
├── ssh.rs                  # 新增 exec_capture（旧 exec 函数改薄包装）
├── daemon.rs               # 加 operation:"tool" 分支 + 请求/响应字段
├── config.rs               # Connection 加 tool_policy 字段 + 解析/校验
├── transfer.rs             # 不变（被 FileExecutor 复用）
├── tool/                   # 新增模块
│   ├── mod.rs              # 对外 re-export
│   ├── definition.rs       # ToolDefinition + tool_definitions()
│   ├── registry.rs         # ToolRegistry + execute_tool
│   ├── executor.rs         # ToolExecutor trait + RemoteToolExecutor
│   ├── executor/
│   │   ├── command.rs      # exec 工具 → exec_capture
│   │   ├── file.rs         # read/write/list/stat/remove → SFTP
│   │   └── transfer.rs     # upload/download → transfer.rs 原语
│   ├── policy.rs           # ToolPolicy 授权门
│   ├── result.rs           # ToolResult
│   ├── error.rs            # ToolError + ErrorCode
│   └── context.rs          # ToolContext / ToolInvocation
├── tool/cli.rs             # tool list/run/schema 实现
└── mcp.rs                  # mcp-serve：stdio JSON-RPC server
```

---

## 11. 分阶段实施计划

### 阶段 P1 — 结构化执行内核（无对外变化，纯内部）

1. `ssh.rs` 新增 `ExecOutcome` + `exec_capture`；旧 exec 函数改为薄包装。
2. `src/tool/{result,error,context,definition}.rs` 落地类型。
3. `src/tool/registry.rs` + `tool/executor/{command,file,transfer}.rs` 落地执行器。
4. 单测：`exec_capture` 正确分离 stdout/stderr/exit_code；截断生效。

**验收**：`cargo test` 通过；现有 `exec/upload/download/sync` 行为不变（回归测试）。

### 阶段 P2 — 授权与 daemon 通道

1. `config.rs` 扩展 `toolPolicy`（可选字段，缺省不允许工具）。
2. `tool/policy.rs` 实现双层授权门。
3. `daemon.rs` 增加 `operation:"tool"` 分支与响应 `result`。
4. 单测：授权 fail-closed、路径越界拒绝、命令 deny 命中。

**验收**：daemon 工具调用可端到端跑通；越权调用被拒并返回 `PolicyDenied`。

### 阶段 P3 — CLI 与 JSON 输出

1. `tool list|run|schema` 子命令 + `--json`/`--dry-run`。
2. `main.rs`/`args.rs`/帮助文本更新。
3. 集成测试：`tool run exec --args '{"command":"echo hi"}' --json` 返回结构化 JSON。

**验收**：`--json` 输出稳定可解析；`tool list --json` 可直接作为 LLM function 声明。

### 阶段 P4 — MCP Server

1. `mcp-serve` stdio JSON-RPC（initialize/tools/list/tools/call）。
2. 与 wf-agent `RmcpClient` 联调（可选，用其 stdio 传输指向本 server）。
3. 文档：MCP 挂载示例。

**验收**：标准 MCP client 能列出并调用 ssh-wrapper 工具。

### 阶段 P5 — 加固（可选）

- 批量/并行执行、输出落盘回读、取消传播、审计日志、`toolPolicy` 通配符、risk-based 默认策略。

---

## 12. 安全设计

| 风险 | 缓解 |
|---|---|
| 命令注入 | 所有参数经 `shell_single_quote`（`utils.rs:43`）单引号转义；exec 工具额外走 `commandAllowPatterns` 白名单模板 |
| 路径越界 | 文件工具路径必须落在 `allowedPaths` 根内（canonicalize 前缀比对，复用 `ensure_local_path_allowed` 思路的反向版） |
| 权限放大 | 工具级 allow/deny + `defaultDecision: deny`（fail-closed）；`remove` 默认 deny |
| 凭据泄露 | 复用加密 secrets（`config.rs:582`）；工具参数与结果日志脱敏（不打印 password/passphrase） |
| Host-key 中间人 | 复用 `known_hosts` TOFU；工具层不透传 `--insecure-skip-host-key` 的默认值 |
| 大输出 DoS | `max_output_bytes` 限流 + 落盘 |
| LLM 误用 | `dry_run` 预检；MCP `tools/call` 记录审计；危险工具默认关闭 |

---

## 13. 测试策略

| 层级 | 内容 |
|---|---|
| 单元 | `exec_capture` 字段分离/截断；`ToolPolicy` 判定矩阵（allow/deny/path/command/dry_run）；schema 生成 |
| 集成 | 真实 SSH（或本地 sshd 容器）：`tool run exec/read_file/write_file/list_dir` 端到端；daemon 工具通道 |
| 回归 | 现有 `exec/upload/download/sync/shell/forward` 快照对比，确保零行为变化 |
| 兼容 | 旧版客户端发 `operation:"execute"` 仍正常；新版 `DaemonRequest` 可选字段缺省 |
| MCP | `initialize`/`tools/list`/`tools/call` 协议一致性；错误信封格式 |

---

## 14. 风险与取舍

| 取舍 | 说明 |
|---|---|
| 不自研 Agent 引擎 | ssh-wrapper 只做执行后端，决策留在 wf-agent；避免重复造轮子 |
| 手写 stdio JSON-RPC vs `rmcp` | 先手写控制依赖体积，HTTP 传输需求出现再引 `rmcp` |
| `RemoteToolExecutor` 单一实现 | 当前语义域是"单远端主机"，无需本地/远程双实现；保留 trait 便于未来扩展 |
| `exec` 工具保留自由命令 | 为兼容性与灵活性保留，但通过 `commandAllowPatterns` 收窄；纯 Agent 场景建议收紧 allow 列表 |
| 输出落盘在远端 | 避免本地磁盘占用；Agent 通过 `read_file` 回读，代价是多一次往返 |

---

## 15. 与 wf-agent 的对接全景（可选参考）

```
┌───────────────┐   MCP stdio    ┌──────────────────────┐   SSH    ┌────────────┐
│   wf-agent    │ ──────────────▶│  ssh-wrapper         │ ────────▶│ 远端主机    │
│ (决策/Agent循环)│  tools/call    │  mcp-serve           │  exec/   │ (被操作目标)│
│  ToolRegistry │ ◀──────────────│  → ToolRegistry      │  SFTP    │            │
│  + 审批/沙箱   │   ToolResult   │  → RemoteToolExecutor│          │            │
└───────────────┘                └──────────────────────┘          └────────────┘
```

- wf-agent 侧：`RmcpClient`（`TokioChildProcess`）拉起 `ssh-wrapper mcp-serve --conn <name>`，工具自动注册进其 `ToolRegistry`（`mcp_{server}_{tool}`），享受其审批/失败保护/检查点。
- ssh-wrapper 侧：只负责"授权 + 远程执行 + 结构化返回"，职责单一。
- 这正是 wf-agent 当前缺失的"远程工具执行执行器"的补位实现。

---

## 16. 附录：关键现有代码位置速查

| 项 | 位置 |
|---|---|
| 远程命令执行核心 | `src/ssh.rs:342 execute_remote_command_with_session_async` |
| 直连执行入口 | `src/ssh.rs:416 execute_remote_command` |
| SFTP 会话 | `src/ssh.rs:432 open_sftp_session` |
| daemon 请求/响应 | `src/daemon.rs:31 DaemonRequest` / `:46 DaemonResponse` |
| daemon 分派 | `src/daemon.rs:601 handle_daemon_stream` / `:676 match operation` |
| IPC framing | `src/daemon.rs:422 read_daemon_response` / `:443 write_daemon_response` |
| CLI 分派 | `src/main.rs:265 run` / `:372 run_exec` / `:296 print_help` |
| 参数解析 | `src/args.rs:6 parse_global_args` / `:56 take_option` |
| 命令策略 | `src/config.rs:423 validate_command` |
| 文件上传字节 | `src/transfer.rs:255 upload_bytes_with_sftp_async` |
| 安全引用 | `src/utils.rs:43 shell_single_quote` / `:134 ensure_local_path_allowed` |
| 错误类型 | `src/error.rs:2 AppError` |
| wf-agent 执行器 trait | `wf-tools/src/executor/trait_def.rs` |
| wf-agent 结果类型 | `wf-types/src/tool/execution.rs` |
| wf-agent 风险分级 | `wf-types/src/tool/risk_level.rs` |
| wf-agent MCP 连接管理 | `wf-tools/src/mcp/connection.rs` |
