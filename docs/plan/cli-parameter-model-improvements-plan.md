# CLI 命令划分与参数模型改进计划

## 1. 背景

`ssh-wrapper` v0.5.0 的命令按能力层划分（管理、执行、传输、项目同步、Agent 工具、MCP），整体结构清晰；但参数层由 5 套手写解析器分别实现，导致同一选项在不同命令下的能力、位置、转义方式和优先级不一致，并出现了帮助文本与实现直接矛盾的问题。

本计划基于对 `main` 分支（commit `e2694a5`）的静态审查，给出完整任务清单、修改方案、验收标准，以及本次落地的范围。

## 2. 问题摘要

| 编号 | 问题 | 影响 | 证据 |
|---|---|---|---|
| P0-1 | `forward -L` 声称可重复，实际第二次出现即报 `Parameter duplicate declaration` | 多端口转发功能不可用 | `src/forward.rs:87`、`src/args.rs:62` |
| P0-2 | `init-config` 没有帮助页，`init-config --help` 会直接创建配置 | 副作用 + 帮助缺失 | `src/main.rs:353`、`src/main.rs:377` |
| P0-3 | `init-config` 依赖 `project_root()` 查找示例配置，而该函数只认 `package.json` | 从任意 cwd 运行可能找不到模板 | `src/config.rs:161`、`src/utils.rs:62` |
| P0-4 | 全局 `--json` 在多数命令中被接受后丢弃 | 用户以为得到结构化输出 | `src/args.rs:19`、`src/config.rs:72` |
| P0-5 | `--no-cache`/`--cache-ttl`/`--insecure-skip-host-key` 在无意义的命令上被静默接受 | 参数能力矩阵不可信 | `src/args.rs:20-37` |
| P0-6 | 顶层帮助对全局选项位置、退出码、别名的描述不完整 | 文档与实现漂移 | `src/main.rs:50-62` |
| P1-1 | `tool` 的 stdin `timeout_ms` 覆盖显式 `--timeout` | 显式参数优先级反直觉 | `src/tool/cli.rs:82-87` |
| P1-2 | `download_file` 的 `timeout_ms` 是死参数，且 CLI 仍传 `30000` | 误导维护者 | `src/transfer.rs:561-578`、`src/main.rs:649` |
| P1-3 | 错误文案缺空格、中英混杂 | 可读性差 | `src/args.rs:162,168,173,222` |
| P1-4 | `--insecure-skip-host-key` 运行时无警告 | 安全降级不可见 | `src/main.rs:55` |
| P2-1 | 5 套解析器并存，`--opt=value` 仅 `sync` 支持，未知短选项被当位置参数 | 一致性差 | `src/args.rs`、`src/sync.rs:142` |
| P2-2 | `exec` 不透传远端退出码，`shell` 却透传 | 脚本化能力不一致 | `src/ssh.rs:468`、`src/main.rs:597` |
| P2-3 | `exec` 成功时丢弃远端 stderr | 诊断信息缺失 | `src/ssh.rs:468-480` |
| P2-4 | `list` 始终 JSON，`tool list` 默认表格 | 同类命令输出不一致 | `src/main.rs:416`、`src/tool/cli.rs:23` |
| P2-5 | `-t` 在 ssh 中表示 TTY，这里是 timeout；`--local` 在 upload/forward 中语义不同 | 迁移成本与误用 | `src/main.rs:97,241` |
| P2-6 | `forward` 的 `-L` 解析不支持 IPv6 | 目标主机受限 | `src/forward.rs:20-73` |

## 3. 完整任务清单

优先级说明：P0 为正确性/契约问题；P1 为一致性与可用性；P2 为需要破坏性变更或较大重构的改进。

### 3.1 本次实施（P0 + 低风险 P1）

| 编号 | 任务 | 方案 | 涉及文件 | 验收 |
|---|---|---|---|---|
| T1 | 支持重复 `-L` | 新增 `args::take_all_options`，`parse_forward_args` 改为取出全部转发规格并逐一解析 | `src/args.rs`、`src/forward.rs` | `forward -L 1:2 -L 3:4 server` 解析出 2 个 `ForwardSpec`；补单测 |
| T2 | 修复 `init-config` 帮助与参数 | 新增 `HELP_INIT_CONFIG`；新增 `parse_init_config_args` 支持 `--help/-h`、`--version/-v`、`--config <path>`、`--force`；`main` 改为解析后再执行 | `src/main.rs`、`src/args.rs` | `init-config --help` 只打印帮助；`--config` 生效；已存在时无 `--force` 报错 |
| T3 | 修复 `init-config` 模板来源 | 用 `include_str!("../example.config.json")` 内嵌模板，去掉对 `project_root()` 的运行时依赖 | `src/config.rs` | 任意 cwd 下可初始化；补临时目录测试 |
| T4 | 补齐 `help` 覆盖 | `print_help` 支持 `init-config`、`version`；帮助查询不产生副作用 | `src/main.rs` | `help init-config`、`help version` 正常输出 |
| T5 | 清理伪全局 `--json` | 从共享 `parse_global_args` 中移除对 `--json` 的静默接受，返回明确错误；顶层与各命令帮助只把 `--json` 列为 `tool`/`sync` 的选项 | `src/args.rs`、`src/main.rs` | `exec --json` 报明确错误；`tool`/`sync` 行为不变 |
| T6 | 落地全局选项能力矩阵 | 新增 `args::reject_unsupported_global`；`list`/`stop-daemon` 拒绝 `--no-cache`/`--cache-ttl`/`--insecure-skip-host-key`，`shell`/`forward` 拒绝前两者，`sync` 解析器拒绝 `--no-cache`/`--cache-ttl` | `src/args.rs`、`src/main.rs`、`src/sync.rs` | 无效组合报错；有效组合保持可用；补单测 |
| T7 | 修正顶层与命令帮助 | 修正全局选项位置规则；增加 Exit codes 总览；别名标注 legacy；`tool` 的 `--args-stdin` 改为可选写法；各命令 Global options 仅列实际支持的项 | `src/main.rs` | 帮助文本与代码一致 |
| T8 | 修正 `tool` timeout 优先级 | 抽出 `resolve_timeout`：显式 `--timeout` 优先，其次 stdin `timeout_ms`，最后默认值 | `src/tool/cli.rs` | 补单测覆盖三种来源 |
| T9 | 移除 `download` 死参数 | 删除 `download_file` 的 `_timeout_ms` 参数及调用点 `30000`；更新 `AGENTS.md` | `src/transfer.rs`、`src/main.rs`、`AGENTS.md` | 编译通过，下载行为不变 |
| T10 | 修正错误文案 | 统一缺值、未知选项、重复参数、互斥参数的英文文案，补空格，去掉中英混杂 | `src/args.rs`、`src/forward.rs` | 现有测试断言同步更新 |
| T11 | `--insecure` 运行时警告 | 新增 `args::warn_if_insecure`，在各实际执行命令的入口打印一次 stderr 警告 | `src/args.rs`、`src/main.rs`、`src/tool/cli.rs`、`src/sync.rs` | 使用该标志时 stderr 有警告；帮助模式不打印 |

### 3.2 后续 Backlog（需破坏性变更或较大重构）

| 编号 | 任务 | 暂缓原因 | 建议方案 |
|---|---|---|---|
| B1 | 统一参数解析层 | 改动面覆盖全部命令，需单独评审 | 用 `ArgSpec` 表驱动统一 `--opt=value`、`--` 终止符、未知短选项、帮助可达性；或评估 clap 的自定义错误输出 |
| B2 | `exec` 透传远端退出码 | 需要同时修改 daemon 响应协议（当前 `DaemonResponse` 无 `exitCode`） | 在 `DaemonResponse` 增加 `exitCode`/`stderr`，`exec` 统一返回远端码；可先加 `--exit-code` 开关过渡 |
| B3 | `exec` 成功时转发远端 stderr | 同上，daemon 协议需要新增字段 | 与 B2 合并实施 |
| B4 | `list` 默认表格 | 改变脚本依赖的默认输出，属破坏性变更 | 大版本中改为表格 + `--json`，并写迁移说明 |
| B5 | 短选项与 `--local` 命名清理 | 影响现有脚本 | `-t` 专用于 PTY、超时只用 `--timeout`；`forward` 只保留 `-L`，去掉 `--local` 别名 |
| B6 | `forward` 支持 IPv6 | 需要重新设计 spec 语法与绑定地址 | 支持 `[::1]:port`，或引入 `--target host:port --listen port` |
| B7 | 全命令 JSON 输出统一 | 工作量大，需定义稳定 schema | 只在 `--json` 支持的命令输出结构化结果；其余命令显式拒绝 |
| B8 | 帮助本地化 | 当前全英文，暂不在本次范围 | 增加 `help --lang zh` 或独立文档站点 |

## 4. 本次实现细节

### 4.1 `take_all_options`

```rust
pub fn take_all_options(args: &mut Vec<String>, names: &[&str]) -> AppResult<Vec<String>>
```

- 反复取出所有匹配的选项及其值；每个值不能以 `--` 开头（与 `take_option` 一致）。
- 缺值时报 `"{name} is missing a value"`。
- `parse_forward_args` 用它替换 `while let Some(spec) = take_option(...)`。

### 4.2 全局选项矩阵

新增：

```rust
pub fn reject_unsupported_global(
    command: &str,
    global: &GlobalArgs,
    allow_no_cache: bool,
    allow_cache_ttl: bool,
    allow_insecure_skip_host_key: bool,
) -> AppResult<()>
```

- `list`、`stop-daemon`：三者全不允许。
- `shell`、`forward`：只允许 `--insecure-skip-host-key`。
- `exec`、`upload`、`download`：全允许（`--json` 已在解析阶段拒绝）。
- `sync`：在 `parse_sync_args` 中直接拒绝 `--no-cache`、`--cache-ttl`；`--insecure-skip-host-key` 保留。
- `tool`：`--no-cache` 有效；`--cache-ttl` 仍不支持（保持现有报错）。
- `mcp-serve`：保持独立解析器，不接受这些全局项。

### 4.3 `init-config`

- 新增 `InitConfigArgs { config_path, force, help, version }`。
- `config::init_config(target: &Path, force: bool)`：
  - 目标存在且 `!force`：报错并提示 `--force`；
  - 否则创建父目录并写入内嵌模板；
  - 打印最终路径。
- 不再调用 `utils::project_root()`，避免发布后找不到 `example.config.json`。

### 4.4 文档与语义

- 顶层帮助增加：
  - `--json` 仅 `tool`/`sync` 支持；
  - 全局选项位置规则按命令说明；
  - Exit codes：`0` 成功、`1` 通用错误、`4` sync 并发冲突；`shell` 透传远端退出码；`tool run` 调用成功即 `0`。
- 命令别名标注 `legacy alias`，不删除。
- `tool run` 的 usage 把 `--args-stdin` 标为可选。

## 5. 验收与测试

1. `cargo fmt --check`（如工具链提供 rustfmt）。
2. `cargo check`.
3. `cargo test`.
4. 新增/更新单测：
   - `forward` 重复 `-L`；
   - `init_config` 内嵌模板、`--force`；
   - `help_text` 覆盖全部公开命令；
   - `reject_unsupported_global` 矩阵；
   - `resolve_timeout` 三种来源优先级。
5. 手工核对：
   - `ssh-wrapper help init-config`；
   - `ssh-wrapper init-config --help`（不得创建文件）；
   - `ssh-wrapper forward -L 15432:localhost:5432 -L 8080:web:80 db`；
   - `ssh-wrapper list --no-cache` 报错，`ssh-wrapper exec server --no-cache "pwd"` 正常。

## 6. 兼容性说明

本次包含以下行为收紧（有意为之）：

- `--json` 在 `list`/`exec`/`upload`/`download`/`shell`/`forward`/`stop-daemon` 上从“静默无效”变为“明确报错”。
- `--no-cache`/`--cache-ttl` 在 `list`/`stop-daemon` 上报错；`--no-cache`/`--cache-ttl` 在 `shell`/`forward`/`sync` 上报错。
- `download_file` 的内部函数签名删除 `timeout_ms` 参数（仅 crate 内部使用，不影响 CLI）。

这些变更更适合以一次 minor 版本发布，并在 CHANGELOG 中说明。

## 7. 回滚方式

所有改动均通过 git patch 交付，可直接 `git apply -R` 回滚；未提交到远端。

## 8. 实施结果

实施日期：2026-12-11。工具链：rustc 1.100.1 / cargo 1.100.1（aarch64-unknown-linux-gnu）。

已完成 T1-T11：

| 编号 | 结果 | 验证 |
|---|---|---|
| T1 | `forward -L` 可重复 | `parse_forward_accepts_repeated_local_flags`；手工 `forward -L a -L b no-such-conn` 只报连接不存在 |
| T2 | `init-config` 支持 `--help/--config/--force` | `parse_init_config_supports_config_and_force`；手工 `init-config --help` 不创建文件 |
| T3 | 内嵌模板 | `init_config_writes_embedded_template`；任意 cwd 可初始化 |
| T4 | `help init-config/version` | `every_public_command_has_help_text`；手工 exit 0 |
| T5 | `--json` 仅 tool/sync | `parse_global_rejects_json_for_shared_commands`；手工 `exec --json` 报错 |
| T6 | 全局选项能力矩阵 | `reject_unsupported_global_reports_first_unused_flag`；手工 `list --no-cache`、`sync --no-cache` 报错 |
| T7 | 帮助修正 | `--help` 文本人工核对 |
| T8 | tool timeout 优先级 | 3 个 `tool::cli::tests` |
| T9 | 移除 download 死参数 | `cargo check --all-targets` 通过 |
| T10 | 错误文案 | 现有断言同步更新 |
| T11 | `--insecure` 警告 | 运行时 stderr 输出 |

验证命令与结果：

- `cargo check --all-targets`：通过。
- `cargo test`：**102 passed, 0 failed**。
- `cargo build`：通过（用于手工验证二进制）。
- 手工验证：
  - `help init-config` → 输出帮助，exit 0；
  - `init-config --help` → 不创建任何文件；
  - `init-config` → 创建成功；再次执行 → exit 1 并提示 `--force`；`--force` → exit 0；
  - `list --no-cache` → `--no-cache is not supported by list`；
  - `exec --json server pwd` → `--json is only supported by the tool and sync subcommands`；
  - `sync --no-cache bundle p` → `--no-cache is not supported by sync`；
  - `forward -L 15432:... -L 8080:... no-such-conn` → `Connection not found`（说明两个 `-L` 均被接受）。

未实施项：B1-B8（统一解析层、exec 退出码/stderr、list 默认输出、命名清理、IPv6、全命令 JSON、帮助本地化），原因见 3.2。

## 9. 与远程 main（23487f0）的合入

合入日期：2026-12-11。远程 `23487f0` 相对原基线 `e2694a5` 带来以下变化：

- `args.rs` / `forward.rs`：错误文案补空格（与本计划 T10 重叠）；
- `main.rs` / `utils.rs`：抽出 `utils::build_remote_exec`，CLI exec、daemon execute、tool exec 共用；
- `sync.rs`：新增 `should_run_post_hooks`（`--if-changed` 无变更时跳过 post hooks）与 `mirror_first_run_warning`；
- `utils.rs`：新增 `create_private_append`（spill 文件 0600）与 current-thread runtime；
- `.gitignore`：不再忽略 `Cargo.lock`；`AGENTS.md` 新增 4 条 gotcha。

合入方式：

| 文件 | 处理 |
|---|---|
| `src/config.rs`、`src/tool/cli.rs`、`src/transfer.rs` | 远程未改动，保留本地修改 |
| `src/args.rs`、`src/forward.rs` | 远程仅改文案，采用本地更完整的文案、`take_all_options` 与测试 |
| `src/main.rs` | 采用本地重写，并保留远程的 `utils::build_remote_exec` 调用 |
| `src/sync.rs` | 以远程版本为基础，仅追加 `--no-cache`/`--cache-ttl` 拒绝与 `warn_if_insecure` |
| `AGENTS.md` | 以远程版本为基础，追加 CLI parameter model 等本地条目，并修正过时的 `Cargo.lock` 描述 |
| `docs/plan/...plan.md` | 保留本计划，并补充本节合入说明 |

未将 `Cargo.lock` 纳入 patch：它是本地构建产物，远程尚未提交。

验证：在 `23487f0` 上执行 `cargo test`，结果为 **106 passed, 0 failed**（远程新增 4 个测试 + 本地 102 个）。