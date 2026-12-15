# sync 功能评审问题修复设计

> 日期：2026-12-15
> 基线：`main`（v0.5.0，含 `sync-concurrency-lock-*`、`sync-issues-and-fixes`、`sync-remaining-design` 已合入）
> 范围：`src/sync.rs`、`src/sync/modes.rs`、`src/sync/remote.rs`、`src/bundle.rs`、`docs/user-guide/sync.md`
> 来源：对 sync 实现的完整代码评审，聚焦「语义不一致 + 文档与实现对不上 + status 行为一致性」三类缺陷。

## 0. 结论

sync 的整体设计（四模式 + 本地锁/远端 lease/manifest 指纹 CAS 三级并发 + 原子写 + 断点续传 + dry-run 无副作用）已经成熟合理。本次不重构架构，只修**可静态确认的语义缺陷与一致性缺口**：

| # | 级别 | 问题 | 处理 |
|---|---|---|---|
| F-1 | P1（正确性） | `verified` 字段语义在 bundle / incremental / artifact 之间相反，且 dry-run 下取值不一致 | 本次修 |
| F-2 | P2（一致性） | `--yes` 是死参数：解析但从不读取，与 help / 用户文档「Do not prompt before deleting」不符 | 本次修 |
| F-3 | P2（一致性/安全） | `status` 模式未走 `ensure_local_path_allowed`，且 `remoteRoot` 未 `trim`，与其它三模式不一致 | 本次修 |
| F-4 | P2（文档） | manifest「部署基线 ≠ 远端真实快照」、`verified` 语义未在用户文档讲清 | 本次修（文档） |
| F-5 | P3（安全） | `keepPackages` 裁剪命令把 `nameTemplate` 前缀直接拼进 shell | 本次修 |
| F-6 | P3（功能） | `verify.sample` 仅为打印提示，未真正抽样校验 | 本次修 |
| F-7+ | 已知边界 | 并发上传、mirror/verify 的 `find` 全树扫描、lease 尽力而为语义 | 不在本次，见 §4 |

## 1. 现状与问题取证

### F-1 `verified` 语义不一致

- bundle：`verify_remote` 成功返回 `Ok(true)`（`src/bundle.rs:706-709`，`mode=="none"` 时也直接 `Ok(true)`），`report.verified = true`。
- incremental：默认 `count+size` 校验**通过后**却执行 `verified = profile.verify.mode == "none"` → `false`（`src/sync/modes.rs:344`）。
- artifact：同样 `verified = profile.verify.mode == "none"` → `false`（`src/sync/modes.rs:434`）。
- dry-run：incremental 初值 `true`（`modes.rs:271`），artifact 初值 `!cli.dry_run = false`（`modes.rs:397`）。

即同为「默认 `count+size` 校验通过」，bundle 报 `verified=true`、incremental/artifact 报 `false`；dry-run 下 incremental `true`、artifact `false`。机器无法据此可信判断。

### F-2 `--yes` 死参数

`--yes` 仅在解析处赋值：`src/sync.rs:122`（字段）、`152`（初值）、`173`（`"--yes" => cli.yes = true`），运行时无任何读取（`modes.rs`/`lock.rs`/`remote.rs` 均未引用）。而 `docs/user-guide/sync.md` 的 Options 表声明「`--yes` Do not prompt before deleting remote files」。实际 `delete=mirror` 只校验 `--allow-delete`（`modes.rs:189-193`），并无交互提示。

### F-3 `status` 一致性缺口

- `status_mode`（`src/sync/modes.rs:453`）只 `local_root(profile)?`，未调用 `ensure_local_path_allowed`；其它三模式均有（`modes.rs:71`、`163`、`373`）。
- `status_mode` 内直接用 `profile.remote_root`（未 `trim`），其它模式用 `profile.remote_root.trim()`。

（`status` 只读，影响面小，但既违反 AGENTS.md「Local paths touched by transfer and sync must pass `ensure_local_path_allowed`」，也与其余模式风格不一致。）

## 2. 修复方案

### F-1 统一 `verified` 语义

**定义（写入字段注释与文档）**：`verified` 表示「本次运行是否已按 profile 的 `verify` 模式对远端结果执行了校验，且校验通过」。

- `verify.mode == "none"`：未执行校验 → `verified = false`（不声称已校验）。
- `verify.mode != "none"` 且校验成功：`verified = true`（校验失败会 `Err` 退出，走不到这里）。
- `--dry-run`：未执行任何校验与远端变更 → `verified = false`。

落地：
- `src/bundle.rs`：`verify_remote` 的 `mode == "none"` 分支由 `Ok(true)` 改为 `Ok(false)`；其余成功仍 `Ok(true)`。这样 `bundle` 报告与上述定义一致。
- `src/sync/modes.rs` `incremental_mode`：`verified` 初值改 `false`；非 dry-run 结尾 `verified = profile.verify.mode != "none"`。
- `src/sync/modes.rs` `artifact_mode`：结尾 `verified = profile.verify.mode != "none"`（dry-run 分支已跳过，初值 `!cli.dry_run` 保持 `false` 语义）。

> 说明：`verify.mode == "none"` 现在报 `verified=false`（未校验），比旧行为（bundle 报 true）更诚实；这是一次有意的行为变化，需在用户文档「Summary output」中说明。

### F-2 移除 `--yes`

既然 `--allow-delete` 已是 `delete=mirror` 的人工硬门槛（`modes.rs:189-193`），`--yes` 既无行为也无交互点，直接移除最干净：

- `src/sync.rs`：删除 `SyncCli.yes` 字段、初值、`"--yes" => cli.yes = true` 解析分支、`HELP_SYNC` 中的 `--yes` 行。
- `docs/user-guide/sync.md`：Options 表删除 `--yes` 行，并在「Delete modes」补充「删除前无需交互确认，`--allow-delete` 为唯一显式同意」。

> 兼容性：`--yes` 从未产生行为，移除不改变任何实际效果；若有脚本误传 `--yes`，会得到「Unsupported sync option」明确报错（符合 AGENTS.md「Commands reject switches they do not honour」）。

### F-3 `status` 一致性

- `status_mode` 在得到 `root` 后调用 `ensure_local_path_allowed(connection, &root)?`。
- 方法体开头统一 `let remote_root = profile.remote_root.trim().to_string();`，后续一律使用 `remote_root`。

### F-4 文档

`docs/user-guide/sync.md`：
- Options 表删除 `--yes`。
- 「Delete modes」明确 `--allow-delete` 为唯一人工同意点。
- 「Manifest」补充：manifest 是**部署基线**，不是远端真实文件镜像；远端孤儿文件（overlay 遗留、本地 exclude 且未 preserve 的文件）不会出现在 manifest，`status` 因此看不到，只有 `incremental --dry-run`（`delete=mirror`）才会列出删除集。
- 「Summary output」补充：`verified` 语义（见 F-1）。

### F-5 `keepPackages` 前缀转义

`src/bundle.rs` 的包裁剪命令改为用 `shell_remote_path(&prefix)` 单引号包裹前缀，尾部 `*` 仍作 glob；前缀中的 shell 元字符不再进入命令解释。

### F-6 `verify.sample` 实际抽样

`src/sync/remote.rs` 新增纯函数 `select_samples`（确定性均匀抽样）与 `verify_sampled_hashes`（对抽样文件用远端 `sha256sum` 比对本地 SHA-256；远端缺 `sha256sum` 时降级为一次警告并放行，因 count/size 已覆盖全部文件）。`incremental`/`artifact` 在 `verify.sample > 0` 时调用；移除原「future work」提示。

## 3. 验证

- 静态：`verified` 三处赋值口径一致；`--yes` 全仓无残留引用；`status_mode` 新增 `ensure_local_path_allowed` 且 `remote_root` 全用 trim 值。
- 构建/测试：已安装 Rust 1.100.1 + cmake 4.5.1（aarch64 EulerOS）；`cargo test` → 125 passed / 0 failed；`cargo build` 成功（dev profile）。新增单测 `sync::remote::tests::select_samples_bounds_and_dedupes`。
- 抽样哈希的远端交互（`sha256sum`）依赖真实 SSH 环境，未做 e2e；降级路径保证远端缺该命令时不影响成功。

## 4. 后续项（已知边界，不在本次实现）

| 项 | 原因 | 后续建议 |
|---|---|---|
| 并发上传（分片/多文件并行） | 需在单写者/lease 约束下重新设计并做真实远端压测 | 大文件集性能优化专项 |
| mirror/verify 的 `find` 全树扫描开销 | 正确性优先，暂接受 | 增量索引或 `stat` 批量化 |
| 远端 lease 强一致（SFTP 无真 CAS） | 已文档化为「尽力而为」 | 保持，配合 manifest 指纹 CAS |

## 5. 实施状态（2026-12-15 已完成）

| # | 问题 | 修改 | 状态 |
|---|---|---|---|
| F-1 | `verified` 语义不一致 | bundle 的 `verify.mode=none` 返回 `Ok(false)`；incremental/artifact 改为 `verified = mode != "none"`；incremental 初值与空变更集改 `false` | ✅ |
| F-2 | `--yes` 死参数 | 删除 `SyncCli.yes` 字段/初值/解析分支、`HELP_SYNC` 行、用户文档行 | ✅ |
| F-3 | `status` 一致性 | `status_mode` 增加 `ensure_local_path_allowed`，统一用 `remote_root = trim()` | ✅ |
| F-4 | 文档 | `docs/user-guide/sync.md` 更新 `--yes`/删除同意点/manifest 语义/`verified` 语义；`AGENTS.md` 增 `verified` 契约 | ✅ |
| F-5 | `keepPackages` 前缀转义 | 裁剪命令用 `shell_remote_path(&prefix)` 包裹前缀，保留 `*` glob | ✅ |
| F-6 | `verify.sample` 实际抽样 | 新增 `select_samples` + `verify_sampled_hashes`（远端 `sha256sum`，可降级）；incremental/artifact 接入，移除 future-work 提示 | ✅ |

验证：已安装 Rust 1.100.1 + cmake 4.5.1（aarch64 EulerOS），`cargo test` 125 passed / 0 failed，`cargo build` 成功（dev profile）。

行为变化：
1. `verify.mode != none` 且校验通过时，bundle/incremental/artifact 统一报 `verified=true`；`verify.mode=none` 与 `--dry-run` 统一报 `verified=false`。
2. `--yes` 被移除；传入会报 `Unsupported sync option`（原本也无任何行为）。
3. `status` 现在也校验 `allowedLocalPaths`。
