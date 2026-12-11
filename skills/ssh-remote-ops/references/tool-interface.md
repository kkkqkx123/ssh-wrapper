# Tool JSON 接口

`ssh-wrapper tool` 把远程操作暴露为结构化 JSON 调用，Agent 无需手工拼 SSH 命令。
`mcp-serve` 发布同一套工具（见 [mcp-integration.md](mcp-integration.md)）。

## 动作

| 动作 | 说明 |
|---|---|
| `ssh-wrapper tool list [--json]` | 列出工具表与输入 schema（权威来源） |
| `ssh-wrapper tool run <tool> -c <连接> [选项]` | 执行一个工具 |
| `ssh-wrapper tool schema <tool>` | 打印单个工具的 schema |

`run` 选项：`--conn/--connection/-c <name>`（必填）、`--args-stdin`、`--json`、
`--dry-run`、`-t/--timeout <ms>`、`--max-output-bytes <n>`、`--config <path>`、
`--insecure-skip-host-key`。

## 调用方式

工具参数**只能**通过 `--args-stdin` 以 JSON 对象从 stdin 传入（参数不进进程表）；
空输入 = 空对象。始终加 `--json` 以便程序化判读：

```bash
echo '{"command":"uptime"}' | ssh-wrapper tool run exec -c myserver --args-stdin --json
echo '{"path":"/var/log/app.log"}' | ssh-wrapper tool run read_file -c myserver --args-stdin --json
```

超时优先级：`--timeout` > 参数对象内 `timeout_ms` > 默认 30000 ms。
超时的池化调用会丢弃会话而不是归还连接池。

`--dry-run` 校验工具名、参数与策略但不执行；对 `apply_patch` 还会检查补丁能否应用。

## 工具表（11 个）

| 工具 | 风险 | 必填参数 | 可选参数 |
|---|---|---|---|
| `exec` | execute | `command` | `directory`、`pty`（默认 false）、`timeout_ms` |
| `read_file` | read_only | `path` | `max_bytes` |
| `write_file` | write | `path`、`content` | `create_dirs` |
| `list_dir` | read_only | `path` | `recursive`（默认 false） |
| `stat` | read_only | `path` | — |
| `remove` | write | `path` | `recursive` |
| `grep` | read_only | `pattern` | `path`（默认 `.`）、`glob`（如 `*.rs`，--include） |
| `glob` | read_only | `pattern` | `path`（默认 `.`） |
| `upload` | write | `local_path`、`remote_path` | — |
| `download` | write | `remote_path`、`local_path` | — |
| `apply_patch` | write | `path`、`patch` | `strip`（`patch -p<n>`，默认 1） |

- `grep` = 远程 `grep -rn`；`glob` = 远程 `find -name`。两者都是 shell 型工具，
  与 `exec` 一样受连接命令策略约束。
- `write_file` 创建或截断文件；`apply_patch` 应用 unified diff（git diff 格式），
  `path` 是补丁应用的目录。
- 准确 schema 以 `ssh-wrapper tool schema <tool>` 实时输出为准。

## 结果契约

`tool run` 的退出码只表示**调用本身**是否成功（成功时恒为 0，即使工具内部失败）；
工具成败必须读 JSON 的 `success` 字段：

```json
{ "success": true, "tool": "exec", "exitCode": 0, "stdout": "...", "stderr": "",
  "data": null, "error": null, "durationMs": 123, "truncated": false,
  "retryCount": 0, "outputPath": null }
```

- `stdout`/`stderr` 恒存在。
- 输出超过 `--max-output-bytes`（默认 1 MiB）时 `truncated=true`，完整内容写入
  `outputPath` 指向的溢出文件（工具读取溢出为 `ssh-wrapper-tool-*.log`，命令输出
  溢出为 `ssh-wrapper-exec-*.log`；Unix 上文件 owner-only）。需要完整输出时读该文件。
- 不加 `--json` 时 CLI 打印人类可读渲染，适合人工查看，不适合程序判读。

## 策略（fail-closed）

| 配置 | 行为 |
|---|---|
| `toolAllowlist` | **缺失或空 = 拒绝一切工具调用**；工具必须在名单内 |
| `toolDenylist` | 从 allowlist 中再剔除 |
| `toolRemoteRoots` | 限制路径参数：必须绝对或 `~/` 相对，且归一化后落在某个根内；裸相对路径被拒 |
| 命令策略 | shell 型工具（`exec`、`grep`、`glob`）额外通过 `commandWhitelist`/`commandBlacklist` 检查 |

调用被策略拒绝时：检查连接配置并按需调整 allowlist（这是用户决策），不要换命令
变形绕过。

## 典型用法

- 探查远程结构：`list_dir` → `stat` → `read_file`；大文件先 `stat` 再定 `max_bytes`。
- 搜代码/日志：`grep`（内容）或 `glob`（文件名），配合 `glob` 限定目录缩小范围。
- 改远端文件：小改动用 `write_file`（整体覆写）；结构化修改用 `apply_patch`
  （先 `--dry-run` 验证补丁可应用）；二进制或大文件用 `upload`。
- 删除：`remove` 谨慎使用；目录删除需 `recursive: true`。
- 传文件：单文件/小目录 `upload`/`download`；整棵项目树用 `sync`
  （见 [sync-deploy.md](sync-deploy.md)）。
