# 项目同步功能问题清单与修改方案

> 日期：2026-12-04
> 基线：main 分支 v0.5.0（sync 层已落地，见 `project-sync-plan.md` §10）
> 范围：`src/sync.rs`、`src/manifest.rs`、`src/bundle.rs` 及相关文档

## 1. 问题清单

按严重度分级，编号沿用评审报告（P1 = 正确性缺陷，P2 = 设计瑕疵，P3 = 工程性问题）。

| 编号 | 级别 | 问题 | 位置 |
|---|---|---|---|
| I-1 | P1 | `--dry-run` 时 `preCommands` 仍会真实执行，违反帮助文本 "without changing the remote host" 的承诺 | `sync.rs` `execute_async`（pre 无 dry_run 保护，post 有） |
| I-2 | P1 | manifest mtime 为秒级粒度；manifest 基线模式下同秒内修改且 size 不变的文件会被漏传 | `manifest.rs` `manifest_file`（`as_secs`）、`same_file` |
| I-3 | P2 | glob 每次 `glob_match` 调用都重新编译正则（scan 热路径 O(files×patterns) 次编译）；非法 pattern 静默回退 `^$`（永不匹配），配置错误被无声吞掉 | `manifest.rs` `glob_match`/`compile_glob` |
| I-4 | P2 | artifact 模式 `verify.mode=count+size` 只对第一个文件做 `test -e`，count/size 均未执行，`verified` 恒为 `true`，JSON 输出有误导 | `sync.rs` `artifact_mode` |
| I-5 | P2 | `delete=mirror` 的删除集基于远端 manifest 记录而非远端实际文件树；overlay bundle 的残留旧文件（不在 manifest 内）永远无法被清除，与设计文档 §6.4 "删除远端不在本地集合中的文件"语义不符 | `sync.rs` `incremental_mode` |
| I-6 | P2 | 远端 manifest 直接 `CREATE|TRUNCATE|WRITE` 覆盖写：进程中断会留下半截损坏的 manifest，基线丢失；设计文档 §6.8 要求 "临时文件 + rename" 未落地 | `sync.rs` `write_remote_manifest` |
| I-7 | P3 | `--if-changed` 是死 flag：帮助文本与解析器支持，但编排逻辑从不读取；行为恰好等价（空变更集本就成功），CI 无法从输出机器判断"是否有变更" | `sync.rs` |
| I-8 | P3 | swap 策略在解压脚本执行失败（`exec_checked` 早退）时，`staging/.ssh-wrapper-new.<sha>` 半棵树残留无清理 | `bundle.rs` `deploy` |
| I-9 | P3 | `take_value` 拒绝以 `--` 开头的值，极端情况合法参数值（如以 `-` 开头的路径）被误判为缺参且无出路 | `sync.rs` `take_value`/`parse_sync_args` |
| I-10 | P3 | 远端 manifest 并发写入无锁（双终端同时 sync 同一 profile 互相覆盖） | `sync.rs` `write_remote_manifest` |

## 2. 修改方案

### S1（I-1）：dry-run 跳过钩子命令

- `execute_async` 中 pre 与 post 统一加 `!cli.dry_run` 条件；提取纯函数 `should_run_hooks(mode, dry_run) -> bool` 并加单测。
- dry-run 会话仍允许只读操作（读远端 manifest、zstd 探测），仅禁止变更类副作用。

### S2（I-2）：mtime 毫秒精度 + 兼容比较

- `manifest_file` 的 mtime 改为毫秒（`as_millis`）。
- `same_file` 引入 `mtime_matches`：毫秒值落在秒值对应的秒区间内（`s*1000 <= ms < (s+1)*1000`）视为同一时刻，保证旧版秒级远端清单在升级后不触发一次性全量重传；两侧同单位（秒 vs 秒、毫秒 vs 毫秒）时行为不变，秒级粒度漏检问题消除。
- 单测覆盖：同毫秒相同、同秒旧清单兼容、不同毫秒判 modified。

### S3（I-3）：glob 预编译与校验

- 新增 `GlobPattern`（预编译 regex + has_slash 标记）、`GlobSet`（多 pattern 集合）。
- `compile_glob` 校验语法：空 pattern、`[`、`{`（不支持的字符类/花括号语法）返回 `AppError`，不再静默回退。
- `PathFilter::new` 改为返回 `AppResult<Self>`，include/exclude 在构造时预编译并校验；`scan_local` 热路径零重复编译。
- `preserve` / `deny` 低频匹配同样改用 `GlobSet`，并在 profile 校验阶段（`validate`）预先校验全部 pattern，配置错误在执行前报错。
- 保留 `glob_match` 自由函数（编译失败返回 false）供测试与非热路径使用。

### S4（I-6）：远端 manifest 原子写

- `write_remote_manifest` 改为写 `{manifest}.tmp` 后 SFTP `rename` 覆盖；rename 失败（不支持覆盖的服务器）时先删目标再重试。
- 中断最多留下 `.tmp` 残留，主 manifest 始终完整或为"不存在"（增量回退逻辑可处理）。

### S5（I-4）：artifact verify 真实化

- 新增 `verify_artifact_files`：远端 `cd <remoteRoot> && find . -type f` 列出实际文件集，校验全部 include 目标存在；缺失则报错并列出前若干条。
- `verified` 如实反映校验结果；`verify.mode=none` 跳过；dry-run 保持与 bundle 一致（`verified=true` 表示"未发现不一致"）。
- `verify.sample` 提示保留（逐文件哈希抽样仍为 S5 后续项）。

### S6（I-5）：mirror 基于远端实际文件树

- 新增 `read_remote_file_set`：SFTP 递归列出 remoteRoot 下全部文件（相对路径；跳过 `.ssh-wrapper-sync.json` 及 `.tmp`；symlink 按文件处理不跟随）。
- `incremental_mode` 重构变更集计算：
  - `delete=mirror`：删除集 = 远端实际文件 − 本地扫描集合，跳过 `preserve`（预编译 GlobSet）；`--allow-delete` 前置校验；puts 仍按 git 变更集或 manifest diff 计算。
  - 非 mirror：行为不变。
- 提取纯函数 `mirror_deletes(remote, local, preserve)` 便于单测。
- 文档明示：mirror 会删除本地 exclude 且未 preserve 的远端文件（如远端 `target/`），必须先 `--dry-run` 预览。

### S7（I-7/I-8/I-9）：P3 三项

- I-7：`SyncSummary` 增加 `changed: bool` 字段（JSON 机器可判）；incremental 空变更集 `changed=false`，其余模式恒 `true`；帮助文本更新 `--if-changed` 语义说明。
- I-8：swap 脚本执行失败时清理 `new_dir`（`rm -rf`），避免半棵树残留。
- I-9：`parse_sync_args` 支持 `--opt=value` 语法（预处理拆分）；`take_value` 继续拒绝 `--` 前缀以防误吞 flag，错误信息提示 `--opt=value` 出路。

### I-10（文档声明，不实现锁）

单用户工具场景下风险低，不做远端锁；在本文与 AGENTS.md 标注"不要并发对同一 profile 执行 sync"。

## 3. 实施阶段与验收

| 阶段 | 内容 | 涉及文件 |
|---|---|---|
| S1 | I-1 dry-run 钩子保护 | `sync.rs` |
| S2 | I-2 mtime 毫秒 + 兼容比较 | `manifest.rs` |
| S3 | I-3 glob 预编译/校验 | `manifest.rs`、`sync.rs`、`bundle.rs` |
| S4 | I-6 manifest 原子写 | `sync.rs` |
| S5 | I-4 artifact verify | `sync.rs` |
| S6 | I-5 mirror 远端实际树 | `sync.rs` |
| S7 | I-7/I-8/I-9 | `sync.rs`、`bundle.rs` |

验收：`cargo test` 全量通过；每阶段附带针对新行为的单测；完成后更新 AGENTS.md 与本文"实施状态"。

## 4. 实施状态（2026-12-04，已完成）

### 落地清单

| 阶段 | 问题 | 修改内容 | 状态 |
|---|---|---|---|
| S1 | I-1 | `execute_async` 的 pre/post 钩子统一走 `should_run_hooks(mode, dry_run)`，dry-run 不再执行任何 pre/post 命令 | ✅ |
| S2 | I-2 | `manifest_file` mtime 改为毫秒；新增 `mtime_matches`（毫秒值落在旧版秒值的一秒窗口内视为同一时刻），升级不触发全量重传 | ✅ |
| S3 | I-3 | 新增 `GlobPattern`/`GlobSet` 预编译；`PathFilter::new` 返回 `AppResult`；空 pattern、`[`、`{` 在 `SyncProfile::validate` 阶段报错；`preserve`/`deny` 改用预编译 `GlobSet` | ✅ |
| S4 | I-6 | `write_remote_manifest` 改为写 `<manifest>.tmp` 后 SFTP rename 覆盖（不支持覆盖的服务器先删再重试） | ✅ |
| S5 | I-4 | 与 `fix sync` 合并时保留其逐文件 SFTP metadata 校验（`verify_uploaded_files`，count/size），强于本方案的单条 `find` 存在性检查；`verified` 如实反映，未新增 `verify_artifact_files` | ✅（以 metadata 校验落地） |
| S6 | I-5 | 新增 `read_remote_file_set`（远端 `find`，跳过 `.git`/`BUILD_INFO.txt`/manifest/`*.tmp`）与纯函数 `mirror_deletes`；mirror 删除集 = 远端实际文件 − 本地扫描 − preserve，`--allow-delete` 前置校验 | ✅ |
| S7 | I-7 | `SyncSummary` 新增 `changed: bool`（JSON/文本输出），incremental 空变更集 `changed=false`，status 反映 diff 是否为空 | ✅ |
| S7 | I-8 | swap 解压脚本失败时清理 `.ssh-wrapper-new.<sha>` 半棵树 | ✅ |
| S7 | I-9 | `parse_sync_args` 支持 `--opt=value`；`take_value` 错误信息提示该出路 | ✅ |
| — | I-10 | 不实现远端锁，已在本文与 AGENTS.md 标注"不要并发对同一 profile 执行 sync" | 文档 |

### 验证

- `cargo test`：补丁基线上 48 个单元测试全部通过（退出码 0），含新增测试：
  - `hooks_run_only_for_real_transfer_modes`（S1）
  - `mtime_matches_supports_legacy_second_precision`（S2）
  - `filter_rejects_invalid_or_unsupported_globs`、`globset_compiles_once_and_matches_any_pattern`（S3）
  - `validate_rejects_unsupported_glob_syntax`（S3，profile 校验）
  - `mirror_deletes_removes_remote_only_files`（S6）
  - `parse_sync_accepts_eq_form_options`（S7）
- 合入 `fix sync` 后按用户要求未执行编译/测试，上述清单为补丁基线的验证记录；合入后测试集合在其基础上叠加（fix sync 新增的 `is_within_root_bounds_directory_pruning` 等仍保留）。
- 未做端到端验证（需要真实 SSH 环境）：S4 的 rename 覆盖回退、S6 的 `read_remote_file_set` 与 S7 的 swap 清理均为远端交互逻辑，建议在下一次真实同步场景（dry-run → 真实）中确认。
- 合并说明：本补丁与 main 上的 `fix sync`（`docs/plan/project-sync-fixes.md`）存在交叠，冲突解决原则为保留 `fix sync` 已落地的更强实现（S4 原子写、S5 metadata 校验、远端目录清理），叠加本补丁的新行为（S1/S2/S3/S6/S7）；S6 落地后 mirror 不再要求远端 manifest 基线（`delete=mirror requires an existing remote sync baseline` 守卫已随远端真实树扫描的引入而移除）。

### 行为变化提示

1. `--dry-run` 现在严格无副作用（此前 preCommands 会真实执行）。
2. manifest 基线的 mtime 变为毫秒；旧秒级远端清单通过 `mtime_matches` 兼容，不会触发一次性全量重传。
3. `sync.json` 中非法 glob（空、`[`、`{`）在执行前报错，不再静默失效。
4. `delete=mirror` 现在会删除远端真实存在但本地没有的文件（含 overlay bundle 残留、本地 exclude 且未 preserve 的文件）；务必先 `--dry-run` 审查。
5. `artifact` 模式 `verify.mode != none` 时执行逐文件 SFTP metadata 校验（count 查存在、count+size 还比对大小，沿用 fix sync 实现），失败会使命令失败。
6. `--json` 输出新增 `changed` 字段。
