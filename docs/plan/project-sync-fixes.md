# Project Sync — 问题清单与修改方案

针对 `c246811 add project sync`（v0.5.0）同步功能的代码审查结论。
本文档列出全部已识别问题、严重程度、修复方案与状态。

## 问题总览

| # | 问题 | 严重程度 | 状态 |
|---|------|----------|------|
| 1 | 清单写入非原子，mirror 模式存在误删风险 | 高 | 本次修复 |
| 2 | `verified` 字段语义失真 | 高 | 本次修复 |
| 3 | `ensure_remote_dirs` 静默吞掉错误 | 中 | 本次修复 |
| 4 | 删除文件后遗留空目录 | 中 | 本次修复 |
| 5 | 增量同步无事务性 | 低 | 文档化，行为可接受 |
| 6 | git 源与 manifest 基线的清单漂移 | 中 | 本次修复 |

---

## 问题 1：清单写入非原子，mirror 模式存在误删风险（高）

### 现状

- `write_remote_manifest`（src/sync.rs）通过 SFTP `CREATE | TRUNCATE | WRITE` 直接覆盖
  `.ssh-wrapper-sync.json`。若传输中断，远端留下**截断的损坏清单**。
- `read_remote_manifest` 对任何读取/解析失败都返回 `Ok(None)`（静默当作空清单）。
- 组合后果：清单损坏后，`incremental` + `delete=mirror` 的 diff 会把**整个远端树
  判定为待删除**，一旦用户带 `--allow-delete` 执行即全量误删。

### 修改方案

1. **原子写入**：先写 `{path}.tmp`，`shutdown` 落盘后对目标做 `remove`（忽略错误）+
   SFTP `rename`。rename 在同一目录内近似原子；最坏情况是旧清单被删除但新清单已
   完整写就，不会留下半截内容。
2. **损坏防护**：`read_remote_manifest` 改为先 `metadata` 判断存在性——
   - 不存在 → `Ok(None)`（合法的首次同步场景）；
   - 存在但解析失败 → 返回 `Err`，报"清单损坏"并提示修复方法（删除清单后重跑
     `incremental --all`），不再静默降级为空清单。
3. **mirror 基线保护**：`incremental` 在 `delete=mirror` 且远端无既有清单时直接报错，
   要求先完成一次基线同步，杜绝"空基线 → 全量删除"路径。

---

## 问题 2：`verified` 字段语义失真（高）

### 现状

- `incremental` 成功即硬编码 `verified: true`（src/sync.rs:709），未做任何校验。
- `artifact` 仅对**第一个文件**做 `test -e` 存在性检查（src/sync.rs:757-764），
  `verify.sample` 只打印 "future work" 提示。
- `--json` 消费方会误信 `verified: true`。

### 修改方案

1. **incremental / artifact 上传后逐文件 SFTP `metadata` 比对文件大小**（文件数通常
   可控，成本可接受）。任一文件缺失或大小不符 → 返回错误（而非静默 `verified:false`），
   `verified` 仅在全部比对通过后为 `true`。
2. `verify.mode` 语义落实：
   - `none` → 跳过校验，`verified: true`（表示"按配置无需校验"）；
   - `count` → 存在性检查（metadata 可获取即存在）；
   - `count+size`（默认）→ 存在性 + 大小比对。
3. dry-run 不产生变更，`verified: false` 且 summary 中如实反映。
4. `verify.sample` 维持提示（哈希抽样属 future work，见 design 文档 deferred 节）。

---

## 问题 3：`ensure_remote_dirs` 静默吞掉错误（中）

### 现状

`ensure_remote_dirs`（src/sync.rs:880-901）对每级 `create_dir` 均 `let _ =`。
SFTP `create_dir` 对已存在目录会返回失败，原实现为绕开这一点全部忽略——副作用是
**权限不足等真实错误也被吞掉**，后续上传失败时报错指向不存在的目录，排障困难。

### 修改方案

改为"先探测、后创建、失败上报"：

1. 逐级目录先 SFTP `metadata`：已存在 → 跳过；
2. 不存在 → `create_dir`；创建失败 → 再 `metadata` 复核一次（并发创建的容错）；
3. 仍不存在 → 收集错误，函数返回 `AppResult<()>`，调用点在**上传前**直接失败，
   错误信息包含具体目录与根因。

---

## 问题 4：删除文件后遗留空目录（中）

### 现状

`incremental` 的删除只调用 `remove_file`（src/sync.rs:678-687），长期使用后远端
目录树堆积大量空目录（`tracked`/`mirror` 模式尤甚）。

### 修改方案

删除文件后，收集所有被删文件的父目录（相对 `remoteRoot`），**按深度降序**逐个
尝试 SFTP `remove_dir`；非空（失败）则忽略并停止对该链的向上清理。
仅尝试空目录删除，不使用递归删除，因此不会误伤 `preserve` 路径或其他内容。

---

## 问题 5：增量同步无事务性（低 — 文档化）

### 现状

逐文件顺序 PUT，中途失败远端处于半新半旧状态；清单仅在全部成功后写入，
因此**失败后重跑即可自愈**（diff 会重新计算缺失文件），语义安全，但这一点
此前未在文档中明确。

### 处理

不引入事务/断点续传（复杂度高，属于 rsync 级 deferred 能力）。在本文档与
AGENTS.md 中明确语义：**同步失败后直接重跑 `incremental` 即可恢复一致**；
`post_commands` 仅在全部上传成功后执行，不会作用于半同步状态。

---

## 问题 6：git 源与 manifest 基线的清单漂移（中）

### 现状

git 模式下 change set 用 `git_changes` 计算，但同步后写入的清单却是
`scan_local` **全量扫描**（src/sync.rs:688-697）。当远端从未做过全量同步
（例如首次即 `incremental --since`）时，清单会声称全部文件已同步，
与远端实际内容漂移，后续 manifest 基线 diff 全部失真。

（过滤一致性本身无问题：`git_changes` 与 `scan_local` 共用 `PathFilter::keep`，
exclude 的目录剪枝语义经 segment 匹配保持一致。）

### 修改方案

写入清单的文件集合从"本地全量"收敛为"**远端真实拥有**"：

```
manifest.files = scan_local(root) 中 key ∈ (previous.keys ∪ puts) 的条目
```

即清单只声称"基线内 + 本次上传"的文件；从未同步过的文件不进入清单，
后续 diff/status 不会误报。

---

## 明确不做（deferred）

- rsync 式 delta 传输（>2 GiB 包场景）
- per-file SHA-256 抽样校验（`verify.sample` 仍为提示）
- 增量同步断点续传 / 并发上传
- 空目录清理的配置化开关（当前默认行为已足够保守）

## 修改文件清单

| 文件 | 变更 |
|------|------|
| src/sync.rs | 问题 1/2/3/4/6 全部代码修复 |
| AGENTS.md | 更新 sync verification gaps 与清单语义相关 gotchas |
| docs/plan/project-sync-fixes.md | 本文档（新增） |
