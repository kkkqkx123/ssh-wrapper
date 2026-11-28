# ssh-wrapper 增强功能设计方案

> 版本：v0.4.0 计划
> 日期：2026-11-28
> 基线：main 分支 70bd01d（污染清除 + 功能恢复后的干净版本）

## 1. 背景与目标

ssh-wrapper 面向 AI Agent 与自动化场景封装 SSH 命令执行与文件传输。经痛点分析，当前版本已覆盖连接管理、连接池、加密认证、断点续传、命令白黑名单、SOCKS5、跳板机等能力，但存在以下缺口（原生 ssh 可做、wrapper 未覆盖）：

| 编号 | 缺口 | 优先级 |
|---|---|---|
| G1 | 主机密钥不校验（MITM 风险） | P0（安全） |
| G2 | 交互式 Shell 会话 | P1 |
| G3 | 端口转发（远程开发刚需） | P1 |
| G4 | keepalive 固定、长任务中断（inactivity_timeout 固定 30s） | P2 |
| G5 | 仅支持单文件传输，无目录递归 | P2 |
| G6 | SSH Agent 认证 / 批量并发执行 / 远程与动态转发 | 后续阶段（本方案只做设计预留） |

本方案依次实现 G1–G5，交付版本号提升至 0.4.0。

## 2. 任务一（G1）：known_hosts 严格校验（TOFU）

### 现状
`ssh.rs` 中 `RusshClient::check_server_key` 恒返回 `Ok(true)`，任意服务器密钥均被信任，存在中间人攻击风险。

### 设计
- 新增模块 `src/known_hosts.rs`。
- 存储文件：与配置文件同目录的 `known_hosts.json`（`--config` 切换时各自独立）：

```json
{
  "version": 1,
  "entries": {
    "host:port": { "fingerprint": "SHA256:base64", "addedAtMs": 1764300000000 }
  }
}
```

- 指纹算法：SHA-256 over 公钥标准编码，输出 `SHA256:<base64>`（与 OpenSSH 格式一致）。
- `RusshClient` 从单元结构改为携带上下文：

```rust
pub struct RusshClient { pub host_key: HostKeyContext }

pub struct HostKeyContext {
    pub label: String,        // 连接名，用于错误消息
    pub address: String,      // "host:port"
    pub store_path: PathBuf,  // known_hosts.json
    pub skip: bool,           // 全局旗标绕过
}
```

- 校验行为（TOFU）：
  - 无记录 → 写入记录并信任，stderr 提示 `Trusting new host key for <addr>: <fp>`
  - 有记录且匹配 → 信任
  - 有记录不匹配 → **拒绝连接**，错误消息说明可能是 MITM 或服务器重装，指引从 known_hosts.json 删除条目后重连
- 全局旗标 `--insecure-skip-host-key`：显式跳过校验（仅调试用，帮助文本标注风险）。
- 跳板机连接同样适用（jump 会话用其自身 host:port 的记录）。

### 验收
- 单元测试覆盖：store 读写往返、首次写入（TOFU）、匹配通过、不匹配拒绝。
- 冒烟：连接新主机提示信任；已知主机正常；伪造密钥（手工改 fingerprint）拒连。

## 3. 任务二（G4）：keepalive 可配置

### 现状
`connect_russh_over_stream` 固定 `inactivity_timeout: Some(30s)`，超过 30 秒无流量的长任务/空闲交互会被断开。

### 设计
- `Connection` 新增可选字段 `keepaliveIntervalSecs`（serde camelCase，默认 15）。
- `client::Config` 调整：
  - `inactivity_timeout: None`（移除固定 30s）
  - `keepalive_interval: Some(Duration::from_secs(n))`（n 来自配置）
- 兼容性：不配置时默认 15s keepalive，行为优于现状且对老配置无破坏。

### 验收
- 编译通过 + 配置解析测试；长时间无输出命令（如 `sleep 60`）不被断开。

## 4. 任务三（G2）：交互式 Shell 会话（`shell` 子命令）

### CLI
```
ssh-wrapper shell [global options] [options] [connectionName]
  -c, --connection <name>
  -d, --directory <dir>      登录后先 cd
```

### 设计
- 新增模块 `src/shell.rs`。交互会话永远直连（不经 daemon 连接池，避免长会话占用池化连接）。
- 流程：
  1. 加载配置、解析连接（复用 `load_config_for_connection`/`find_connection`）。
  2. `connect_russh` 直连。
  3. `channel_open_session` → `request_pty(xterm, 本地终端尺寸)` → `request_shell(true)`。
  4. 本地终端进入 raw mode（termios，仅 unix；Windows 返回明确错误 `Interactive shell is not supported on this platform yet`）。
  5. 三路并发：
     - stdin → `channel.data()`
     - `channel.wait()`：`Data`/`ExtendedData` → stdout/stderr；`ExitStatus` → 收尾
     - SIGWINCH → 读取新终端尺寸 → `channel.window_change(...)`
  6. 退出前恢复终端模式，按远程 exit code 作为进程退出码。
- 远程命令白黑名单不适用于 shell（交互不可枚举），文档中明确说明。

### 验收
- `shell` 命令可进入远程交互终端，Tab 补全/颜色/Ctrl-C 均由远程处理；终端尺寸变化生效；退出码正确传递。

## 5. 任务四（G3）：端口转发（`forward` 子命令，本地转发 -L）

### CLI
```
ssh-wrapper forward [global options] [options] -L <localPort>:<targetHost>:<targetPort> [connectionName]
  -c, --connection <name>
  -L/--local <spec>          可重复；targetHost 省略时为 localhost
```

### 设计
- 新增模块 `src/forward.rs`。转发会话永远直连（独占会话，不经 daemon）。
- 每个 `-L` 规格：
  1. `TcpListener::bind(("127.0.0.1", local_port))`
  2. accept 循环：对每个入站连接 `channel_open_direct_tcpip(target_host, target_port, "127.0.0.1", 0)`，取 `channel.into_stream()`，双向 `tokio::io::copy`。
- 多规格并行监听；`ctrl_c()` 触发优雅退出并断开 SSH 会话。
- 监听失败/会话断开：打印错误并退出（退出码 1）。
- 远程转发（-R）与动态转发（-D）依赖 russh 服务端回连/SOCKS 服务端实现，复杂度高，列入后续阶段，本版接口预留 `-R/-D` 解析报"未实现"错误。

### 验收
- `forward mydb -L 15432:localhost:5432` 后本地 `psql -h 127.0.0.1 -p 15432` 可达远程数据库；Ctrl-C 退出干净、端口释放。

## 6. 任务五（G5）：递归目录传输

### 设计
- `transfer.rs` 扩展（不改变单文件路径行为）：
  - upload：本地路径为目录时进入 `upload_directory`——递归收集文件、SFTP `create_dir` 逐级建目录（忽略已存在）、逐文件走现有续传逻辑（目录模式复用单个 SFTP 会话）、stderr 打印每文件进度。
  - download：SFTP stat 远端为目录时进入 `download_directory`——`read_dir` 递归枚举、本地 `create_dir_all`、逐文件下载。
- 排除项：`.part`/`.part.meta` 临时文件在目录上传时跳过（避免把中断残留当内容上传）。

### 验收
- 上传/下载含嵌套子目录的目录树，两端内容一致；单文件行为不变。

## 7. 实施顺序与交付

| 阶段 | 内容 | 涉及文件 |
|---|---|---|
| T1 | known_hosts（G1） | 新增 known_hosts.rs；改 ssh.rs、args.rs（全局旗标）、config.rs（GlobalArgs）、main.rs |
| T2 | keepalive（G4） | config.rs（Connection 字段）、ssh.rs |
| T3 | shell（G2） | 新增 shell.rs；改 args.rs、main.rs（新子命令 + 帮助文本） |
| T4 | forward（G3） | 新增 forward.rs；改 args.rs、main.rs |
| T5 | 目录传输（G5） | transfer.rs、main.rs 帮助文本 |
| T6 | 全量验证、AGENTS.md 更新 | 全部 |

每个阶段完成后 `cargo check` + `cargo test`；最终全量回归 + 冒烟。

## 8. 兼容性与风险

- known_hosts 为新增行为：首次连接会写 `known_hosts.json`；服务器重装/密钥轮换后需手工删除对应条目（错误消息中给出指引）。
- `inactivity_timeout` 移除后，死连接由 keepalive + 请求级 timeout 兜底；daemon 复用池化会话仍受 TTL 与执行超时约束。
- shell/forward 均为直连模式，不与 daemon 冲突；Windows 上 shell 返回明确错误（后续可用 ConPTY 补齐）。
