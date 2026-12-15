# 远程工具依赖分析与加固设计

> 日期：2026-12-15
> 基线：`main`（`d19bf27 update sync temp`）
> 范围：`src/bundle.rs`、`src/sync/remote.rs`、`src/sync/modes.rs`、`src/tool/executor.rs`、`src/ssh.rs`、`src/error.rs`、`docs/user-guide/{sync,tools-mcp}.md`、`AGENTS.md`
> 来源：对「哪些功能依赖远程安装的工具、当前如何处置、现有设计是否合理」的专项分析，并给出加固修改方案。

## 0. 结论

整体方向是**合理**的：能用 SFTP 完成的操作一律走 SFTP（读/写/上传/下载/stat/非递归列目录都不依赖远程命令），真正依赖远程工具的只剩「打包解压、全树查找、采样哈希、grep、打补丁」这几类；并且对 `zstd`、`sha256sum` 做了探测与降级。

但这条链路只做了一半：**只有 `zstd` 一处做了真正的能力预检**，其余大量 GNU 工具是「假定存在、失败透传或静默忽略」，缺少统一的 remote preflight、缺少结构化错误码、缺少与本地侧对齐的友好提示；更关键的是**默认策略 `overlay` 在解压中途失败时不可回滚**，可能留下半更新的坏状态。据此提出 R-1 ~ R-6 六项加固：

| # | 级别 | 问题 | 处理 |
|---|---|---|---|
| R-1 | P1（正确性） | 默认 `overlay` 解压失败无回滚，可能留下半更新且 `verify` 的 `count>=` 弱校验发现不了污染 | 本次修 |
| R-2 | P1（兼容性） | `stat -c`/`xargs -r`/`grep -r --include`/`tar --zstd` 等 GNU 专属用法被隐式假定，未探测；busybox/Alpine/macOS 会失败或行为异常 | 本次修（探测 + 客户端聚合替代 + 文档声明） |
| R-3 | P2（可诊断） | 「缺少远程工具」无结构化错误码，仅把 stderr 拼进通用 `AppError`；本地有 `Install it ...` 提示，远程无 | 本次修 |
| R-4 | P2（预检） | `--dry-run` 不探测远程能力，假报成功，真正运行才失败 | 本次修 |
| R-5 | P2（语义） | `count+size` 校验中 size 分支 `if let Ok` 静默跳过，仍报 `verified=true`，与 AGENTS.md 的 `verified` 契约相悖 | 本次修 |
| R-6 | P3（文档） | 依赖清单分散，文档仅一行「need tar / compressor / remote find on PATH」，未覆盖其余命令与环境要求 | 本次修（文档） |

> 说明：本次不重构传输/并发架构，仅在既有 SFTP 优先 + 探测降级框架上补齐「预检 + 安全化 + 错误语义 + 文档」四面。

## 1. 依赖全景

### 1.1 两条执行通道

| 通道 | 实现 | 是否依赖远程命令 |
|---|---|---|
| SFTP 子系统 | `russh-sftp`（`src/ssh.rs::open_sftp_session`） | **否**，纯协议 |
| SSH exec | `channel.exec(true, command)`（`src/ssh.rs:388`） | **是**，命令交给远程用户**默认登录 shell**（`$SHELL -c`），要求在 `PATH` 中、POSIX shell 语法 |

结论：凡是走 SFTP 的能力（`read_file`/`write_file`/`upload`/`download`/`stat`/非递归 `list_dir`）都**不依赖**远程安装任何工具，这是设计上很扎实的分层。下文「远程工具依赖」全部发生在 SSH exec 通道。

### 1.2 远程工具依赖清单

**A. Bundle 部署（`src/bundle.rs`，远程执行）**

| 功能 | 远程命令 | 位置 | 可降级 |
|---|---|---|---|
| 归档内容安全校验（解压前） | `tar -tf <pkg>` | `bundle.rs:447` | 否（必需） |
| **解压（overlay/swap）** | `tar -xf <pkg> -C <dir> --strip-components=N` | `bundle.rs:648` / `bundle.rs:663` | 否（必需） |
| zstd 能力探测 | `command -v zstd && tar --help \| grep -q -- '--zstd'` | `bundle.rs:334` | 是（回退 tar.gz） |
| 校验文件数 | `find <root> -type f \| wc -l` | `bundle.rs:714` | 否（count 模式） |
| 校验总字节数 | `find ... -exec stat -c %s {} + \| awk '{s+=$1}...'` | `bundle.rs:739` | 是（`if let Ok` 静默跳过，见 R-5） |
| 清理崩溃残留 | `find ... -mmin +N -exec rm -rf {} +` / `-delete` | `bundle.rs:631-643` | 是（`let _` 忽略） |
| keepPackages 裁剪 | `ls -1t ... \| tail -n +N \| xargs -r rm -f` | `bundle.rs:580` | 是（`let _` 忽略） |
| swap 拷贝/搬运/回滚 | `mkdir`/`rm -rf`/`mv`/`cp -a` + `set -e`/`[ -e ]` | `bundle.rs:655-697` | 否（swap 必需） |

**B. Sync（`src/sync/remote.rs`，远程执行）**

| 功能 | 远程命令 | 位置 | 可降级 |
|---|---|---|---|
| 读取远端文件集（mirror/status 比对） | `find . -type f` | `remote.rs:47` | 否（mirror 必需；否则读不到真实树，但失败被 `\|\| true` 吞掉） |
| 扫描过期 scratch | `find . -type f -mmin +N \(...\) -print` | `remote.rs:151` | 是（`|| true` 忽略） |
| 采样哈希校验 | `sha256sum -- <file>` | `remote.rs:353` | 是（缺失降级为警告） |

**C. Tool / MCP（`src/tool/executor.rs`，远程执行）**

| 工具 | 远程命令 | 位置 | 可降级 |
|---|---|---|---|
| `grep` | `grep -rn --include=<glob> -- <pat> <path>` | `executor.rs:168` / `executor.rs:500` | 否（无 SFTP 替代） |
| `glob` | `find <path> -name <pat>` | `executor.rs:178` / `executor.rs:521` | 否 |
| `list_dir --recursive` | `find <path> -mindepth 1` | `executor.rs:634` | 非递归时用 SFTP（无依赖） |
| `remove --recursive` | `rm -rf -- <path>` | `executor.rs:130` | 非递归时用 SFTP |
| `apply_patch` | `patch -pN --dry-run` / `patch -pN` + `rm -f` | `executor.rs:422-447` | 否（无内置替代） |
| `exec` | 用户任意命令 | — | 不由本工具决定 |

### 1.3 本地侧依赖（对照，`build_package` 在本地执行）

| 功能 | 本地命令 | 位置 | 缺失行为 |
|---|---|---|---|
| worktree 打包 | `tar -cf --exclude` | `bundle.rs:207` | 报错，提示 `Install it or disable this bundle format.`（`bundle.rs:271`） |
| ref 打包 | `git archive` | `bundle.rs:231` | 同上 |
| 计算 sha | `git rev-parse` | `bundle.rs:184` | 回退内容哈希 |
| 压缩 | `gzip` / `zstd` | `bundle.rs:247/254` | 同上（友好提示） |
| build info | `rustc --version` | `bundle.rs:304` | 降级为 `rustc unavailable` |

> 注意本地与远程的**不对称**：本地缺工具时有明确 `Install it ...` 提示；远程缺工具只有 stderr 透传（见 R-3）。

## 2. 现状处理方式

代码对「远程工具缺失」有四类处置，**并不统一**：

1. **显式探测 + 降级（仅 1 处）**：`tar.zst`。`probe_remote_zstd`（`bundle.rs:334`）探测远端 `zstd` + `tar --zstd`，不支持则 `effective_format` 回退 `tar.gz` 并打印 `[sync] remote tar has no zstd support, falling back to tar.gz`（`sync/modes.rs:79-87`、`bundle.rs:74-80`）。
2. **失败降级为警告（仅 1 处）**：`sha256sum` 缺失时打印一次警告并放行（`remote.rs:357-362`）。
3. **直接透传失败**：`tar -tf`、`tar -xf`、`find`（count）、`grep`、`find`（glob）、`patch` 经 `exec_checked`/`exec_capture`，非零退出即返回通用 `AppError`，内容为 `stdout + [stderr] + [exit code]`（`ssh.rs:472-481`）。
4. **静默忽略失败**：`cleanup_staging_scratch`、keepPackages 清理、`keep_prev` 删除用 `let _ = ...`（`bundle.rs:637/643/586/591`）；verify 的**字节数校验**用 `if let Ok(...)` 失败即跳过（`bundle.rs:742`）。

## 3. 合理性评估

### 3.1 合理之处

- **远程依赖被收窄**：能用 SFTP 的不走命令，读写/上下传/stat/非递归列目录零远程依赖。
- **`tar` 作为基线假设合理**：Linux 服务器几乎必带 GNU tar，与 rsync-over-ssh 假定远端有 rsync 同类。
- **`zstd` 探测回退 + `sha256sum` 降级**：能让最小化镜像跑通主流程，方向正确。
- **解压前归档安全校验**（绝对路径 / `..` / `-` 前缀拒绝，`bundle.rs:764`）到位。

### 3.2 问题与取证

**R-1（P1）overlay 解压失败不可回滚，弱校验掩盖污染**

- `overlay` 脚本是 `set -e; mkdir -p root; tar -xf pkg -C root`（`bundle.rs:646-653`）。若 `tar` 中途失败（磁盘满、权限、不支持某特性），已解压文件已覆盖进**真实目录**，overlay 无 `prev` 快照、**无回滚**。
- overlay 的验证 `exact=false`（`bundle.rs:512`），count 只要求 `>= expected`（`bundle.rs:724-735`）、size 仅在 `swap && preserve.is_empty()` 才做（`bundle.rs:737`）。新旧文件混合后 count 仍可能达标，**污染无法被发现**。
- 对比：`swap` 解压失败时 root 尚未被动（`mv` 在最后，`bundle.rs:688-695`），且有 verify 失败回滚（`bundle.rs:526-537`）；而**默认策略恰是最不安全的 overlay**（`BundleOptions::default().strategy = "overlay"`，`bundle.rs:38`）。

**R-2（P1）GNU 专属用法被隐式假定**

- `stat -c %s`（`bundle.rs:739`）：BSD/macOS 为 `stat -f %z`。
- `xargs -r`（`bundle.rs:581`）：BSD `xargs` 无 `-r`。
- `tar --strip-components` / `tar --zstd` / `tar -xf` 自动识别压缩（`bundle.rs:648/663`）：busybox tar 不支持 `--zstd`，`--strip-components` 语义亦有差异。
- `grep -rn --include`（`executor.rs:168`）：busybox grep 常缺 `--include`/`-r`。
- 探测**只覆盖 `zstd`**（`bundle.rs:334`），其余一概未探测。

**R-3（P2）缺少远程工具无结构化错误码**

- `error.rs` 已有 `sync-lock-held`、`exec-channel-open-failed` 等结构化码（`error.rs:7-11`），但「工具缺失」没有对应码，只能从拼接的 stderr 文本猜测。
- 本地有 `Failed to run {tool}: ... Install it or disable this bundle format.`（`bundle.rs:271`），远程无对齐提示。
- 调用方 / MCP 无法区分「工具不存在」与「命令本身失败」，也无法给用户「请安装 X」的精准提示。

**R-4（P2）dry-run 不探测**

- `deploy` 在 dry-run 分支直接 `return`（`bundle.rs:405-424`），不做任何远程探测。`--dry-run` 会假报成功，真正运行才因缺 `tar`/`find` 失败，削弱 dry-run 的预检价值。

**R-5（P2）size 校验静默跳过污染 `verified`**

- `count+size` 模式下，size 分支 `if let Ok(output) = exec_checked(...)` 失败即跳过，但函数仍返回 `Ok(true)`（`bundle.rs:742-753`）。用户以为做了 count+size 双重校验，实际只做了 count，与 AGENTS.md `verified` 契约「只有真正执行并通过校验步骤才为 true」相悖。

**R-6（P3）依赖清单分散、文档不全**

- 依赖知识散落 `bundle.rs` / `sync/remote.rs` / `tool/executor.rs`，无集中能力探测层。
- `AGENTS.md:141` 仅一句「need `tar`, the per-format compressor, and a remote `find`」；`docs/user-guide/sync.md:61/74` 仅提 `sha256sum`/`zstd`。`stat`/`awk`/`xargs`/`ls`/`tail`/`cp`/`mv`/`grep`/`patch` 均未记录，用户无法据此判断目标机是否满足。

## 4. 加固修改方案

> 实施顺序建议：**R-3（预检与错误码，作为基础设施）→ R-5/R-4（复用预检结果）→ R-1（overlay 安全化）→ R-2（兼容替代）→ R-6（文档）**。

### R-3 集中式远程能力预检 + 结构化错误码

**新增错误码**（`src/error.rs`）：

```rust
pub const CODE_REMOTE_TOOL_MISSING: &str = "remote-tool-missing";
// 可选：如需脚本化区分，新增退出码（默认复用 EXIT_GENERIC 即可）
// pub const EXIT_REMOTE_TOOL: i32 = 5;
```

**新增探测模块**：建议 `src/probe.rs`（`main.rs` 加 `mod probe;`），避免 tool 反向依赖 bundle，也让 bundle/sync/tool 三处共用同一份能力真相。

```rust
#[derive(Debug, Clone, Default)]
pub struct RemoteCapabilities {
    pub tar: bool,
    pub tar_zstd: bool,            // tar 支持 --zstd 且 zstd 存在
    pub tar_strip_components: bool,
    pub find: bool,
    pub wc: bool,
    pub stat_gnu: bool,            // stat -c 可用
    pub awk: bool,
    pub grep: bool,
    pub patch: bool,
    pub sha256sum: bool,
    pub xargs_r: bool,
}

impl RemoteCapabilities {
    /// 一次性探测；任何单项探测失败按「不支持」处理（fail-closed）。
    pub async fn probe(
        session: &client::Handle<RusshClient>,
        connection: &Connection,
    ) -> Self { /* exec 见下，按行解析 key=1/key=0 */ }

    pub fn missing_required(&self, needs: &[Capability]) -> Vec<&'static str> { /* ... */ }
}
```

**探测脚本**（单次 exec，输出 `key=1|0`，`command -v` 与 `--help` 探测均为 POSIX/busybox 友好）：

```sh
{ for t in tar find wc awk grep patch sha256sum; do
    command -v "$t" >/dev/null 2>&1 && echo "$t=1" || echo "$t=0"; done
  tar --help 2>&1 | grep -q -- '--zstd'             && echo tar_zstd=1             || echo tar_zstd=0
  tar --help 2>&1 | grep -q -- '--strip-components' && echo tar_strip=1            || echo tar_strip=0
  stat --version 2>/dev/null | grep -q 'GNU coreutils' && echo stat_gnu=1          || echo stat_gnu=0
  (echo x | xargs -r true) 2>/dev/null             && echo xargs_r=1              || echo xargs_r=0
} 2>/dev/null
```

**缺失构造**（统一出口，替代本地/远程提示不一致）：

```rust
fn missing_tools_error(missing: &[&str]) -> AppError {
    AppError::coded(
        CODE_REMOTE_TOOL_MISSING,
        format!("remote host is missing required tools: {}", missing.join(", ")),
    )
    .with_detail("missing", serde_json::json!(missing))
    .with_detail("hint", "install GNU tar + coreutils/findutils (and matching compressor), \
                          or switch to an SFTP-only mode")
}
```

**按功能声明「必需 / 可选」**并接入预检：

| 入口 | 必需工具 | 可选（缺则降级） |
|---|---|---|
| `bundle_mode` / `deploy`（strip>0） | `tar`, `tar_strip_components`, `find`(count)/`wc`(count) | `tar_zstd`（否则回退 tar.gz）、`stat_gnu`+`awk`（size） |
| `incremental`/`artifact`（mirror / verify.sample） | `find` | `sha256sum`（降级警告） |
| `grep` / `glob` / `apply_patch` 工具 | `grep` / `find` / `patch` | — |

预检失败时返回 `missing_tools_error`，`json` 输出带 `missing` + `hint`，脚本可读 `error == "remote-tool-missing"`。

### R-1 overlay 安全化

**改 `build_overlay_script`（`bundle.rs:646-653`）为「先解压到临时目录，成功后合并」**，解压失败不污染真实目录：

```sh
set -e
mkdir -p {tmp}                         # {tmp} = staging/.ssh-wrapper-overlay.{sha}
tar -xf {pkg} -C {tmp} --strip-components={strip}
cp -a {tmp}/. {root}/                  # 合并语义：保留旧文件，覆盖同名新文件
rm -rf {tmp}
```

配合三处收尾：

1. **scratch 识别**：`sync/remote.rs:78-83` 的 `is_remote_scratch` 与 `bundle.rs:627-630` 的清理 `dir_expr` 增加 `.ssh-wrapper-overlay.*` 前缀，避免 crash 残留被当业务文件或在 mirror 时误删/漏清。
2. **overlay 校验加强**（`verify_remote`，`bundle.rs:699-754`）：overlay 不再用 `count >= expected` 弱校验，改为**对 `built.manifest.files` 逐项校验「远端存在且 size 匹配」**（可行 SFTP `metadata` 批量，见 R-2），缺失即报错并提示 `sync bundle` 重建，从而能发现解压失败导致的缺文件。
3. **行为变化**：overlay 从「原地解压」变为「临时目录解压后合并」，语义不变（仍保留旧文件/覆盖同名），但解压阶段失败零污染；合并阶段失败会明确报错（提示重试或改 swap）。需在 `docs/user-guide/sync.md` 的 `strategy` 说明中标注。

### R-2 GNU/BSD 兼容 + 客户端聚合替代

- **字节数校验去远程依赖（默认路径）**：改用客户端聚合——遍历 `built.manifest.files`，用 SFTP `metadata` 求和（或对 count+size 走 `find -printf '%s\n'` 的 GNU 快路径，探测到 `stat_gnu` 才用远程 `stat`/`awk`）。这样 BSD/macOS/busybox 也能正确做 size 校验。
- **`xargs -r` 去除**（`bundle.rs:580-585`）：keepPackages 裁剪改为 `ls -1t ... | tail -n +N` 后接 `xargs`（无输入时用 `find ... -delete` 或先判断非空），或探测 `xargs_r` 后择一。
- **`grep`/`glob` 工具**：文档声明需 GNU grep/findutils；探测到缺 `--include` 时给出明确 `remote-tool-missing`（而非静默空结果）。
- **文档声明基线环境**：目标端推荐 GNU coreutils + GNU tar + findutils + grep；busybox 环境仅保证 SFTP 模式与已探测降级分支。

### R-4 dry-run 预检

`deploy` 的 dry-run 分支（`bundle.rs:405`）在 `return` 前先执行 `RemoteCapabilities::probe`，把缺失工具写入 dry-run 输出（`eprintln!` 或 `BundleReport` 新增 `remoteToolsMissing: Vec<String>`），使 `--dry-run` 能真实反映「目标端缺 X，真正运行会失败」，而非一律假报成功。sync 的 `--dry-run` 同理。

### R-5 size 校验语义

`verify_remote` 的 size 分支（`bundle.rs:737-752`）不再 `if let Ok` 静默跳过：

- 若 profile 选择 `count+size` 而 size 命令不可用/解析失败 → 返回 `missing_tools_error(&["stat","awk"])`（结合 R-3 预检，正常情况下运行前即被拦截），**绝不**在未做 size 校验时返回 `verified=true`。
- 若采用 R-2 的客户端聚合路径，则 size 校验恒可用、不再有该降级分支。

### R-6 文档矩阵

1. `docs/user-guide/sync.md`：新增「远程环境要求」小节，含 §1.2/§1.3 的依赖矩阵（功能 × 命令 × 必需/可降级）；更新 `strategy`（overlay 临时目录解压）与 `verified` 语义。
2. `docs/user-guide/tools-mcp.md`：标注 `grep`/`glob`/`list_dir --recursive`/`apply_patch` 依赖远端 `grep`/`find`/`patch`。
3. `AGENTS.md` Bundle / Sync 段：把「need `tar`, the per-format compressor, and a remote `find`」扩写为完整清单 + 「远程工具缺失必须返回 `remote-tool-missing` 结构化错误，不得静默」的 invariant。

## 5. 验证计划

- **单元测试**：
  - `probe` 输出解析（各 `key=1/0` 组合）、`missing_required` 分级、`missing_tools_error` 的 code/detail。
  - `build_overlay_script` 生成含临时目录 + 合并 + 清理。
  - `validate_tar_entries` 回归（既有用例）。
  - manifest 逐项 size 校验的纯逻辑（给定远端 metadata 映射）。
- **降级/失败路径（本地模拟）**：用 `PATH` 裁剪或假 `tar`/`zstd` 脚本，验证：缺 `zstd` 回退 `tar.gz`；缺 `tar` 返回 `remote-tool-missing`；`count+size` 下缺 `stat`/`awk` 不再假报 `verified=true`。
- **环境矩阵**：GNU 环境（正常）与 busybox/Alpine 容器（SFTP 模式可用、命令类给出明确 `remote-tool-missing`）。
- **构建**：`cargo build`；`cargo test` 全绿；`Cargo.lock` 无新依赖（本方案不新增 crate）。

## 6. 后续项（不在本次）

| 项 | 原因 | 后续建议 |
|---|---|---|
| 远端能力结果的跨调用缓存 | 每次 sync/tool 都探测有额外往返 | 纳入 daemon 会话级缓存，配置变更失效 |
| mirror/verify 的 `find` 全树扫描开销 | 正确性优先 | 增量索引或批量 `stat`（与 R-2 客户端聚合合并考虑） |
| busybox tar 的 `--strip-components` 兼容 shim | 超出本次范围 | 用 `--strip` 后处理或解压后再移位替代 |
| MCP 侧对 `remote-tool-missing` 的结构化透出 | 依赖 MCP 错误映射层统一改造 | 单独专项 |

## 7. 代码位置索引

| 主题 | 位置 |
|---|---|
| 远程 exec 入口（默认 shell） | `src/ssh.rs:388`；错误拼接 `src/ssh.rs:472-481` |
| zstd 探测 / 格式回退 | `src/bundle.rs:334`、`src/bundle.rs:74-80`、`src/sync/modes.rs:79-87` |
| 本地打包依赖与提示 | `src/bundle.rs:206-283` |
| 解压脚本（overlay/swap） | `src/bundle.rs:646-653`、`src/bundle.rs:655-697` |
| 远程校验（find/wc/stat/awk） | `src/bundle.rs:699-754` |
| staging 清理 / keepPackages | `src/bundle.rs:620-644`、`src/bundle.rs:569-588` |
| sync 远程读取与采样哈希 | `src/sync/remote.rs:37-59`、`src/sync/remote.rs:143-164`、`src/sync/remote.rs:332-372` |
| 工具远程命令（grep/glob/patch/rm/list_dir） | `src/tool/executor.rs:130`、`:161-183`、`:422-447`、`:630-634` |
| 结构化错误码约定 | `src/error.rs:3-11` |
| 现有依赖文档 | `AGENTS.md:141`、`docs/user-guide/sync.md:61`、`:74` |
