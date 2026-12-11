# CLI 命令参考

运行 `ssh-wrapper help <command>` 获取二进制内置参考（与二进制不一致时以二进制为准）。

## 全局选项

| 选项 | 含义 |
|---|---|
| `--config <path>` | 配置文件路径（默认 `~/.agent-ssh-cli/config.json`，或 `$AGENT_SSH_CONFIG`） |
| `--no-cache` | 绕过 daemon，每次新建 SSH 连接 |
| `--cache-ttl <ms>` | daemon 连接池 TTL（默认 180000） |
| `--insecure-skip-host-key` | 跳过主机密钥校验（不安全，仅调试） |
| `-h` / `--help`、`-v` / `--version` | 帮助 / 版本 |

- `--name=value` 形式到处可用；值可再含 `=`。
- 一个字段要么 positional 要么具名，不能两者同时、不能重复。
- 各命令拒绝不认识的全局开关而不是忽略：`list`/`stop-daemon` 拒绝
  `--no-cache`/`--cache-ttl`/`--insecure-skip-host-key`；`shell`/`forward` 拒绝前两个；
  `sync` 拒绝 `--no-cache`/`--cache-ttl`（sync 永远走独立连接）。
- 旧别名：`sshls`/`sshx`/`sshupload`/`sshdownload` 分别对应 `list`/`exec`/`upload`/`download`。

## init-config

`ssh-wrapper init-config [--config <path>] [--force]`

从内嵌示例生成配置文件（无需源码 checkout）。已存在时保留，除非 `--force`。

## list

`ssh-wrapper list` — 恒输出 JSON 数组（name/host/port/username），不接受 `--json`。

## exec

```bash
ssh-wrapper exec [全局选项] -c <连接> [--command <cmd> | --command-file <path>]
                 [-d <远程目录>] [-t <ms>] [--pty|--no-pty] [命令]
```

- 命令可 positional 或 `--command`；多行脚本用 `--command-file <本地文件>`。
- `-d` 先 cd 再执行；默认超时 30000 ms。
- 非零远程退出码 → 本地报错，消息包含 stdout、stderr、退出码。
- 受连接的 `commandWhitelist`/`commandBlacklist` 正则策略约束。
- 示例：
  ```bash
  ssh-wrapper exec myserver "uptime"
  ssh-wrapper exec -c myserver -d /var/log "tail -n 20 app.log"
  ssh-wrapper exec --command-file ./deploy.sh myserver
  ```

## upload / download

```bash
ssh-wrapper upload   [全局选项] -c <连接> -l <本地路径> -r <远程路径>
ssh-wrapper download [全局选项] -c <连接> -r <远程路径> -l <本地路径>
```

- 目录递归传输，自动创建缺失父目录。
- 上传 1 MiB 分块，先写 `<remotePath>.part` 校验大小后原子改名；中断后重试
  从已传偏移续传；上传跳过 `*.part`、`*.part.meta`。
- daemon 路径下传输总上限 24 h（不受 exec 的 30 s 默认超时影响）；池化下载在
  stderr 报进度；`--no-cache` 下载无总超时。
- 本地路径必须满足连接的 `allowedLocalPaths`（空数组 = 不限制）。

## shell

`ssh-wrapper shell -c <连接> [-d <目录>]` — 独立连接的交互式会话，需要本地 TTY，
仅 Unix（Windows 明确报错）；命令策略不适用；透传远程退出码。Agent 不要调用。

## forward

`ssh-wrapper forward -c <连接> -L <本地端口>:<目标端口>`（三段式
`-L <本地端口>:[<目标主机>:]<目标端口>` 可达远程侧任意主机）。`-L` 可重复；
别名 `--local`；监听 127.0.0.1，Ctrl-C 停止。不支持 `-R`/`-D`。

## tool / mcp-serve

`ssh-wrapper tool`（`list` / `run` / `schema`）与 `ssh-wrapper mcp-serve` 是面向
Agent 的结构化接口，详见
[tool-interface.md](tool-interface.md) 与
[mcp-integration.md](mcp-integration.md)。

## stop-daemon

`ssh-wrapper stop-daemon` — 停止绑定到解析出的配置路径的后台 daemon。

## 退出码

| 码 | 含义 |
|---|---|
| 0 | 成功（`tool run` 调用本身成功也算，工具成败看 JSON `success` 字段） |
| 1 | 一般错误 |
| 4 | sync 并发冲突（本地锁、远程 lease 或基线变更） |

## 配置文件

路径：`~/.agent-ssh-cli/config.json`（可用 `--config` 或 `AGENT_SSH_CONFIG` 覆盖）。
每条连接一个对象，常用字段：

| 字段 | 说明 |
|---|---|
| `name` / `host` / `port` / `username` | 连接标识（name 即 `-c` 的值） |
| `privateKey` / `passphrase` | 密钥认证 |
| `password` / `passwordRef` | 密码认证；`passwordRef: "ssh-wrapper:<连接名>"` 引用 `<config 目录>/secrets.json` 中的加密密码（密钥存同目录 `secret.key`）。加密仅防随手明文窥视，不是强静态加密 |
| `jumpHost` | 跳板连接名（可链式） |
| `socksProxy` | 如 `socks5://127.0.0.1:1080` |
| `pty` | 布尔，每次 exec 是否请求 PTY |
| `keepaliveIntervalSecs` | 保活间隔 |
| `allowedLocalPaths` | 传输/同步允许触碰的本地路径白名单；空 = 不限制 |
| `commandWhitelist` / `commandBlacklist` | 远程命令正则白/黑名单，作用于整条命令字符串；白名单必须匹配且黑名单必须不匹配；不适用于交互 shell |
| `toolAllowlist` / `toolDenylist` | 工具准入；**缺失或空 allowlist = 拒绝一切工具** |
| `toolRemoteRoots` | 限制工具路径参数到列出的根内；路径须绝对或 `~/` 相对 |

其他文件：`<config 目录>/known_hosts.json`（TOFU 主机密钥指纹，SHA-256）、
`secrets.json` + `secret.key`、`sync.json`（sync profile）、`locks/`（本地同步锁）。

主机密钥首次连接自动记录；不匹配则失败并附缓解指引。daemon 会在配置文件变更时
自动重载；改完配置无需重启。

## 常见错误排查

- `exec` 报错含 stderr/退出码 → 按消息内容修命令；命令被策略拒时会明确提示。
- 传输失败中断 → 直接重试同一命令即可续传（上传）。
- 连接超时/挂起 → 先 `ssh-wrapper stop-daemon` 再重试；怀疑主机密钥变更时看
  `known_hosts.json` 的报错指引，不要随手加 `--insecure-skip-host-key`。
