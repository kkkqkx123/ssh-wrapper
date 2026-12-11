---
name: ssh-remote-ops
description: |
  使用 ssh-wrapper 二进制安全地操作远程主机：远程执行命令、读写/传输文件、搜索远程文件系统、按 profile 同步部署项目，或将远程工具以 MCP 服务接入 AI Agent。
  当用户需要连接或操作远程服务器（SSH）、上传下载文件到服务器、远程执行命令、部署/同步项目到远程主机、本地端口转发，或配置/使用 ssh-wrapper 时触发。
  触发词：ssh-wrapper、远程执行、远程服务器、SSH 命令、上传到服务器、下载远程文件、远程文件操作、同步部署、远程部署、mcp-serve。
allowed-tools: Bash(ssh-wrapper:*) Bash(echo:*) Bash(which:*)
---

# ssh-remote-ops

通过 `ssh-wrapper` 操作远程主机。它是一个 JSON 配置驱动的 SSH 封装工具：
凭据只存在配置文件中，永远不出现在命令行；后台 daemon 池化连接，重复调用不重复握手。

## 权威来源

当本 Skill 与实际二进制不一致时，以二进制为准：

- `ssh-wrapper help <command>` — 内置命令参考
- `ssh-wrapper tool list --json` — 实时工具表与输入 schema
- 仓库内 `docs/user-guide/` 与 `example.config.json` / `example.sync.json`

## Step 1: 环境检查

1. 确认二进制存在：`which ssh-wrapper` 或 `ssh-wrapper -v`。
   不存在时：若在项目源码目录内，`cargo build --release` 构建后将
   `target/release/ssh-wrapper` 加入 PATH 或直接用全路径调用；否则告知用户安装。
2. 查看可用连接：`ssh-wrapper list`（恒为 JSON 数组，字段 name/host/port/username）。
3. 无连接或列表为空 → 引导配置：
   - `ssh-wrapper init-config [--config <path>] [--force]` 生成示例配置；
   - 编辑 `<config 目录>/config.json`，填入 host/port/username 与认证方式
     （`privateKey` 或 `passwordRef` 引用加密 secrets，不写明文密码）；
   - 完整字段与安全策略见 [references/cli-commands.md](references/cli-commands.md)。

## Step 2: 选择接口

| 需求 | 用什么 |
|---|---|
| 一次性命令（查状态、看日志、重启服务） | `exec` |
| 单文件/目录上传下载 | `upload` / `download` |
| 多步结构化远程操作（读/写/搜索/改文件、打补丁） | `tool run <tool> --args-stdin` |
| 项目级同步/部署（bundle/incremental/artifact） | `sync` |
| 把远程工具作为 MCP 服务长期接入 Agent | `mcp-serve` |
| 本地端口转发 | `forward` |
| 交互式人工调试 | `shell`（需 TTY，Agent 不要调用） |

接口详情：CLI 见 [references/cli-commands.md](references/cli-commands.md)，
tool 接口见 [references/tool-interface.md](references/tool-interface.md)，
sync 见 [references/sync-deploy.md](references/sync-deploy.md)，
MCP 接入见 [references/mcp-integration.md](references/mcp-integration.md)。

## Step 3: 执行与结果判读

- `exec`：非零远程退出码即本地报错（消息含 stdout/stderr/退出码）；退出码 0 = 成功。
- `tool run`：**退出码恒为 0（只要调用本身成功）**，必须读取 JSON 的 `success`
  字段判断工具成败；`truncated=true` 时完整输出在 `outputPath` 指向的溢出文件。
- `sync`：退出码 `4` = 并发冲突（本地锁/远程 lease/基线变更），先跑 `status`
  或 `--dry-run` 诊断，不要盲目重试。
- `shell` 透传远程退出码。

## 硬约束

1. **参数不进进程表**：`tool run` 的工具参数只能通过 `--args-stdin` 以 JSON
   对象从 stdin 传入（如 `echo '{"command":"uptime"}' | ssh-wrapper tool run exec -c <conn> --args-stdin --json`）。
2. **fail-closed**：连接的 `toolAllowlist` 缺失或为空 = 拒绝一切工具调用。
   调用被拒时检查配置，不要换命令绕过策略。
3. **remote roots**：配置了 `toolRemoteRoots` 时，路径参数必须是绝对路径或
   `~/` 相对路径；裸相对路径被拒绝。
4. **超时**：默认 30 s；长任务显式加 `-t <ms>`（CLI）或 `timeout_ms`（tool 参数）。
   池化上传/下载有 24 h 上限；`--no-cache` 下载无总超时。
5. **输出截断**：默认保留 1 MiB，超出部分写入 `outputPath` 报告的溢出文件，
   需要完整输出时读取该文件。
6. **删除危险**：`sync` 的 `delete: mirror` 会删除远端多出的文件（可清 bundle
   残留），必须显式 `--allow-delete`，删除提示需 `--yes`；先 `--dry-run` 看清单。
   `dry-run` 不产生任何远端变更、不运行 hooks。
7. **全局选项位置**：`tool`/`sync`/`mcp-serve` 可放在任意位置；其余命令
   （list/exec/upload/download/shell/forward/stop-daemon）全局选项必须在
   positional 参数之前。
8. **引用语义**：远程命令拼接时 JSON 转义不是 shell 转义；构造远端 shell 命令
   时注意单引号包裹用户值，避免注入与断词。
9. **命令策略**：`commandWhitelist`（正则，须匹配）与 `commandBlacklist`
   （正则，须不匹配）作用于整条命令字符串；`exec` 与 shell 型工具
   （exec/grep/glob）都受其约束。被拒即被拒，不要试图变形绕过。
10. **首次连接**：主机密钥 trust-on-first-use 记录到
    `<config 目录>/known_hosts.json`；密钥不匹配会失败并给出处理指引。
    `--insecure-skip-host-key` 仅限调试，不要在正常流程中使用。

## Resource 导航

| 文件 | 内容 |
|---|---|
| [references/cli-commands.md](references/cli-commands.md) | 全部 CLI 命令、全局选项、配置文件、退出码、错误排查 |
| [references/tool-interface.md](references/tool-interface.md) | `tool list/run/schema`、11 个工具 schema、结果契约、策略 |
| [references/sync-deploy.md](references/sync-deploy.md) | sync 模式、profile schema、删除/验证/并发、部署故障恢复 |
| [references/mcp-integration.md](references/mcp-integration.md) | `mcp-serve` stdio/HTTP、readonly/full profile、Agent 接入配置 |
