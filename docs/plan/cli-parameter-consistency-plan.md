# CLI 参数一致性与契约修复计划

## 1. 背景

本计划基于对 `main` 分支（commit `0eac25e`）的静态审查与解析流程复刻，目标是修复
`docs/plan/cli-parameter-model-improvements-plan.md`（下称"前序计划"）T1-T11 落地后
仍然存在的参数契约缺陷。

前序计划已经解决了 `forward -L` 重复、`init-config` 帮助与模板、`--json` 伪全局、
全局能力矩阵、`tool` timeout 优先级、`download` 死参数、错误文案、`--insecure` 警告等问题，
并把统一解析层、`exec` 退出码、`list` 默认输出等列为 B1-B8 backlog。

本次审查新发现的问题集中在**解析实现**而非命令分层，因此本计划以"低风险、可回归、
不破坏现有脚本"为原则，先修复确定性的 bug 与文档漂移，把需要协议变更或破坏性兼容的
项继续留在 backlog。

## 2. 问题清单（本次审查新增）

| 编号 | 问题 | 影响 | 证据 |
|---|---|---|---|
| P0-1 | `exec --connection <name> <command>` 必然报"connectionName 同时以选项和位置提供" | 命名连接 + 位置命令不可用，顶层帮助示例 2 本身失败 | `src/args.rs:266-270`、`src/main.rs:152` |
| P0-2 | `--insecure-skip-host-key` 在 daemon 路径被硬编码忽略 | 默认（daemon）模式只打印警告却不生效 | `src/daemon.rs:681`、`src/main.rs:533-549` |
| P1-3 | `exec server --help` 报错，`--help` 只在最前生效 | 帮助不可达，命令间行为不一致 | `src/args.rs:43-47,115-127` |
| P1-4 | 未知短选项被当作位置参数（`exec -z s cmd` → connectionName=`-z`） | 误用被静默吞掉，错误信息误导 | `src/args.rs:120-125` |
| P1-5 | 不支持 `--opt=value`、`--` 终止符 | `--connection=box` 报"多余位置参数" | `src/args.rs:61-127`、`src/sync.rs:136-144` |
| P1-6 | `upload/download` 位置解析依赖字段顺序 | `upload --connection X --remote /b ./a` 报错 | `src/args.rs:350-407` |
| P1-7 | 退出码语义三分裂：`exec` 统一 1、`shell` 透传、`tool run` 恒 0 | 脚本无法统一判断远端结果 | `src/ssh.rs:468-482`、`src/daemon.rs:43-49`、`src/main.rs:655-658` |
| P2-8 | `mcp-serve` 未知 `--transport/--profile` 静默回退；stdio 忽略 `--host/--port` | 拼写错误难以发现 | `src/mcp/server.rs:32-37`、`src/mcp/profile.rs:41-47` |
| P2-9 | 重复选项处理不一致：`take_option` 报错，其余静默覆盖 | 行为不可预期 | `src/args.rs:67-72`、`src/args.rs:446-581`、`src/sync.rs:125-214` |
| P2-10 | 帮助与实现漂移：`list` 恒 JSON 与"其他命令文本输出"矛盾；`tool` 漏列 `--insecure`；`mcp-serve` 漏列 `--config` | 文档不可信 | `src/main.rs:63,120-155,302-378` |
| P2-11 | 命名冲突：`--local` 在 `forward`/传输中语义不同；`-t` 与 ssh 的 TTY 冲突；`--conn` 仅 tool | 迁移与误用成本 | `src/forward.rs:88`、`src/args.rs:484-492` |
| P2-12 | `--no-cache` 与 `--cache-ttl` 同给时后者静默失效；`sync --break-lock` 无二次确认 | 参数组合不可信 | `src/args.rs:7-59`、`src/sync.rs:65-68` |

## 3. 本次实施任务（T1-T12）

### T1 修复 `exec` 双形式错位（P0-1）

**方案**：先取完所有命名选项并收集全部位置参数，再按"未被命名选项覆盖的字段顺序"依次填充。
新增 `args::take_positionals` 统一收集位置参数，并拒绝未知选项。

```rust
let mut positionals = take_positionals(&mut args)?;
let mut pos = positionals.into_iter();
let connection_name = connection_option.or_else(|| pos.next()).ok_or_else(...)?;
let command = if command_option.is_some() || command_file.is_some() {
    String::new()
} else {
    pos.next().unwrap_or_default()
};
// 剩余位置参数报"Unexpected extra positional arguments"
```

**涉及文件**：`src/args.rs`、`src/main.rs`（帮助示例保持可用）。
**验收**：

- `exec --connection myserver uptime` 解析为 conn=`myserver`、command=`uptime`；
- `exec --connection myserver -d /var/log "tail -n 20 app.log"` 可用；
- `exec myserver uptime` 行为不变；
- `exec --command pwd server` 行为不变；
- 多余位置参数仍然报错。

### T2 修复 `upload/download` 位置解析（P1-6）

**方案**：同样先收集命名选项与位置参数，然后按 mode 的字段顺序消费位置参数：

- `upload`：`local` → `remote`；
- `download`：`remote` → `local`。

已由命名选项提供的字段不消费位置参数；剩余位置参数报错。

**涉及文件**：`src/args.rs`。
**验收**：

- `upload --connection X --remote /b ./a` 解析为 local=`./a`、remote=`/b`；
- `download --local /l /r` 解析为 remote=`/r`、local=`/l`；
- 三个纯位置参数的老写法保持不变。

### T3 支持 `--help/--version` 任意位置（P1-3）

**方案**：新增 `args::take_help_version`，在子命令解析器处理字段前，从剩余参数中提取并移除
`--help/-h/--version/-v`。`parse_global_args` 对前导标志的处理保持不变。

**涉及文件**：`src/args.rs`、`src/shell.rs`、`src/forward.rs`。
**验收**：`exec server --help`、`upload X --help`、`shell X --version` 均输出帮助/版本并退出 0，
不再报"unexpected positional"。

### T4 统一展开 `--opt=value`（P1-5 部分）

**方案**：在 `main()` 入口用 `args::expand_equals` 预处理 argv，把
`--name=value` 拆成 `--name`、`value`（仅当 `--` 前缀且 `=` 位置 > 2）。
`sync` 已有的拆分保留（拆后不再含 `=`，幂等）。

**涉及文件**：`src/main.rs`、`src/args.rs`。
**验收**：`exec --connection=box pwd`、`tool run exec --conn=box --args-stdin` 可用；
`--command="echo a=b"` 正确保留值中的 `=`。

### T5 拒绝未知短选项（P1-4）

**方案**：`take_positionals` 在收集位置参数时，遇到以 `-` 开头且长度大于 1 的 token
直接报 `Unsupported option: <token>`；单个 `-` 仍作为位置值保留。
`take_positional` 的旧行为保留给兼容调用点。

**涉及文件**：`src/args.rs`。
**验收**：`exec -z server cmd` 报 `Unsupported option: -z`，不再把 `-z` 当连接名。

### T6 `--insecure-skip-host-key` 在 daemon 路径生效（P0-2）

**方案**：

- `DaemonRequest` 增加 `insecure_skip_host_key: Option<bool>`（`serde` camelCase →
  `insecureSkipHostKey`）；
- `request_daemon_execute/transfer/tool` 传入该标志；
- daemon 处理请求时用 `request.insecure_skip_host_key.unwrap_or(false)` 构造
  `HostKeyContext`；
- `request_daemon_tool` 增加 `insecure_skip_host_key: bool` 参数，由 `tool/cli.rs` 传入。

**涉及文件**：`src/daemon.rs`、`src/tool/cli.rs`。
**验收**：`exec --insecure-skip-host-key server pwd`（默认 daemon 模式）实际跳过校验；
`--no-cache` 路径行为不变；`mcp-serve` 保持拒绝该选项。

### T7 重复选项检测（P2-9，全局与 tool）

**方案**：为 `--config`、`--cache-ttl`（`parse_global_args`）以及
`--conn/--connection/-c`、`--timeout`、`--max-output-bytes`（`parse_tool_args`）
增加"已设置则报错"的检查。`sync`/`mcp-serve` 的重复检测列入 backlog。

**涉及文件**：`src/args.rs`。
**验收**：`exec --config a --config b`、`tool run exec --conn a --conn b` 均报
"`<name>` was provided more than once"。

### T8 `--no-cache` 与 `--cache-ttl` 组合冲突（P2-12 部分）

**方案**：`parse_global_args` 结束前，若 `no_cache && cache_ttl_ms.is_some()`，报
`--cache-ttl has no effect with --no-cache; keep only one`。

**涉及文件**：`src/args.rs`。
**验收**：`exec --no-cache --cache-ttl 1000 server pwd` 明确报错；单独使用不受影响。

### T9 `mcp-serve` 枚举校验与 stdio 参数告警（P2-8）

**方案**：

- `parse_mcp_serve_args` 校验 `--transport` ∈ `stdio|http|streamable-http|streamable_http`，
  `--profile` ∈ `readonly|full`，否则报错；
- `run_mcp_serve` 在 stdio 模式检测到显式非默认 `--host/--port` 时向 stderr 打印一条警告。

**涉及文件**：`src/args.rs`、`src/main.rs`。
**验收**：`mcp-serve --transport httpx` 报错；`mcp-serve --profile bogus` 报错；
stdio 下传 `--port 9200` 有警告但不改变行为。

### T10 帮助文本与文档漂移修正（P2-10/P2-11）

**方案**：

- 顶层 Notes 改为"`list` 始终输出 JSON；`--json` 仅 `tool`/`sync` 接受"；
- `HELP_TOOL` 补齐 `--config`、`--insecure-skip-host-key`、`-h/--version`，并注明
  `--conn` 是 `--connection` 的别名；
- `HELP_MCP_SERVE` 补齐 `--config`、`-h/--version`；
- `HELP_FORWARD` 注明 `--local` 是 `-L` 的兼容别名、语义为转发规格；
- `HELP_EXEC` 注明位置参数与命名参数不可混用同一字段。

**涉及文件**：`src/main.rs`。
**验收**：帮助文本与代码能力矩阵一致；`every_public_command_has_help_text` 通过。

### T11 更新 `AGENTS.md`

**方案**：在 "Key Gotchas" 增加本次变更的 4 条：

- 位置参数先收集、命名选项优先，禁止同一字段双来源；
- `--opt=value` 在入口统一展开；
- `--insecure-skip-host-key` 通过 daemon 请求传递；
- `mcp-serve` 枚举值严格校验。

### T12 新增/更新单测

**方案**：在 `src/args.rs` 的 `tests` 中新增：

- `parse_exec_allows_named_connection_with_positional_command`；
- `parse_exec_rejects_extra_positional`（保留/补充）；
- `parse_upload_fills_positional_after_named_remote`；
- `parse_download_fills_positional_after_named_local`；
- `parse_exec_help_anywhere`、`parse_exec_rejects_unknown_short_option`；
- `expand_equals_splits_option_value`；
- `parse_global_rejects_duplicate_config`、`parse_global_rejects_no_cache_with_cache_ttl`；
- `parse_tool_rejects_duplicate_connection`；
- `parse_mcp_serve_rejects_unknown_transport`、`parse_mcp_serve_rejects_unknown_profile`。

在 `src/tool/cli.rs` 补 `request_daemon_tool` 调用签名变更后的编译期检查（无独立单测）。

## 4. Backlog（B1-B6，本次不实施）

| 编号 | 任务 | 暂缓原因 | 建议方案 |
|---|---|---|---|
| B1 | 表驱动统一解析层 | 改动覆盖全部命令，需独立评审 | `ArgSpec` 描述名称、短名、类型、可重复、所属命令；统一 `--` 终止符、帮助可达性与重复检测 |
| B2 | `exec` 透传远端退出码 | 需要 daemon 协议与 `ssh` 执行层返回 `ExecOutcome`，改动链较长 | `DaemonResponse` 增加 `exitCode/stderr`；`exec` 增加 `--exit-code` 开关过渡 |
| B3 | `list` 默认输出统一 | 改变脚本依赖 | 大版本改为表格 + `--json`，写迁移说明 |
| B4 | 命名清理 | 破坏现有脚本 | `forward` 只保留 `-L`；超时只用 `--timeout`；`--conn` 统一 |
| B5 | `forward` IPv6 | 需要重新设计 spec 语法 | 支持 `[::1]:port` 或 `--target host:port --listen port` |
| B6 | `sync --break-lock` 二次确认 | 需要交互/`--yes` 语义设计 | 要求 `--break-lock` 与 `--yes` 同用，或输出确认提示 |

## 5. 兼容性说明

- 修复 P0-1/P1-6 属于**放宽**：原先失败的合法组合现在可用，不会破坏已有成功用法。
- T4 `--opt=value` 属于放宽；T5 未知短选项属于收紧（原先被误当位置值）。
- T7/T8 属于收紧：重复参数和冲突组合从"静默覆盖"变为明确报错。
- T9 属于收紧：未知枚举值从静默回退变为报错。
- 默认退出码、输出格式、`--json` 适用范围均不变。

## 6. 验证与交付

1. `cargo fmt --check`
2. `cargo check --all-targets`
3. `cargo test`
4. 手工验证：
   - `exec --connection myserver uptime`；
   - `exec --connection=myserver uptime`；
   - `exec server --help`；
   - `exec -z server cmd`；
   - `upload --connection X --remote /b ./a`（dry 解析不可直接观察，通过单测覆盖）；
   - `mcp-serve --transport httpx`；
   - `exec --no-cache --cache-ttl 1000 server pwd`。
5. 基于 `git diff` 生成 `cli-parameter-consistency.patch`。

## 7. 回滚

所有改动以工作区 diff 形式交付，未提交远端。可用 `git apply -R` 回滚。

## 8. 实施结果

实施日期：2026-12-11。工具链：rustc 1.100.1 / cargo 1.100.1（aarch64-unknown-linux-gnu）。

| 编号 | 结果 | 验证 |
|---|---|---|
| T1 | `exec --connection <name> <command>` 可用，位置参数按未命名字段依次填充 | `parse_exec_allows_named_connection_with_positional_command` |
| T2 | `upload --connection X --remote /b ./a`、`download --local /l /r` 可用 | `parse_upload_fills_positional_after_named_remote`、`parse_download_fills_positional_after_named_local` |
| T3 | `exec server --help` 输出帮助 | `parse_exec_accepts_help_after_positionals`；手工验证 |
| T4 | 入口统一展开 `--opt=value` | `expand_equals_splits_long_option_values`；手工 `exec --connection=box uptime` |
| T5 | 未知短选项报错 | `parse_exec_rejects_unknown_short_option`；手工 `exec -z ...` 输出 `Unsupported option: -z` |
| T6 | daemon 请求携带 `insecureSkipHostKey` | `cargo check/test`；`daemon.rs:31-47,686` |
| T7 | `--config`/`--conn` 等重复报错 | `parse_global_rejects_duplicate_config`、`parse_tool_rejects_duplicate_connection` |
| T8 | `--no-cache`+`--cache-ttl` 冲突报错 | `parse_global_rejects_no_cache_with_cache_ttl`；手工验证 |
| T9 | mcp 未知枚举报错；stdio 忽略 host/port 打印警告 | `parse_mcp_serve_rejects_unknown_transport`、`parse_mcp_serve_rejects_unknown_profile`；手工验证 |
| T10 | 帮助文本与实现一致 | `every_public_command_has_help_text`；人工核对 |
| T11 | `AGENTS.md` 补充 5 条 gotcha | 文档 |
| T12 | 新增 12 个单测 | 见上 |

验证命令与结果：

- `cargo check --all-targets`：通过，无警告。
- `cargo test`：**118 passed, 0 failed**。
- `cargo build`：通过。
- 手工验证：
  - `exec server --help` → 帮助，exit 0；
  - `exec -z server cmd` → `Unsupported option: -z`；
  - `exec --connection=box uptime` → 参数解析通过（随后因缺少配置文件报 `No such file or directory`）；
  - `exec --no-cache --cache-ttl 1000 box pwd` → `--cache-ttl has no effect with --no-cache; keep only one`；
  - `mcp-serve --transport httpx` → `Invalid --transport: httpx; expected stdio, http, streamable-http or streamable_http`；
  - `upload --connection box --remote /b ./a` → 参数解析通过（随后因缺少配置文件报 `No such file or directory`）。

未实施项：B1-B6（统一表驱动解析层、`exec` 退出码透传、`list` 默认输出、命名清理、IPv6、`break-lock` 二次确认），原因见第 4 节。

兼容性复核：默认退出码、输出格式、`--json` 适用范围均不变；只有原先失败或被静默覆盖的输入变为可用或明确报错。

未将 `Cargo.lock` 纳入 patch：它是本地构建产物，远程仓库尚未跟踪。

patch 文件：`cli-parameter-consistency.patch`，基线为 `main` @ `0eac25e`。