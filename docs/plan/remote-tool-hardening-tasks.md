# 远程工具依赖加固：任务清单与修改方案

> 日期：2026-12-15
> 基线：`main@2d3f205 update remote dep probe`
> 前置分析：`docs/plan/remote-tool-dependencies.md`（R-1 ~ R-6 已部分落地）
> 范围：`src/probe.rs`、`src/bundle.rs`、`src/sync/modes.rs`、`src/sync/remote.rs`、
> `src/tool/executor.rs`、`src/tool/error.rs`、`src/sync.rs`、`docs/user-guide/*`、`AGENTS.md`

## 0. 背景

`2d3f205` 已引入 `probe.rs`、结构化 `remote-tool-missing` 错误、SFTP 版 `verify`，并把
`overlay` 改为「临时目录解压后合并」。但复核发现该版本仍有 **3 个正确性/静默失败问题**
和若干兼容性、性能、可诊断性问题。本文件把剩余问题拆成可执行任务，按依赖顺序实施。

## 1. 任务总表

| ID | 优先级 | 问题 | 修改点 | 状态 |
|---|---|---|---|---|
| T-1 | P1 | `probe` 丢了 `command -v zstd`，`tar --zstd` 假阳性；回退目标 `gzip` 未探测；探测失败与「缺工具」混同 | `src/probe.rs` 重构 | ✅ 已完成 |
| T-2 | P1 | `mirror`/`status` 的 `find` 失败被 `|| true` 吞掉，缺 `find` 时静默不删 | `src/sync/remote.rs`、`src/sync/modes.rs` | ✅ 已完成 |
| T-3 | P1 | `overlay` 合并阶段失败仍半更新，文档只承诺「解压」阶段 | `src/bundle.rs` 错误提示 + 文档 | ✅ 已完成 |
| T-4 | P2 | `--dry-run` 预检自相矛盾：`bundle_mode` 直接 `Err`，`deploy` 的告警分支不可达 | `src/sync/modes.rs`、`src/bundle.rs` | ✅ 已完成 |
| T-5 | P2 | 降级链只看远端：本地缺 `zstd`/`gzip` 不回退，回退目标未校验 | `src/bundle.rs`、`src/sync/modes.rs` | ✅ 已完成 |
| T-6 | P2 | `verify` 逐文件 SFTP `stat`，`count` 模式也逐文件，缺少快路径 | `src/bundle.rs` | ✅ 已完成 |
| T-7 | P2 | tool 侧缺 `grep`/`find`/`patch` 仍是 `non_zero_exit`，未映射 `remote_tool_missing` | `src/tool/executor.rs`、`src/tool/error.rs` | ✅ 已完成 |
| T-8 | P3 | `missing_tools_error` 的 hint 对 `strip`/`gzip`/`find` 不精准 | `src/probe.rs` | ✅ 已完成 |
| T-9 | P3 | 新逻辑缺少单测（probe 解析、格式选择、tool 映射、overlay 脚本） | 各模块 `#[cfg(test)]` | ✅ 已完成 |
| T-10 | P3 | `sync --help`、用户文档、`AGENTS.md` 未覆盖新增行为 | `src/sync.rs`、`docs/user-guide/*`、`AGENTS.md` | ✅ 已完成 |

不做（记录为后续）：远端能力结果跨调用缓存（需 daemon 会话级缓存）、busybox
`--strip-components` shim、MCP 对 `remote_tool_missing` 的专门映射层。

## 2. 详细方案

### T-1 探测模块补全与失败区分（P1）

**现象/取证**
- `src/probe.rs:33-35` 只探测 `command -v tar` 与 `tar --help` 的两个 flag，**没有**
  `command -v zstd`；而 GNU tar 的 `--zstd` 依赖外部 `zstd` 可执行。
- 本地实测：PATH 中仅有 `tar`+`grep` 时，探测输出 `tar_zstd=1`，实际解压报
  `tar (child): zstd: Cannot exec: No such file or directory`。
- `src/probe.rs:41-43` 探测命令失败直接返回 `default()`（全 false），随后报
  「missing required tools」，把连接/shell 问题误报成缺工具。

**方案**
1. `RemoteCapabilities` 增加本次实际使用的能力项：`zstd`、`gzip`、`find`、`wc`、
   `grep`、`patch`；`tar_zstd` 语义改为「`tar --zstd` 且 `zstd` 可执行」。
2. 抽出纯函数 `parse_probe_output(&str) -> RemoteCapabilities`，便于单测。
3. `probe` 返回 `RemoteProbe { caps, error: Option<String> }`：exec 失败时
   `error=Some(...)`、`caps=default()`。调用方先判断 `error`，再判断缺失：
   - `error` 存在 → `AppError::new("failed to probe remote capabilities: {e}")`
   - 否则缺失 → `missing_tools_error`
4. 探测脚本（单次 exec，POSIX）：
   ```sh
   { command -v tar ...; command -v zstd ...; command -v gzip ...;
     command -v find ...; command -v wc ...; command -v grep ...; command -v patch ...;
     tar --help 2>&1 | grep -q -- '--strip-components' ...
     tar --help 2>&1 | grep -q -- '--zstd' ... } 2>/dev/null
   ```
   `tar_zstd` 仅在 `tar --help` 命中 **且** `command -v zstd` 成功时为真。

**验收**：`missing_required` 单测覆盖「有 --zstd flag、无 zstd 可执行」；本地 shell
模拟缺 zstd 时 `missing_required([CAP_TAR_ZSTD])` 非空。

### T-2 `mirror`/`status` 的 `find` 不再静默（P1）

**方案**
1. `src/sync/remote.rs:47` `read_remote_file_set` 去掉 `|| true`，改为
   `cd -- <root> && find . -type f`；远端失败即返回 `Err`（`delete=mirror` 之前会
   拿到空集并「成功」删除 0 个文件，是静默数据风险）。
2. `incremental_mode` 在 `delete == "mirror"` 分支前调用
   `RemoteCapabilities::probe`，缺 `find` 直接 `missing_tools_error(["find"])`。
3. `status_mode` 的 stale scratch 统计：`list_stale_remote_scratch` 保持 best-effort，
   但调用处把 `unwrap_or(0)` 改为匹配 `Err` 时打印一次 `[sync] warning: could not scan
   stale scratch (...)`，不再完全静默。

**验收**：无远端时通过 `cargo test` 回归；逻辑审阅确认 `mirror` 缺 `find` 会硬失败。

### T-3 `overlay` 合并阶段失败的可诊断性（P1）

**边界**：彻底回滚需要保留旧树快照（等同 `swap` 成本），本次不改变默认策略与语义；
只保证「失败可见、可恢复」。

**方案**
1. `build_overlay_script`（`src/bundle.rs:648`）保持「临时目录解压 → `cp -a` 合并」，
   但把 `cp` 失败纳入 `set -e`（已是）。
2. `deploy` 的脚本失败分支：为 `overlay` 的错误附加 hint
   `overlay merge may have partially updated the root; re-run bundle, or use strategy=swap for an atomic switch`（通过 `AppError::with_detail`）。
3. 文档 `docs/user-guide/sync.md` 的 `strategy` 说明补充：`overlay` 为非原子合并，
   合并阶段失败可能半更新，需重跑或改 `swap`。

**验收**：`build_overlay_script` 单测断言脚本包含 `rm -rf tmp` / `tar -xf` / `cp -a` / `rm -rf tmp`。

### T-4 `--dry-run` 预检语义统一（P2）

**方案**
1. `bundle_mode`（`src/sync/modes.rs:83-94`）：`missing` 非空时——
   `cli.dry_run` → `eprintln!` 告警后继续；否则 `return Err(missing_tools_error)`。
2. 删除 `deploy` 中 `if dry_run` 块内的重复 `RemoteCapabilities::probe`，避免二次探测
   与不可达告警；dry-run 的「缺工具」信息统一由 `bundle_mode` 输出。
3. 抽出纯函数 `required_caps(strip_components: usize) -> Vec<&'static str>` 供
   `bundle_mode`/测试复用。

**验收**：`required_caps` 单测；dry-run 缺 tar 时仅告警、不 `Err`。

### T-5 格式降级链闭环（P2）

**方案**
1. 新增纯函数（`src/bundle.rs`）：
   ```rust
   pub fn choose_bundle_format(requested, remote_zstd, local_zstd, local_gzip) -> String
   ```
   规则：`tar.zst` → 三方都满足才保留，否则 `tar.gz`（本地有 gzip）→ 否则 `tar`；
   `tar.gz` → 本地有 gzip 保留，否则 `tar`；`tar` → `tar`。
2. 新增本地探测 `local_tool_available(name)`（`Command::new(name).arg("--version")`）。
3. `bundle_mode` 用 `choose_bundle_format` 替代「只看 `caps.tar_zstd` 的 `effective_format`」，
   并在回退时打印原因（remote/local）。
4. 保留 `effective_format` 以兼容既有单测，内部转调用 `choose_bundle_format` 并假定
   本地工具可用。

**验收**：`choose_bundle_format` 覆盖 4 种组合；本地缺 `zstd` 时 `tar.zst` 回退 `tar.gz`。

### T-6 `verify` 增加 count 快路径（P2）

**方案**
1. `verify_remote` 增加 `caps: &RemoteCapabilities` 参数（由 `bundle_mode`/`deploy`
   传入，避免重复探测）。
2. 当 `mode == "count"`（不含 `size`）且 `caps.find && caps.wc` 时，用一次
   `find <root> -type f | wc -l` 比对 `manifest.file_count()`；否则回退逐文件 SFTP
   存在性校验（保持跨平台正确）。
3. `count+size`/`size` 保持逐文件 SFTP（正确性优先），在文档标注其 O(files) 次 RTT 成本。

**验收**：审阅路径；`cargo test` 回归。文档补充性能说明。

### T-7 tool 侧缺工具映射（P2）

**方案**
1. `src/tool/error.rs` 增加 `ErrorCode::RemoteToolMissing`（`as_str = "remote_tool_missing"`）。
2. `src/tool/executor.rs`：`run_shell_on_session` 在非 `exec` 工具上，若结果
   `exit_code` 为 126/127 或 stderr 命中 `command not found`/`not found`，把错误码
   改写为 `RemoteToolMissing`，并带 hint「install <tool> on the remote host」。
3. 抽出纯函数 `is_missing_tool_exit(code: i32, stderr: &str) -> bool` 便于单测。

**验收**：`is_missing_tool_exit(127, "sh: grep: not found") == true`；
`is_missing_tool_exit(1, "no match") == false`。

### T-8 `missing_tools_error` hint 精准化（P3）

按缺失项生成 hint：
- `tar` / `tar --strip-components` → 安装 GNU tar；busybox 可用 `stripComponents=0`。
- `tar --zstd` → 安装 `zstd` 或 `bundle.format=tar.gz`。
- `gzip` → 安装 `gzip` 或 `bundle.format=tar`。
- `find` / `wc` → 安装 findutils/coreutils（`delete=mirror` 需要 `find`）。
- `grep` / `patch` → 在远端安装对应工具。

### T-9 测试补齐（P3）

新增/扩展单测：`parse_probe_output`、`missing_required`（zstd/gzip/find）、
`choose_bundle_format`、`required_caps`、`is_missing_tool_exit`、`build_overlay_script`。

### T-10 文档与帮助（P3）

- `src/sync.rs` `HELP_SYNC` 增加 3 行「Remote requirements」。
- `docs/user-guide/sync.md`：格式降级链、overlay 非原子、verify 成本、mirror 依赖 find。
- `docs/user-guide/tools-mcp.md`：补充缺工具返回 `remote_tool_missing`。
- `AGENTS.md`：Bundle/Tool 段补充 probe fail-closed、mirror find 硬失败、tool 缺工具映射的 invariant。

## 3. 实施顺序

`T-1`（probe 基础设施）→ `T-5`（格式决策依赖 probe）→ `T-4`（dry-run 复用 probe）→
`T-2`（sync 依赖 probe）→ `T-6`（verify 收 caps）→ `T-7`（tool 映射）→ `T-8` →
`T-3`（错误提示）→ `T-9`（测试）→ `T-10`（文档）。

## 4. 验证计划

- 静态：`cargo build`、`cargo test`（含新增单测）。
- 本地 shell 模拟：
  - `PATH` 仅含 `tar`、`grep`、不含 `zstd`：探测 `tar_zstd=0`（修复后），解压 `tar.zst` 不再被选中。
  - `PATH` 无 `tar`：`missing_required` 报告 `tar`，不再出现裸 `[exit code] 127`。
  - `overlay` 脚本在本地模拟目录验证「旧文件保留、同名覆盖」。
- 行为演练：`sync bundle --dry-run` 缺工具时只告警；`delete=mirror` 缺 `find` 报
  `remote-tool-missing`。

## 5. 兼容性

- 不改变 `sync.json` / `config.json` schema。
- `sync bundle` 默认格式/策略不变；仅在本地缺压缩器时新增自动降级（原为硬报错）。
- `tool` 新增错误码值 `remote_tool_missing` 属于向后兼容的枚举扩展。
- 无新增 crate 依赖。

## 6. 实施结果（2026-12-15）

全部任务已实现并通过测试。

- **代码**：`src/probe.rs`（能力项 + 探测失败区分 + 精准 hint）、`src/bundle.rs`
  （`choose_bundle_format`/`local_tool_available`、verify 快路径、overlay 失败 hint）、
  `src/sync/modes.rs`（预检复用、dry-run 告警、mirror `find` 硬失败、stale 扫描告警）、
  `src/sync/remote.rs`（`find` 不再 `|| true`）、`src/tool/error.rs`
  （`remote_tool_missing`）、`src/tool/executor.rs`（126/127 映射）、`src/sync.rs`（帮助）。
- **测试**：新增 `parse_requires_zstd_executable_for_tar_zstd`、
  `parse_missing_tools_are_absent`、`choose_bundle_format_degrades_without_compressors`、
  `overlay_script_extracts_to_scratch_then_merges`、`required_caps_adds_strip_only_when_needed`、
  `missing_tool_exit_is_detected`、`required_remote_tool_maps_builtin_tools`
  及 hint 断言等。`cargo test`：**135 passed / 0 failed**。
- **本地模拟**：仅 `tar`+`grep`+`gzip`、无 `zstd` 时探测输出 `zstd=0`、`tar_zstd_flag=1`，
  解析后 `tar_zstd=false`（不再选 `tar.zst`）；`find` 缺失时包装命令退出 127（硬失败），
  远端 root 不存在时退出 0（允许首次 `delete=mirror`）。
- **已知边界**（保持为后续项）：能力探测无跨调用缓存；`count+size` 仍按文件 SFTP
  校验（O(files) 次 RTT）；busybox `--strip-components` shim；MCP 错误映射层未单列。
