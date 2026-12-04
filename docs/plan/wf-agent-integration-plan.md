# wf-agent 集成设计方案（wf-integration 接入远程工具执行）

> 版本：v0.6.0 计划（设计稿，本阶段暂不实施）
> 日期：2026-12-04
> 主项目：`ssh-wrapper` @ main `c246811`（v0.5.0）
> 对接目标：`wf-agent` 工具执行子系统（`wf-tools` / `wf-integration`）
> 配套文档：`docs/plan/remote-tool-execution-plan.md`（ssh-wrapper 侧工具执行层设计）

---

## 1. 结论摘要

1. **接入点选在 `wf-integration`，与现有的 `code_context` 完全同构。**
   wf-agent 已有现成范式：`wf-integration` 负责"对接外部服务/进程"，`wf-tools/src/predefined/code_context.rs` 作为薄封装把能力注册为工具。
   `remote_tool` 只需复制这条通路：**`wf-integration::remote_tool`（CLI 客户端） + `wf-tools::predefined::remote_tool`（工具定义 + handler）**。

2. **本阶段采用 CLI 接入：wf-agent 以子进程方式调用 `ssh-wrapper tool run --json`。**
   进程级、协议级解耦，双方可独立发版；`ssh-wrapper` 输出稳定的结构化 JSON 即为契约。
   备选的 MCP 接入（把 `ssh-wrapper mcp-serve` 作为 sidecar，走 wf-agent 既有 `McpExecutor`）留作 P4 增强，不改变本方案分层。

3. **`ssh-wrapper` 不需要导入 `wf-agent` 的任何包。**
   依赖方向必须是单向的 **agent（决策）→ execution backend（执行）**。
   反向导入会造成环依赖，并把 wf-agent 的重量级 workspace（tokio full、reqwest、rmcp、sandbox、sqlite）拖进 ssh-wrapper。
   即使未来 ssh-wrapper 成为 wf-agent 的 submodule，也应是"wf-agent 侧用 path/CLI 依赖 ssh-wrapper"，方向不变。

4. **ssh-wrapper 侧本阶段只交付"基础框架"：结构化执行内核 + `tool` CLI + `--json` 契约。**
   这正是 wf-integration 的 CLI 接入所需的最小对端；把"远程执行"稳定成可被 agent 消费的工具后端。

---

## 2. wf-agent 工具执行模块回顾（接入对象）

### 2.1 分层与依赖方向

```
foundation: wf-types / wf-common / wf-core / wf-plugin-sdk
infra:      wf-integration  ← 对接外部服务/进程（HTTP client + sidecar 管理 + code_context）
engine:     wf-tools        ← 工具定义/注册/执行器；predefined 薄封装各能力
            wf-agent        ← Agent 循环 + ToolExecutionCoordinator
app:        wf-api / wf-server / wf-runtime / cli
```

- **`wf-integration`** 只依赖 `wf-types`、`wf-common`，不依赖 `wf-tools`。它的职责是"把外部世界（HTTP 服务、被监管的子进程）抽象成 Rust 调用"。
- **`wf-tools`** 依赖 `wf-integration`（如 `predefined/code_context.rs` 里 `use wf_integration::{FoldBatchItem, ...}`），把外部能力包成 `ToolDefinition` + handler，注册进 `ToolRegistry`。
- **`wf-agent`** 的 `ToolExecutionCoordinator` 负责"曝光→审批→hook→失败保护→检查点→超时/取消→并发"的编排，最终调用 `ToolRegistry.execute_tool`。

### 2.2 关键类型（接入会用到）

| 类型/接口 | 位置 | 说明 |
|---|---|---|
| `ToolExecutor` trait | `wf-tools/src/executor/trait_def.rs` | `execute(tool, params, options, ctx) -> ToolResult<ToolExecutionResult>` |
| `ToolRegistry` | `wf-tools/src/registry.rs` | `execute_tool` / `get_executor` / 注册 |
| `ToolDefinition`（schema 单一来源） | `wf-tools/src/predefined/schema.rs` | `tool_def()` 派生注册用 Tool 与 LLM 用描述 |
| `StatelessAsyncHandler` | `wf-tools/src/executor/stateless.rs` | 无状态异步 handler 类型 |
| `CliExecutor` | `wf-tools/src/executor/cli.rs` | **子进程执行外部二进制的现成执行器**（超时/截断/exit_code） |
| `ToolExecutionResult` | `wf-types/src/tool/execution.rs` | `success/result/error/error_code/retryable/truncated/output_path` |
| `ToolRiskLevel` | `wf-types/src/tool/risk_level.rs` | ReadOnly/Write/Execute/... |
| `ToolApprovalCoordinator` | `wf-tools/src/approval.rs` | 调用前审批（路径/命令三态/风险分级） |
| `start_sidecar` / `SidecarSpec` | `wf-integration/src/transport/sidecar.rs` | 监管本地子进程（启动探活、崩溃重启、退出清理） |

### 2.3 `code_context` 接入范式（要复制的样板）

```rust
// wf-tools/src/predefined/code_context.rs
use wf_integration::{FoldBatchItem, FoldBatchRequest, FoldClient};   // 1. 依赖 integration 包
pub static CODE_SEARCH: ToolDefinition = ToolDefinition {            // 2. 定义 schema
    id: "code_search", tool_type: Stateless, risk_level: ReadOnly, ...
    parameters: &[ToolParameter { name: "query", r#type:"string", required:true, ... }],
};
// handler：参数校验 + 委托 wf-integration，无传输细节                // 3. 薄 handler
```

> **结论：`remote_tool` 就照这条通路做**——`wf-integration` 加一个 `remote_tool` 模块（CLI 客户端），`wf-tools/predefined/remote_tool.rs` 加工具定义与 handler。

---

## 3. 集成架构（本阶段：CLI 接入）

### 3.1 全景

```
┌─────────────────────────── wf-agent 进程 ───────────────────────────┐
│                                                                     │
│  Agent 循环 / ToolExecutionCoordinator                              │
│      │  execute_tool(tool_id, params, ...)                          │
│      ▼                                                              │
│  wf-tools::ToolRegistry                                             │
│      │  分派到 remote_tool 的 executor                               │
│      ▼                                                              │
│  wf-tools::predefined::remote_tool   (ToolDefinition + handler)     │
│      │  use wf_integration::remote_tool::SshWrapperClient           │
│      ▼                                                              │
│  wf-integration::remote_tool                                        │
│      │  tokio::process::Command                                     │
│      │  $ ssh-wrapper tool run <tool> --conn <name> --args <json> --json
│      └──────────────┬───────────────────────────────────────────────┘
└─────────────────────┼───────────────────────────────────────────────┘
                      │  子进程 + stdout JSON（进程级契约）
                      ▼
          ┌───────────────────────────┐        SSH exec / SFTP
          │   ssh-wrapper (子进程)      │ ────────────────────────▶ 远端主机
          │   tool run --json          │
          └───────────────────────────┘
```

- **决策与执行分离**：wf-agent 只做"选工具、拼参数、渲染结果"；ssh-wrapper 只做"授权 + 远程执行 + 结构化返回"。
- **契约面**：只有一条命令行 + 一份 JSON（`ToolResult`）。两边可独立测试、独立发版。
- **超时/取消**：wf-agent 侧 `CliExecutor`/`tokio::process` 施加外层超时并 `kill` 子进程；ssh-wrapper 内部再做 SSH 执行超时。双保险。

### 3.2 为什么 CLI 接入是本阶段的正确选择

| 维度 | CLI 子进程接入 | 直接依赖库（lib） | MCP 接入 |
|---|---|---|---|
| 依赖耦合 | 仅二进制路径 | 需同 workspace / path 依赖 | 需 MCP transport |
| 发版解耦 | 强（各自发版） | 弱（同仓编译） | 强 |
| 实现成本 | 低 | 中（需暴露稳定 lib API） | 中（需 mcp-serve） |
| 失败隔离 | 强（子进程崩溃不影响父） | 弱（panic 传播） | 强 |
| 本阶段适配 | ✅ 首选 | 后续 | P4 增强 |

> 用户明确"暂时采用 CLI 接入方法"，与上表一致。

---

## 4. `wf-integration::remote_tool` 模块设计

### 4.1 目标

把"调用 ssh-wrapper CLI 执行一个工具并解析结构化结果"封装成一个类型化客户端，供 `wf-tools` 薄 handler 调用。**不引入任何 wf-agent 之外的新依赖方向**（仍只依赖 `wf-types`/`wf-common` + 已有 `tokio`/`serde`）。

### 4.2 模块结构

```
crates/infra/wf-integration/src/remote_tool/
├── mod.rs          # 导出 config / client / error
├── config.rs       # RemoteToolConfig（binary 路径、连接名、超时、预算）
├── client.rs       # SshWrapperClient：list_tools / run_tool
└── error.rs        # RemoteToolError（映射 ssh-wrapper ErrorCode）
```

### 4.3 配置（`RemoteToolConfig`）

```rust
// wf-integration/src/remote_tool/config.rs
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteToolConfig {
    /// ssh-wrapper 可执行文件路径；相对名走 PATH 解析
    pub binary: String,
    /// 默认连接名（对应 ssh-wrapper config.json 的 connection.name）
    pub default_connection: Option<String>,
    /// 单个工具调用整体超时（含建连），毫秒
    pub timeout_ms: u64,
    /// 透传给 ssh-wrapper 的 --config（可选）
    pub config_path: Option<String>,
    /// 子进程输出上限（防止超大 stdout 撑爆内存）
    pub max_output_bytes: usize,
    /// 是否强制 --no-cache（调试用，跳过 daemon）
    pub no_cache: bool,
}
```

- 配置来源：`tools.toml` 的 `[remote_tool]` 段（与 `[code_context]` 并列），由 runtime 装配时构造，不保存任何 SSH 凭据（凭据在 ssh-wrapper 的 config/secrets 中）。

### 4.4 客户端（`SshWrapperClient`）

```rust
// wf-integration/src/remote_tool/client.rs
pub struct SshWrapperClient { config: RemoteToolConfig }

impl SshWrapperClient {
    pub fn new(config: RemoteToolConfig) -> Self;

    /// 通过 `ssh-wrapper tool list --json` 拉取工具清单（name/description/inputSchema）
    pub async fn list_tools(&self) -> Result<Vec<RemoteToolSpec>, RemoteToolError>;

    /// 通过 `ssh-wrapper tool run <tool> --conn <c> --args <json> --json` 执行
    pub async fn run_tool(
        &self,
        tool: &str,
        args: &serde_json::Value,
        connection: Option<&str>,
    ) -> Result<RemoteToolOutcome, RemoteToolError>;
}
```

实现要点：

1. **拼命令**：`Command::new(&config.binary).args(["tool","run",tool,"--conn",conn,"--args",&args_json,"--json"])`；
   有 `config_path` 追加 `--config <path>`；`no_cache` 追加 `--no-cache`。
2. **超时与 kill**：`tokio::time::timeout(config.timeout_ms, child.wait_with_output())`，超时则 `child.kill().await`，映射 `RemoteToolError::Timeout`。
3. **输出限制**：读取时按 `max_output_bytes` 截断，置 `truncated`。
4. **解析**：把 stdout 反序列化为 `RemoteToolOutcome`（对应 ssh-wrapper `ToolResult`）；非 JSON 或解析失败 → `Protocol` 错误（附前 300 字节）。
5. **退出码语义**：ssh-wrapper `tool run` 约定"无论工具成功与否都退出 0，成败体现在 JSON 的 `success` 字段"——这样 agent 能拿到完整 `stdout/stderr/error` 而不是丢失在进程退出码里。**（这是 CLI 契约的关键约定，见 §5.3）**

### 4.5 结果与错误类型

```rust
// wf-integration/src/remote_tool/mod.rs
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteToolSpec {
    pub name: String,
    pub description: String,
    /// ssh-wrapper 给出的 JSON Schema（draft-07 子集）
    pub input_schema: serde_json::Value,
    pub risk_level: String,   // read_only / write / execute
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteToolOutcome {
    pub success: bool,
    pub tool: String,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub data: Option<serde_json::Value>,
    pub error: Option<RemoteToolFailure>,
    pub duration_ms: u64,
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteToolFailure {
    pub code: String,       // 映射 ssh-wrapper ErrorCode
    pub message: String,
    #[serde(default)]
    pub retryable: bool,
    pub hint: Option<String>,
}

#[derive(Debug, Clone)]
pub enum RemoteToolError {
    BinaryNotFound(String),   // ssh-wrapper 不在 PATH / 路径错误
    SpawnFailed(String),
    Timeout { timeout_ms: u64 },
    NonZeroExit { code: i32, stderr: String }, // ssh-wrapper 自身崩溃（非工具失败）
    Protocol(String),         // stdout 不是合法 ToolResult JSON
    Io(String),
}
```

> 关键区分：**`RemoteToolError` 表示"调用 ssh-wrapper 这件事失败"**（进程没起来、超时、协议坏）；
> **`RemoteToolOutcome.success=false` 表示"工具执行失败但调用链正常"**（远端非零退出、授权拒绝等）。二者不可混用，否则上层无法区分"重试调用"与"重试工具"。

### 4.6 与 wf-agent 审批/沙箱的衔接

- **审批前置在 wf-agent 侧**：`ToolRegistry` 注册的 `remote_tool` 工具带 `risk_level`（镜像 ssh-wrapper 的风险级），`ToolApprovalCoordinator` 在调用前统一审批。ssh-wrapper 内部还有自己的 `ToolPolicy` 二次校验，形成"双门"。
- **沙箱**：本地子进程（ssh-wrapper）可由 `CliExecutor` 的 `sandbox_policy` 施加本地 seccomp/rlimit（可选）；远端隔离由远端主机负责。

---

## 5. `wf-tools::predefined::remote_tool` 薄封装设计

### 5.1 与 code_context 同构

```rust
// wf-tools/src/predefined/remote_tool.rs
use wf_integration::remote_tool::{SshWrapperClient, RemoteToolConfig};

pub static EXEC_REMOTE: ToolDefinition = ToolDefinition {
    id: "remote_exec",
    tool_type: ToolType::Stateless,
    risk_level: ToolRiskLevel::Execute,
    category: "remote",
    description: "在配置的 SSH 目标主机上执行命令并返回结构化结果",
    parameters: &[ ToolParameter { name: "command", r#type: "string", required: true, ... } ],
    ...
};

/// 从 SSH-wrapper tool list --json 动态发现并注册全部远端工具
pub async fn register(registry: &mut ToolRegistry, client: Arc<SshWrapperClient>) {
    for spec in client.list_tools().await.unwrap_or_default() {
        registry.register_stateless_async(spec.name, /* handler: 调 client.run_tool */);
    }
}
```

### 5.2 两种注册策略（二选一或并存）

| 策略 | 说明 | 优点 | 缺点 |
|---|---|---|---|
| **动态发现** | 启动时 `list_tools()` 拉取 ssh-wrapper 工具清单，逐个注册 | 远端工具演进无需改 wf-agent | 启动依赖 ssh-wrapper 可用 |
| **静态镜像** | 在 `remote_tool.rs` 里硬编码与 ssh-wrapper 对齐的工具定义 | 启动不依赖网络/子进程 | 两边 schema 需手动同步 |

> 建议：**静态镜像为默认（稳定、零启动依赖）+ 动态发现为可选增强**。与 wf-agent "schema 单一来源"理念一致。
> 若采用动态发现，可复用 wf-agent MCP 注册里的 `convert_input_schema` 把 ssh-wrapper 的 JSON Schema 转为 `ToolParameterSchema`。

### 5.3 CLI 契约（ssh-wrapper 必须遵守）

这是本方案对 ssh-wrapper 的**硬性接口约定**，也是本阶段 ssh-wrapper 基础框架要保证的：

```
# 列出工具及 schema
ssh-wrapper tool list --json
# stdout: [{ "name": "...", "description": "...", "inputSchema": {...}, "riskLevel": "..." }, ...]

# 执行一个工具
ssh-wrapper tool run <tool> --conn <name> --args '<json-object>' --json
# stdout: ToolResult JSON（见下）
# exit code: 恒为 0（除非 ssh-wrapper 自身参数/二进制错误）
```

`ToolResult` JSON（ssh-wrapper `src/tool/result.rs` 序列化）：

```jsonc
{
  "success": true,
  "tool": "exec",
  "exitCode": 0,
  "stdout": "hello\n",
  "stderr": "",
  "data": null,                       // 文件类工具的结构化返回
  "error": null,                      // 失败时为 {code,message,hint,retryable}
  "durationMs": 42,
  "truncated": false,
  "retryCount": 0
}
```

> 约定"成功也退出 0、失败也退出 0"的理由：让 agent 通过 JSON 拿到完整 `stderr`/`error.code`；若用进程退出码表达工具失败，stderr 会被 shell/管道吞掉。**ssh-wrapper 自身不可恢复的用法错误（未知子命令等）仍返回非零。**

---

## 5.5 工具对等映射：让 wf-agent 的本地工具"透明地"在远端执行

> 目标场景：工程师连到一台**远端编译服务器**上改 Linux 内核源码。本地不保留任何源码克隆，但希望像操作本地文件一样使用 Agent —— `read_file`/`edit`/`grep`/`glob`/`execute_command` 等**全部作用于远端**。SSH 对 Agent 完全透明，客户端获得"类原生"体验。

本节说明如何把 wf-agent 的**原生本地工具集**映射为 ssh-wrapper 的**远程工具集**，以及如何把映射层放在 `wf-integration::remote_tool` 里，使上层 Agent/提示词/工具 schema 都不需要改动。

### 5.5.1 核心思想：同名替换执行后端，而非新增工具

- **不是**让 Agent 学会使用 `remote_exec` 之类的新工具（这会改变提示词、增加认知负担）。
- **而是**在工具注册阶段，把 wf-agent 原有的同名工具（`read_file`、`execute_command` …）的**执行器**替换为"转发到 ssh-wrapper"的实现，**工具名、schema、风险级保持一致**。
- 于是 Agent 的"心智模型"仍是本地文件与本地 shell，但每次调用都被透明重定向到远端主机。这就是"客户端类原生体验"的关键。

```
Agent 视角：read_file({path:"kernel/sched/core.c"})   ← 以为在本地
实际执行：ssh-wrapper tool run read_file --conn build-server \
              --args '{"path":"/home/dev/linux/kernel/sched/core.c"}'
返回：与本地 read_file 完全相同的 ToolResult（内容/错误码一致）
```

### 5.5.2 工具映射表（wf-agent → ssh-wrapper）

| wf-agent 原生工具 | ssh-wrapper 工具 | 对等度 | 说明 / 注意 |
|---|---|---|---|
| `read_file` | `read_file` | ✅ 完全 | 支持 `max_bytes`；远端文件字节透明 |
| `write_file` | `write_file` | ✅ 完全 | `create_dirs` 映射父目录创建 |
| `list_files` | `list_dir` | ✅ 完全 | 递归开关对齐 |
| `grep_search` | `grep` | ✅ 基本对等 | 均为 `grep -rn`；`glob` 过滤（`--include`）对齐 |
| `glob_search` | `glob` | ✅ 基本对等 | 均为 `find -name`；复杂 glob 可回退 `exec` |
| `execute_command` | `exec` | ✅ 完全 | `cwd`→`directory`，`pty`/`timeout` 直通 |
| `stat`（元数据） | `stat` | ✅ 完全 | size/类型/权限 |
| 删除文件/目录 | `remove` | ✅ 完全 | `remove` 为写操作，默认高风险 |
| `edit_file` / `apply_patch` / `apply_diff` | **缺失（需补充）** | ⚠️ 需扩展 | ssh-wrapper 基础框架暂无 patch 类工具。方案见 5.5.3 |
| `execute_in_session`（有状态 shell） | **缺失（需补充）** | ⚠️ 需扩展 | 需持久 SSH 会话；基础框架用 `exec` 降级，见 5.5.5 |
| `code_symbols`/`code_references`/`code_definition` | 无 | ❌ 不支持 | 需要远端 LSP/索引服务；降级为 `grep`，见 5.5.6 |
| `upload`/`download`（本地⇄远端文件） | `upload`/`download` | ✅ 可选 | 用于把本地构建产物/配置送到远端，或取回产物 |

> 结论：**8 个核心工具已可 1:1 映射**，覆盖"读、写、列、搜、查、跑命令、看元数据、删" —— 足以支撑"远端改内核源码并编译"的闭环。差距集中在 **patch 类编辑**与**有状态 shell 会话**，见下文补齐方案。

### 5.5.3 补齐 `edit_file`/`apply_patch`（内核对改源码最关键）

内核开发的高频操作是"精确替换/打补丁"。三种实现路径，按优先级：

1. **ssh-wrapper 新增 `apply_patch` 工具（推荐，对等最好）**：入参 `{path, patch}`，远端以 `git apply` / `patch -p1` 或内建的 search-replace 引擎落地；返回 `{changed:bool, hunks:int}`。与 wf-agent 的 `apply_patch` 语义一致，且原子、可审计。
2. **`edit_file` 组合实现**：`read_file` → 在 `wf-integration` 内做字符串替换 → `write_file` 回写。适合小改动，但需处理并发一致性与大文件。
3. **兜底 `exec`**：让 Agent 用 `exec` 执行 `sed`/`python` 打补丁（不推荐，绕过结构化校验与审批）。

> 本阶段 ssh-wrapper 基础框架已具备 `read_file`/`write_file` 原语，路径 2 可立即工作；建议 P2 在 ssh-wrapper 增加 `apply_patch` 工具以获得与 wf-agent 完全对等的补丁体验。

### 5.5.4 路径映射与虚拟根（保证安全与"本地路径"错觉）

- 每个远程连接配置一个 `remote_root`（如 `/home/dev/linux`）。
- **入参重写**：wf-agent 传入的 `path`（无论相对还是"以为的绝对路径"）统一解析为 `remote_root + relative`，并做 `..` 越界规范化（fail-closed，落在 `remote_root` 外直接 `policy_denied`）。
- **出参反写（可选）**：若上层希望看到"本地相对路径"（如 `kernel/sched/core.c` 而非 `/home/dev/linux/kernel/sched/core.c`），在 `remote_tool` 层把结果里的路径反写为客户端视图。默认保持远端真实路径更利于排查。
- 该虚拟根与 ssh-wrapper 现有的 `allowedLocalPaths`/路径安全工具（`ensure_remote_relative`）同源，复用其规范化逻辑。

### 5.5.5 有状态 shell 会话（`execute_in_session`）的对等

wf-agent 的 `execute_in_session` 允许在一个长期 shell 里 `cd`、`export`、保持环境（编译内核时常用）。映射有两种：

- **基础框架（本阶段）**：降级为独立 `exec`（每次 `cd -- <dir> && <cmd>`）。语义差异：环境变量、`cd`、后台作业不跨调用保留。对大多数"一条命令完成"的编译操作无影响，需在工具描述中注明"无持久会话"。
- **增强（P4/MCP）**：`ssh-wrapper mcp-serve` 常驻并维护**持久 SSH 会话**，wf-agent 通过 MCP 的 `execute_in_session`/`shell_*` 工具与远端会话交互，实现真正的多步会话（`cd`、`export CC=...`、增量 `make`）。

### 5.5.6 无法对等工具的策略：显式降级，不静默

| 缺失能力 | 降级策略 |
|---|---|
| LSP 语义索引（symbols/references/definition） | 用 `grep`/`glob` 近似；结果标注 `degraded:true`，让 Agent 知道精度下降 |
| 有状态 shell | 独立 `exec`（见 5.5.5），工具描述注明无持久会话 |
| 本地 Git 高级操作 | 直通 `exec` 调远端 `git`（远端已有仓库时天然可用） |
| 二进制/大文件读 | `read_file` 的 `max_bytes` + `truncated` + `output_path`（后续落盘回读） |

> 原则：**凡不能 1:1 的，都要在 ToolResult 里显式标注 `degraded`/`error.code`，绝不"假装成功"**，否则会破坏"原生体验"的可信度。

### 5.5.7 结果保真：把 ssh-wrapper `ToolResult` 映射回 wf-agent `ToolExecutionResult`

| ssh-wrapper `ToolResult` | wf-agent `ToolExecutionResult` |
|---|---|
| `success` | `success` |
| `exitCode`/`stdout`/`stderr` | 并入 `result`（JSON `{exit_code,stdout,stderr}`）或文本 content |
| `data`（文件类结构化返回） | `result` 原样承载 |
| `error.code` | `error_code`（按下表映射） |
| `error.retryable` | `retryable` |
| `truncated`/`output_path` | `truncated`/`output_path` |
| `durationMs` | `execution_time` |

**错误码映射**（ssh-wrapper `ErrorCode` → wf-agent `ToolFailureCode`）：

| ssh-wrapper | wf-agent | 说明 |
|---|---|---|
| `not_found` | `not_found` | 工具/路径不存在 |
| `param_invalid` | `param_invalid` | 参数非法 |
| `policy_denied` | `tool_blocked`（或 `approval_denied`） | 双门授权拒绝 |
| `timeout` | `timeout` | 可重试 |
| `non_zero_exit` | `tool_reported_failure` | 命令执行失败（非工具故障） |
| `connect_failed`/`auth_failed`/`host_key_mismatch` | `upstream_error` | 传输/认证层故障 |
| `io_error` | `internal`/`upstream_error` | SFTP/IO 故障 |
| `truncated` | （成功 + truncated 位） | 非失败 |

> 关键区分沿用 §4.5：`RemoteToolError`（调用失败）映射为 wf-agent 的 `upstream_error`；`ToolResult.success=false`（工具失败）映射为工具级失败码。二者不可混淆。

### 5.5.8 透明化落点：在 `wf-integration` 内做"工具代理层"

推荐用**代理注册**而非改动 wf-agent 核心：

1. `wf-integration::remote_tool` 增加一个 `RemoteToolProxy`，内部持有 `SshWrapperClient` 与 `remote_root`。
2. `wf-tools::predefined::remote_tool::register_overrides()` 在启动时，用**与 wf-agent 原生工具相同的 name/schema** 注册（覆盖或包裹）其执行器，底层转发到 ssh-wrapper。
3. 是否启用代理由配置开关决定：`[remote_tool].enabled` + `mode="proxy"`。未启用时行为完全等同本地工具；启用时"整套本地工具被重定向到远端"。
4. 上层 `ToolRegistry`/`ToolExecutionCoordinator`/**审批/沙箱/检查点全都不变**——这正是"透明"的含义。

```
配置 [remote_tool]
  enabled   = true
  mode      = "proxy"        # proxy: 同名覆盖本地执行器；native: 仅注册 remote_* 工具
  binary    = "ssh-wrapper"
  connection= "build-server"
  remote_root = "/home/dev/linux"
  default_write = "approval" # 写/删除类工具走审批
```

### 5.5.9 场景走查：在远端编译服务器改内核、本地不克隆

```
1) grep_search  {pattern:"do_exit", path:"kernel/"}
      → ssh-wrapper grep  → /home/dev/linux/kernel/... 命中
2) read_file    {path:"kernel/exit.c"}
      → ssh-wrapper read_file（远端读取，本地无文件）
3) apply_patch / edit_file {path:"kernel/exit.c", ...}
      → 远端原地修改
4) execute_command {command:"make -j$(nproc) kernel/exit.o", directory:"/home/dev/linux"}
      → ssh-wrapper exec 在远端编译（编译产物只存在于编译服务器）
5) grep_search  {pattern:"..."}  再次验证
```

全过程：**本地零源码副本、零编译产物**；Agent 的工具调用与本地开发几乎无异；每一步都经 ssh-wrapper 结构化返回 `exitCode/stdout/stderr/error.code`，wf-agent 的审批与结果渲染照常工作。这就是"SSH 对 wf-agent 透明 + 客户端类原生体验"的落地形态。

### 5.5.10 与"是否需要导入 wf-agent 包"的一致性

上述映射**完全通过 CLI 契约完成**（`tool run/list --json`），`RemoteToolProxy` 位于 wf-agent 侧、调用 ssh-wrapper 子进程。因此 **ssh-wrapper 依旧不需要也不导入 wf-agent 的包**，"透明"是在 wf-agent 的 integration 层实现的，而非让 ssh-wrapper 感知 wf-agent。

---

## 6. ssh-wrapper 是否需要导入 wf-agent 的包？

### 6.1 结论：**不需要，且不应导入。**

### 6.2 论证

1. **依赖方向应单向**：`wf-agent(决策/编排)` → `ssh-wrapper(远程执行)`。若 ssh-wrapper `import wf-agent`，形成双向/环依赖，破坏分层。
2. **依赖体积与编译成本**：wf-agent 是重量级 workspace（`tokio` full、`reqwest`、`rmcp`、`wf-sandbox`(seccomp/landlock)、`sqlite` 等）。ssh-wrapper 目前仅 `russh`+`tokio` 等轻量依赖（7k 行小工具）。导入会让依赖树与编译时间数量级膨胀，违背其"单一职责 CLI"定位。
3. **进程级契约已足够**：CLI + JSON 是稳定的防腐层；两边可独立发版、独立测试、崩溃隔离。
4. **submodule 场景也无需反向依赖**：即使未来 ssh-wrapper 成为 wf-agent 仓库的 submodule/workspace member，正确形态是**wf-agent 侧以 path 依赖或 CLI 依赖 ssh-wrapper**（`wf-integration` 已通过 CLI 依赖它），**方向仍是 wf-agent → ssh-wrapper**。ssh-wrapper 对 wf-agent 一无所知。

### 6.3 三种未来形态对比

| 形态 | ssh-wrapper 导入 wf-agent？ | 交互方式 | 推荐 |
|---|---|---|---|
| A. 独立进程 + CLI（本阶段/默认） | 否 | 子进程 `tool run --json` | ✅ |
| B. 独立进程 + MCP | 否 | `mcp-serve` + MCP client | P4 增强 |
| C. submodule / workspace member | 否 | wf-agent 侧 path 依赖其 lib 或继续 CLI | 可选，方向不变 |

> 无论哪种，ssh-wrapper 都保持"不知道 wf-agent 存在"的纯净后端定位。

---

## 7. 未来：ssh-wrapper 作为 wf-agent submodule 的改造路径

若后续决定深度融合：

1. **仓库层**：ssh-wrapper 作为 `wf-agent/third_party/ssh-wrapper` 或独立 submodule 挂入。
2. **依赖层**：`wf-integration/Cargo.toml` 增加 `ssh-wrapper = { path = "../../third_party/ssh-wrapper" }`（**wf-agent 依赖 ssh-wrapper，不反向**）。此时可绕过 CLI 直接调其 `tool` 模块的 Rust API（本阶段改造已把 `tool` 模块做成 `pub`，为 lib 复用预留）。
3. **进程层**：仍可保留 `tool run --json` CLI 作为调试/脚本入口；lib API 与 CLI 共享同一 `ToolRegistry`（本阶段已按此设计）。
4. **不改方向**：ssh-wrapper 依旧零 wf-agent 依赖。

> 本阶段 ssh-wrapper 的改造（`src/tool/*` 对外 `pub`、`ToolResult` 稳定序列化）已为该路径预留接口。

---

## 8. 分阶段实施计划（本阶段不实施 wf-agent 侧）

| 阶段 | 内容 | 负责侧 | 状态 |
|---|---|---|---|
| **P0（本阶段）** | ssh-wrapper 实现 `tool` 基础框架 + `--json` 契约（§5.3） | ssh-wrapper | **本次交付** |
| P1（本阶段） | wf-agent 侧 **仅设计**（本文档），不写代码 | wf-agent | **仅设计** |
| P2 | `wf-integration::remote_tool` 落地（config/client/error） | wf-agent | 待排期 |
| P3 | `wf-tools::predefined::remote_tool` 落地 + 注册 + 审批接线 | wf-agent | 待排期 |
| P4 | MCP 接入（`ssh-wrapper mcp-serve` sidecar）作为增强 | 双方 | 待排期 |
| P5 | submodule/lib 深度融合（可选） | 双方 | 待定 |

**本阶段边界**：只做 ssh-wrapper 侧基础框架；wf-agent 侧只产出本文档，**不修改 wf-agent 仓库、不提交其代码**。

---

## 9. 安全、审批与可观测性

| 维度 | 设计 |
|---|---|
| 双门授权 | wf-agent `ToolApprovalCoordinator`（调用前）+ ssh-wrapper `ToolPolicy`（执行前），任一门拒绝即不执行 |
| 凭据 | 凭据只在 ssh-wrapper 的加密 config/secrets；wf-agent 配置不含 SSH 秘密 |
| 最小暴露 | 动态发现可按 `risk_level` 过滤；`remove`/`write` 类默认需审批 |
| 审计 | ssh-wrapper `tool run` 输出统一 `ToolResult`；wf-agent 侧记 `ToolCallRecord`；两边可按 `request id`（可选）关联 |
| 可观测 | 结构化 `duration_ms`/`exit_code`/`truncated` 支撑指标与告警；`RemoteToolError` 与工具失败分开统计 |
| 大输出 | `max_output_bytes` 双层限流（wf-agent 子进程读 + ssh-wrapper exec_capture） |

---

## 10. 风险与待定项

| 项 | 说明 | 处置 |
|---|---|---|
| CLI 契约漂移 | ssh-wrapper 改 `--json` 格式会破坏 wf-integration | 契约纳入 ssh-wrapper 测试（快照），版本化；`tool list --json` 带 schema 版本字段（可选） |
| 子进程开销 | 每次工具调用 fork 一个进程 | 后续可用 daemon/常驻 `mcp-serve` 复用连接；P4 解决 |
| 超时归属 | 双层超时可能误判 | 明确：wf-agent 外层超时 > ssh-wrapper 内层 SSH 超时，预留缓冲 |
| 远端工具与本地工具同名 | `remote_exec` vs 本地 `execute_command` | 统一加 `remote_` 前缀命名空间 |
| 动态发现启动依赖 | 启动时 ssh-wrapper 不可用 | 默认静态镜像；动态发现失败降级为空集并告警 |

---

## 11. 附录：接入相关文件清单（wf-agent）

| 文件 | 作用 |
|---|---|
| `crates/infra/wf-integration/src/lib.rs` | integration 模块导出总览（新增 `pub mod remote_tool;`） |
| `crates/infra/wf-integration/src/transport/sidecar.rs` | 子进程监管（P4/MCP sidecar 复用） |
| `crates/engine/wf-tools/src/predefined/code_context.rs` | **接入范式样板**（薄封装 integration） |
| `crates/engine/wf-tools/src/predefined.rs` | 工具聚合与注册入口（新增 `remote_tool` 到 `ALL`/`register`） |
| `crates/engine/wf-tools/src/executor/cli.rs` | 子进程执行器（超时/截断/exit_code 参考） |
| `crates/engine/wf-tools/src/registry.rs` | `ToolRegistry` 注册与 `execute_tool` |
| `crates/foundation/wf-types/src/tool/execution.rs` | `ToolExecutionResult`（结果映射） |
| `crates/foundation/wf-types/src/tool/risk_level.rs` | 风险分级 |
| `crates/engine/wf-tools/src/approval.rs` | 审批协调器（双门之一） |
