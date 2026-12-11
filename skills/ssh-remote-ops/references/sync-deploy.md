# Sync 同步与部署

`ssh-wrapper sync` 把本地项目树或构建产物集合按 profile 同步到远程根目录。
profile 存于 `<config 目录>/sync.json`（`--sync-config <path>` 覆盖），引用连接名，
不存凭据。sync 永远走独立连接，拒绝 `--no-cache`/`--cache-ttl`。

## 模式

| 模式 | 行为 |
|---|---|
| `bundle` | 本地打 tar 包 → 上传 → 远端解压部署 |
| `incremental` | 只传变更文件（git 变更集或远程 manifest 基线） |
| `artifact` | 传输 include 列表匹配的产物文件 |
| `status` | 打印本地树与远程 manifest 的差异，不做任何变更 |

`artifact` profile 只接受 `artifact` 和 `status` 两种模式。所有模式都要求 profile 名：

```bash
ssh-wrapper sync <profile> --mode <模式> [选项]
```

## 选项

| 选项 | 含义 |
|---|---|
| `--sync-config <path>` | profile 文件路径 |
| `--since <ref>` | incremental：取 `<ref>..HEAD` 的提交 |
| `--all` | incremental：同步整个 git 跟踪树 |
| `--ref <ref>` | bundle：导出指定 git ref（HEAD/分支/commit） |
| `--dry-run` | 只打印计划；不做任何远端变更、不更新历史 |
| `--if-changed` | incremental：无变更时退出 0、`changed=false`、不跑 post 命令（CI 友好） |
| `--allow-delete` | `delete: mirror` 必需 |
| `--yes` | 删除远端文件前不再提示 |
| `--keep-prev` | bundle swap：保留被替换的旧树 |
| `--break-lock` | 移除已存在/过期的远程 lease 后再运行 |
| `--json` | 输出机器可读摘要 |

`--json` 摘要含 mode/profile/counts/bytes/`dryRun`/`verified`/`changed` 及
`verification`/`package`/`diff`/`concurrency` 细节；`changed` 是"是否发生变更"的
机器可读标志。

## Profile schema

```json
{
  "version": 1,
  "profiles": {
    "<名字>": { "connection": "<连接名>", "kind": "code", "remoteRoot": "...", "...": "..." }
  }
}
```

| 字段 | 默认 | 说明 |
|---|---|---|
| `connection` | 必填 | 配置中的连接名 |
| `kind` | `code` | `code` 或 `artifact` |
| `localRoot` | — | code 必填（mode=status 除外） |
| `remoteRoot` | 必填 | 绝对或 `~/` 路径；不能为空或 `/` |
| `stagingDir` | remote root | 包上传的中转目录 |
| `include` | `[]` | artifact 白名单；code 的额外包含列表 |
| `exclude` | `[]` | 扫描与打包时跳过 |
| `preserve` | `[]` | swap 前从旧树复制的路径；永不删除 |
| `deny` | `[]` | 永远压过 include |
| `delete` | `none` | `none` / `tracked` / `mirror` |
| `source` | 自动 | `git` 或 `manifest`，按本地树自动识别 |
| `verify` | `{"mode":"count+size"}` | `none` / `count` / `count+size` |
| `lockTtlSecs` | `1800` | 远程 lease 生命周期 |
| `preCommands` / `postCommands` | `[]` | 真实同步（非 dry-run）前后在远端执行的命令 |

glob 语法支持 `*`、`**`、`?`；括号 `[...]`/`{...}` 与空模式在校验时直接报错，
不会静默失效。

## Bundle 选项

| 字段 | 默认 | 说明 |
|---|---|---|
| `format` | `tar.zst` | `tar` / `tar.gz` / `tar.zst`；远端无 zstd 自动回退 tar.gz |
| `nameTemplate` | `bundle-{sha}.tar.zst` | `{sha}` 替换为 commit 或内容哈希 |
| `strategy` | `overlay` | `overlay` 原地解压保留热缓存；`swap` 建新树后原子改名切换 |
| `stripComponents` | `1` | 传给 `tar --strip-components` |
| `buildInfo` | `true` | 部署树中写入 `BUILD_INFO.txt` |
| `gitRef` | 无 | 导出 git ref 而非工作树 |
| `keepPackages` | `2` | staging 目录中保留的包数 |

- `overlay` 保留既有文件（如构建缓存）；`swap` 是唯一原子切换方式。
- 工作树打包应用 tar excludes；ref 打包走 `git archive`，未跟踪产物不会进包。
- 解压前校验归档条目：绝对路径、`..`、`-` 前缀条目一律拒绝。
- 远端 PATH 需要 `tar`、对应压缩器与 `find`。

## 删除模式

| 模式 | 删除内容 |
|---|---|
| `none` | 不删（默认） |
| `tracked` | 仅 git 记录为已删除的文件 |
| `mirror` | 远端有而本地扫描没有的一切（减去 `preserve`）；能清掉旧 bundle 残留 |

`mirror` 读真实远端树，必须显式 `--allow-delete`；对已有文件但无 manifest 的远端
根首次运行会告警。本地排除但不在 `preserve` 的文件**会被删除**。删除后修剪空父目录。

## Manifest 与并发

- 远端根的 `.ssh-wrapper-sync.json` 记录已部署文件集（size/mtime 毫秒/可选 hash），
  驱动增量基线与 `status`；从扫描与打包中排除。写入原子化；manifest 损坏会报错
  并附重建提示，**绝不会静默变成空基线**。
- 变更模式持有本地 per-profile 锁 + 远程 lease；`status` 与 `--dry-run` 两者都不持有，
  任何时刻运行都安全。基线写入前复检远端 manifest 指纹，变更即中止。
- 第二个写入者退出码 `4` + 结构化错误（`sync-lock-held`、`sync-baseline-changed`…）。
  lease 在阶段边界与长循环中周期性刷新，`lockTtlSecs` 后过期；所有写入者时钟须同步。
- 不要让两个 profile 指向同一 staging 目录且同名包前缀（keepPackages 非 0 时，
  修剪会删掉对方上传的包）。
- incremental 没有远端快照，读者可能看到混合树；需要原子切换用 bundle swap。

## 故障恢复

- 同步中途失败：直接重跑 `incremental`，差异会重算补齐缺失部分。
- postCommands 只在全部上传与校验成功后运行。
- 疑似超时/卡住：先跑只读 `status`（或 `--dry-run`）诊断，不要盲目重试或
  立刻 `--break-lock`；确认 lease 确实过期/遗留后再用 `--break-lock`。
