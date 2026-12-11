# MCP 服务接入

`ssh-wrapper mcp-serve` 通过 Model Context Protocol 发布远程工具，让支持 MCP 的
Agent/客户端直接驱动远程主机。MCP 工具面由与 `tool run` 相同的工具表生成：
每个工具的输入 schema 运行时注入 `connection` 参数；能力等级跟随工具风险
（read_only → read；write/execute → write）。没有手写的 MCP 参数类型。

## 选项

| 选项 | 含义 |
|---|---|
| `--transport stdio\|http` | `stdio`（默认）或 streamable HTTP（`/mcp` 端点）；`streamable-http`/`streamable_http` 也可接受 |
| `--host <host>` | HTTP 绑定地址，默认 `127.0.0.1`；仅 loopback |
| `--port <port>` | HTTP 绑定端口，默认 `9100` |
| `--profile readonly\|full` | `readonly`（默认）只暴露只读工具；`full` 暴露全部（受 `--allow-tools` 约束） |
| `--allow-tools <a,b,c>` | 与 profile 工具集求交集 |
| `--config <path>` | 配置文件路径 |

未知 `--transport`/`--profile` 值直接报错，不会静默回退。

## 传输模式

### stdio（推荐，本地 Agent）

```bash
ssh-wrapper mcp-serve --transport stdio --config /path/to/config.json
```

- 协议帧占用 stdout，日志走 stderr；`--host`/`--port` 被忽略并告警。
- 适合把命令直接配置为客户端的 MCP server command。

### streamable HTTP

```bash
ssh-wrapper mcp-serve --transport http --host 127.0.0.1 --port 9100
```

- 仅绑定 loopback，且每个请求必须携带 loopback `Host` 头；非 loopback 绑定直接拒绝。
- 适合本地端口转发给 GUI 客户端或多客户端复用。

## Agent 接入配置示例

Claude 系客户端（stdio）：

```json
{
  "mcpServers": {
    "ssh-wrapper": {
      "command": "ssh-wrapper",
      "args": ["mcp-serve", "--transport", "stdio",
               "--profile", "full", "--allow-tools", "exec,read_file,write_file,list_dir,grep,glob,upload,download,apply_patch,stat,remove"]
    }
  }
}
```

- 保守起步：默认 `readonly` profile 只含 read_only 工具（`read_file`、`list_dir`、
  `stat`、`grep`、`glob`），需要写操作再切 `full` 并用 `--allow-tools` 收窄。
- 每次 MCP 调用最终仍受连接的 `toolAllowlist`/`toolDenylist`/`toolRemoteRoots`
  与命令策略约束（fail-closed）；MCP 层放行 ≠ 连接层放行。

## 连接池

MCP 工具调用优先走与 CLI 相同的后台 daemon 连接池，重复调用复用已池化的 SSH
连接而非每次重新握手；daemon 不可用时该调用回退到独立连接并在 stderr 记警告。
两条路径下工具语义、结果形状与超时完全一致。

## 排障

- stdio 模式下客户端看不到输出 → 确认没有把 stderr 混入协议流；日志在 stderr。
- 工具列表比预期少 → 检查 `--profile` 与 `--allow-tools` 交集，以及连接的
  `toolAllowlist`。
- 调用失败先看 stderr 警告；策略拒绝时按连接配置调整，不要绕过。
