# 项目同步统一设计方案（本地 / 远程同一套代码）

> 版本：v0.5.0 计划
> 日期：2026-11-29
> 基线：main 分支 `fefc5cd`（v0.4.0）
> 输入材料：`KERNEL_REPO_SYNC_GUIDE.md`、`linkrs-devs-sync.md`、`sync_to_devs.sh`、
> `board-dvw-sync.md`、`ssh-deploy.md`

## 1. 结论摘要

1. **现有 ssh-wrapper 覆盖的是"连接 + 命令 + 文件传输原语"，不覆盖"项目级同步编排"。**
   `exec`/`upload`/`download`/`shell`/`forward` 足以手工拼出附件里的每一条命令，但附件真正的价值在
   排除清单、变更集选择、删除语义、校验口径、原子替换、构建信息这些"编排与护栏"，当前均缺失。
2. **需要统一实现，但只统一"同步编排层"，不统一领域命令。**
   建议新增 `sync` 子命令与项目级 `profile`，一等支持两种模式：
   - `bundle`：压缩包全量同步（普通项目首次 / 大改 / submodule 升级）；
   - `incremental`：以文件为单位的增量同步（日常小改）。
   
   `sysroot`、板端部署包等走 `artifact` 通道（只按清单传文件，不打包、不删除）。
3. **大型仓库（rk3588 内核等）不进入 `sync` 一等路径，继续用 `exec` 执行 patch 工作流。**
   `sync` 只提供 `exec` 与单文件 `upload` 原语，不封装 `format-patch` / `git am` / 远程批量编辑约束。
4. **附件脚本之间已经出现语义漂移**（`sync_to_devs.sh` 有删除集，`board-dvw-sync.md` 没有；
   linkrs 用 `tar.zst`，board 用 `git archive tar.gz`；有的做 md5 抽查，有的只看文件数），
   这是继续维护五份手写脚本会持续放大的成本，统一为 profile 驱动的实现收益明确。
5. 本方案同时识别出三个与"远程开放使用"直接相关的既有缺陷，需在实现阶段一并修复：
   - `shell_json_quote` 用 JSON 双引号拼接远程命令，`$()`/反引号在远端 shell 中会被展开（命令注入）；
   - `allowedLocalPaths` 只做非空校验，从未真正限制本地可上传路径；
   - 目录上传是"全量递归"，没有排除清单，会把 `target/`、`node_modules/`、`.git/` 一并推上远程。

## 2. 范围与术语

- **"远程开放的使用需要"**：本方案界定为"本地开发、远程同步与编译/部署"的远程开发场景，
  即附件所描述的一类工作流。若指"把远程端口开放到本地/公网"，属于 `forward -R/-D`，另案处理，不在此文。
- **同一套代码**：本地工作树与远程目标目录保持同一份源码，远程主要用于暖缓存编译、基准测试、
  板端调试或部署；远程不是独立演进的仓库（大仓库例外，见 §6.6）。
- **profile**：一个项目 + 一个远程目标的同步策略，包含模式、路径、排除/包含、删除、校验、预/后命令。
  profile 只引用连接名，不保存任何凭据。
- **bundle**：整棵工作树（或某个 git 基线）打成一个压缩包传输并解压。
- **incremental**：只传输变更文件，并可选地同步删除。
- **artifact**：按白名单传输的构建产物 / sysroot / 部署文件，不参与代码全量镜像。

## 3. 现状功能盘点

### 3.1 命令面

| 子命令 | 现状能力 | 关键实现 |
|---|---|---|
| `init-config` | 从 `example.config.json` 复制默认配置，已存在则报错 | `config.rs:160` |
| `list` | 输出 `name/host/port/username` JSON 数组 | `main.rs:310` |
| `exec` | 远程命令；`-d` 先 cd；`-t` 超时；`--pty`；`--command-file`；白/黑名单 | `main.rs:359`、`ssh.rs:330` |
| `upload` | 文件/目录 SFTP 上传；1 MiB 分块；`.part` 续传；3 次重试；大小校验后 rename | `transfer.rs:51` |
| `download` | 文件/目录 SFTP 下载；自动建本地父目录；无整体超时、无续传 | `transfer.rs:258` |
| `shell` | 交互式 shell；raw mode；SIGWINCH；退出码透传；仅 unix | `shell.rs:102` |
| `forward` | 本地 `-L` 转发，多规格并行，直连，Ctrl-C 退出 | `forward.rs:114` |
| `stop-daemon` | 停止对应配置的后台守护进程 | `daemon.rs:93` |
| `help` / `version` | 帮助与版本 | `main.rs:286` |

### 3.2 连接与安全

- 认证：密码、`passwordRef`（ChaCha20Poly1305 加密，`secrets.json` + `secret.key`）、私钥 + passphrase。
- 网络：SOCKS5（含用户名密码）、单级 `jumpHost`、keepalive 可配（默认 15s，已移除固定 30s inactivity）。
- 主机密钥：`known_hosts.json` TOFU，指纹不匹配拒绝连接；`--insecure-skip-host-key` 可绕过。
- 命令策略：`commandWhitelist` / `commandBlacklist` 为 regex，仅作用于 `exec`，不作用于 `shell`。
- 未落地：`allowedLocalPaths` 只校验非空，未在任何传输路径中执行（`config.rs:344`）。

> 注：帮助文本宣称 `sshls`/`sshx`/`sshupload`/`sshdownload` 为别名，但 `main.rs:266` 的 dispatch
> 未注册这些名字，别名实际不可用。属实现与文档不一致，建议在 v0.5.0 一并修正或删除宣称。

### 3.3 传输与并发

| 能力 | 现状 |
|---|---|
| 单文件上传 | ✅ 分块 + `.part` 续传 + 重试 + 大小校验 |
| 目录上传 | ✅ 递归；复用单 SFTP 会话；跳过 `.part`；**无排除清单** |
| 单文件下载 | ✅ 但有整体超时兜底（30s，`main.rs:490` 传入） |
| 目录下载 | ✅ 递归；**无排除、无续传** |
| 打包/解包 | ❌ |
| 批量删除 | ❌ |
| 变更集（git diff / --since） | ❌ |
| 文件级增量（hash/size 跳过） | ❌ |
| manifest / 校验清单 / BUILD_INFO | ❌ |
| rsync / 大包断点 | ❌ |
| 原子替换 / 回滚 | ❌ |
| 预/后命令编排 | ❌ |

## 4. 远程使用需求与覆盖度

### 4.1 五份材料的共性

| 共性要求 | 具体体现 |
|---|---|
| 单向推送，本地为源 | board 文档"仓库永远是源，板上永不改 src" |
| 排除构建产物与 VCS 元数据 | `target/`、`node_modules/`、`.git/`、`__pycache__`、日志、基准数据 |
| 首次/大改用压缩包，日常改动用文件 | linkrs、board、sync_to_devs 的共同选择 |
| 远端解压位置与 strip 规则固定 | `repo/`、`src/`、`--strip-components=1` |
| 校验"够用即可" | linkrs 用文件数/体积抽查（项目政策不用哈希）；board 用 md5 抽查 |
| 构建信息随包 | `BUILD_INFO.txt`（sha/date/rustc/status） |
| 保留远端数据与暖缓存 | linkrs `target/`、board `perf/streams` |
| 保护目录不被误删 | board 禁放输出到 `src/`；linkrs `graphdb-ben` 另传 |

### 4.2 五份材料的差异（需要 profile 参数化的点）

| 维度 | MTL (`sync_to_devs.sh`) | linkrs | board dvw | ZLM 部署 |
|---|---|---|---|---|
| 传输方式 | git 变更文件逐个 scp | `tar.zst` 全量 | `git archive tar.gz` 全量 | 按清单 scp 单文件/目录 |
| 变更源 | git（HEAD/staged/untracked/`--since`） | 整棵工作树 | 已提交 commit（不含在途改动） | 无（显式文件清单） |
| 删除同步 | ✅ 删除集 | ❌（文档指出会残留） | ❌（rm -rf 目标目录） | 覆盖 |
| 远端形态 | git 仓库（origin=gitlab） | 非 git 目录 | 非 git 目录 | 安装目录 |
| 排除清单 | 无（由 git 跟踪天然排除） | 有（详细） | git archive 天然排除 | 有（必传/禁传） |
| 校验 | 无 | 文件数 + 体积 | md5 抽查 | `file` + `ldd` + 关键库 |
| 特殊编排 | `--init-git`、远端 HEAD 对比 | submodule 快照、>2GB rsync | src/bin 职责分离、IGMP | systemd 安装、停服更新 |

### 4.3 覆盖度矩阵

| 需求 | 现有能力 | 覆盖度 | 结论 |
|---|---|---|---|
| MTL：git 变更文件逐个推送 | `upload` 单文件 | 部分 | 缺变更集、删除、`--since`、批量会话 |
| MTL：远端 git 初始化/HEAD 对比 | 无（可用 `exec` 手拼） | 部分 | 编排缺失 |
| linkrs：tar.zst 全量 + 排除清单 | 无 | 缺失 | 必须新增 bundle |
| linkrs：BUILD_INFO / 文件数抽查 | 无 | 缺失 | 新增 manifest |
| linkrs：>2GB rsync 续传 | 无 | 缺失 | 可选项，P3 |
| board：git archive 基线包 | 无（upload 目录会带工作树/构建物） | 部分 | 新增 `--ref` + git archive 语义 |
| board：保留 perf/streams、src/bin 分离 | 无策略 | 缺失 | profile `preserve` / `remoteRoot=src` |
| 部署：必传/禁传清单 | `upload` 逐文件 | 部分 | 新增 artifact profile + deny |
| 部署：停服→传输→启动编排 | 无 | 缺失 | `preCommands`/`postCommands` |
| 内核：patch 为真相源 | `exec` + `upload` 单文件 | 够用 | 保持命令，不纳入 sync |
| 安全：远程命令注入面 | `shell_json_quote` 双引号 | 有缺陷 | 实现阶段修复 |
| 安全：本地路径白名单 | 字段未生效 | 有缺陷 | 实现阶段修复 |
| 安全：远端路径越界/archive 穿越 | 未校验 | 缺失 | bundle/incremental 必须校验 |

**结论：现有能力覆盖约"传输原语"的 60%~70%，覆盖"项目同步编排"不足 20%，
无法直接替代附件脚本；需要新增一层薄的 `sync` 编排，而不是继续扩展 `upload` 的语义。**

## 5. 是否需要统一实现

### 5.1 判断

**需要统一。** 理由：

1. 五份材料描述的是同一件事的不同变体，差异可以收敛为少量 profile 参数（模式、变更源、
   排除/包含、删除、校验、保留、预/后命令）。
2. 手写脚本已出现语义漂移：MTL 有删除同步，linkrs 明确"覆盖解压不删除多余文件"，
   board 靠 `rm -rf` 规避残留。漂移会直接导致"编译到旧文件 / 删掉不该删的数据"。
3. 现有 `upload` 目录模式是全量递归且无排除清单，把它直接用于 linkrs/board 会把 `target/`
   和 `.git/` 推上远程，违反两份文档的硬性约定。
4. 统一后可以把"远端路径边界、删除保护、archive 穿越校验、远程命令转义"做成不可绕过的护栏，
   而不是依赖每份脚本作者自觉。

**但统一有明确边界**（见 §5.2），避免把工具做成"什么都管"的部署平台。

### 5.2 统一 / 不统一的边界

| 纳入 `sync` | 保持在命令层（`exec` / `upload`） |
|---|---|
| 普通项目的全量包与文件级增量 | rk3588 内核等大仓库的 patch/`git am` 工作流 |
| 排除/包含清单、删除语义、保留目录 | 远程 `sed`/`python3` 单文件编辑的纪律约束 |
| 包命名、BUILD_INFO、manifest、文件数/体积校验 | 板端 systemd 安装、`ldd` 校验、IGMP 等设备相关验证 |
| 远端解压与可选的原子替换/回滚 | 数据包（`graph500-27` 等）现场生成与 rsync 大包 |
| artifact 白名单传输与禁传清单 | 部署后的业务功能验证（推拉流、端口、日志） |
| 预/后命令的**声明式**编排（非自由脚本） | 任意 Shell 脚本的通用编排 |

大型仓库的结论：**本项目不实现 patch 封装**。`sync` 的 profile 对这类仓库可以只声明
`mode = "command"`（仅提供 pre/post 与路径变量），或者干脆不建 profile，直接用
`ssh-wrapper exec devs "..."` + `ssh-wrapper upload`。

### 5.3 方案对比

| 方案 | 优点 | 缺点 | 结论 |
|---|---|---|---|
| A. 维持五份脚本 | 零改造成本 | 漂移持续、护栏不一致、难以审计 | 否 |
| B. `sync` 薄编排 + profile（本方案） | 复用现有 SSH/SFTP/续传/加密/TOFU；差异参数化；护栏统一 | 需要新增约 1 个模块族与配置 | **推荐** |
| C. 引入 rsync/unison 作为唯一同步引擎 | 增量成熟 | 远端需装 rsync、Windows 支持差、无法复用现有 daemon/SFTP、排除与校验语义仍需自建 | 否（仅作大包可选后端） |

## 6. 统一设计方案

### 6.1 总体架构

```
                 ┌──────────────────────────────┐
                 │  sync profile (JSON)         │
                 │  连接名 / 本地根 / 远端根     │
                 │  模式 / 排除 / 删除 / 校验    │
                 └──────────────┬───────────────┘
                                │
        ┌───────────────────────┼────────────────────────┐
        │                       │                        │
   ┌────▼─────┐           ┌─────▼──────┐           ┌─────▼──────┐
   │  bundle  │           │ incremental│           │  artifact  │
   │ 全量压缩包│           │ 文件级增量 │           │ 白名单传输 │
   └────┬─────┘           └─────┬──────┘           └─────┬──────┘
        │                       │                        │
        └───────────┬───────────┴────────────┬───────────┘
                    │                        │
             ┌──────▼──────┐          ┌──────▼──────────┐
             │ 现有 SSH 层 │          │ 现有 SFTP/续传  │
             │ connect_russh│         │ upload_file_*   │
             └─────────────┘          └─────────────────┘
```

- 新增 `src/sync.rs`（profile 解析与编排）、`src/bundle.rs`（打包/解包/校验）、
  `src/manifest.rs`（清单与变更集）。
- **复用**：`config::load_config_for_connection`、`known_hosts::HostKeyContext`、
  `ssh::connect_russh`、`ssh::open_sftp_session`、`transfer::upload_file_with_sftp_async`、
  `daemon` 不参与（长任务、独占会话，与 `shell`/`forward` 一致）。
- **不做**：不把 `sync` 塞进 daemon 连接池；不让 `sync` 执行任意用户脚本（预/后命令是显式数组，
  逐条 `exec` 并受连接级命令策略约束）。

### 6.2 配置：独立文件，不破坏现有数组格式

现有 `config.json` 是连接数组，直接改成对象会破坏兼容。新增同目录 `sync.json`：

```json
{
  "version": 1,
  "profiles": {
    "linkrs": {
      "connection": "devs",
      "kind": "code",
      "defaultMode": "incremental",
      "localRoot": "/home/kkkqkx/code/linkrs",
      "remoteRoot": "/data/kkkqkx/linkrs/repo",
      "stagingDir": "/data/kkkqkx/linkrs",
      "include": ["Cargo.lock", "**/*.toml"],
      "exclude": ["target", ".git", "node_modules", "graphdb-ben",
                  "logs", "benches/results", "**/__pycache__"],
      "preserve": ["target", "data"],
      "delete": "tracked",
      "verify": { "mode": "count+size", "sample": 0 },
      "bundle": {
        "format": "tar.zst",
        "nameTemplate": "linkrs-src-{sha}.tar.zst",
        "strategy": "overlay",
        "stripComponents": 1,
        "buildInfo": true
      },
      "preCommands": [],
      "postCommands": []
    },
    "mtl": {
      "connection": "devs",
      "kind": "code",
      "defaultMode": "incremental",
      "localRoot": "/home/kkkqkx/code/mtl",
      "remoteRoot": "/data/kkkqkx/mtl",
      "delete": "tracked",
      "bundle": { "format": "tar.zst", "strategy": "overlay", "stripComponents": 1 }
    },
    "dvw": {
      "connection": "board",
      "kind": "code",
      "defaultMode": "bundle",
      "localRoot": "/home/kkkqkx/code/dvw",
      "remoteRoot": "/home/kkkqkx/code/dvw/src",
      "stagingDir": "/tmp",
      "bundle": {
        "format": "tar.gz",
        "strategy": "swap",
        "stripComponents": 1,
        "ref": "HEAD",
        "buildInfo": false
      }
    },
    "zlm": {
      "connection": "i568",
      "kind": "artifact",
      "remoteRoot": "/opt/zlmediakit",
      "include": ["MediaServer", "config.ini", "default.pem", "www/**",
                  "NotoSansSC-Regular.otf", "LICENSE.NotoSansSC.txt",
                  "systemd/**"],
      "deny": ["**/*.so", "**/libssl*", "**/libav*", "test_*"],
      "delete": "none",
      "verify": { "mode": "count" }
    }
  }
}
```

要点：

- profile 只引用 `connection`，凭据仍在 `config.json` / `secrets.json`。
- `include` 优先于 `exclude`（显式包含，例如 `Cargo.lock` 即使在默认忽略中也要进包）。
- `delete` 取值：`none`（只覆盖）、`tracked`（只删变更源记录的删除项）、`mirror`（删除远端多余，
  必须配合 `preserve`，默认关闭）。
- `bundle.strategy`：`overlay`（覆盖解压，保留包外文件，适合保留 `target/` 暖缓存）、
  `swap`（新树准备好后整体替换，适合 board 的 `src/`）。
- `bundle.ref`：`worktree`（含在途改动，linkrs 语义）、`HEAD`（只含已提交，board 语义）、
  或任意 commit/ref。
- 配置加载失败、profile 引用不存在的连接、`remoteRoot` 为空等均在执行前报错。

### 6.3 `sync bundle`（压缩包全量）

流程：

1. **解析与校验**：profile、连接、`localRoot` 存在；`remoteRoot` 不得为 `/`；目标路径只允许
   `[A-Za-z0-9._/-]`，且规范化后必须落在 `remoteRoot` 内。
2. **确定基线**：
   - `ref=worktree`：用工作树打包，`git rev-parse HEAD` + dirty 标记进 BUILD_INFO；
   - `ref=<commit>`：用 `git archive` 语义只导出该提交（board 场景），不带在途改动；
   - 非 git 项目：直接打包工作树，`sha` 取内容清单哈希。
3. **本地打包**：调用系统 `tar`（`Command::new` 参数数组，无 shell 注入），
   `--exclude` 由 profile 生成；格式 `tar.zst` / `tar.gz` / `tar`。权重：
   - 用外部 tar 而非新增 Rust `tar` 依赖：系统已有 GNU tar/zstd，Windows 用 `tar.exe`；
   - `Cargo.lock` 等关键文件通过 `include` 强制保留。
4. **生成 sidecar**：
   - `<pkg>.BUILD_INFO.txt`：sha、date、branch、dirty、工具链版本、`git status --short`、profile 名；
   - `<pkg>.manifest.json`：`version`、`profile`、`sha`、`generatedAt`、文件数、总字节、
     每文件 `{path,size,mode,mtime}`（`sha256` 可选，默认不生成以贴合项目政策）。
5. **上传**：SFTP 上传到 `stagingDir`，复用现有分块/续传；包超过 `bundle.rsyncThreshold`（默认 2 GiB）
   且 profile 显式允许时，降级为 rsync（可选后端）。
6. **远端解压**（`overlay`）：
   - 能力探测：`tar --zstd` 是否可用、`zstd` 是否存在；不可用时回退 `tar.gz` 并在本地重打；
   - **预扫描 archive**：`tar -tf` 检查绝对路径、`..`、指向根外的符号链接，命中即中止；
   - `mkdir -p remoteRoot`；`tar -xf pkg -C remoteRoot --strip-components=N`；
   - `preserve` 中的路径不参与删除（见 §6.5 的 prune）。
7. **远端解压**（`swap`）：
   - 解压到 `stagingDir/root.new.<sha>`；
   - 把 `preserve` 路径从旧树复制/移动到新树（board 场景 `preserve` 为空）；
   - 停止依赖该目录的进程由 `preCommands` 负责；
   - 旧树 → `root.prev.<ts>`，新树 → `remoteRoot`；失败保留旧树并回滚；
   - `--keep-prev` 控制是否保留上一版。
8. **校验**：
   - `count+size`：远端 `find | wc -l` 与 `du -sb` 对比 manifest；
   - `sample`：按 N 个文件抽样 `md5sum`/`sha256sum`；
   - `none`：跳过；
   - 不一致即失败，`swap` 回滚，`overlay` 报告差异但不删除已解压内容（便于人工判断）。
9. **清理**：删除超过 `keepPackages`（默认 2）的旧包与旧 BUILD_INFO；远端 `root.prev` 按保留策略处理。
10. **输出**：stderr 进度；`--json` 输出 `{ok, package, sha, files, bytes, verified}`。

`linkrs` 必须使用 `overlay` 而不是 `swap`：`repo/target` 是暖缓存，`swap` 会丢；
`dvw` 使用 `swap` 精确对应"重建 `src/`，保留同级 `perf/streams`"。

### 6.4 `sync incremental`（文件级增量）

1. **确定变更源**：
   - `source=git`（默认，profile 可覆盖）：
     ```
     git diff --name-only [--since <ref>..HEAD]
     git diff --name-only HEAD
     git diff --cached --name-only
     git ls-files --others --exclude-standard
     ```
     删除集：`--diff-filter=D`，与 `sync_to_devs.sh` 完全对齐。
   - `source=manifest`（非 git 远端 / 无 git 项目）：
     远端 `manifest.json` 记录上次同步的文件 `{size,mtime,sha256?}`；本地按 `exclude` 扫描后与清单比对，
     得到新增/修改/删除。
2. **过滤**：`include`/`exclude` 匹配；路径必须是相对路径、无 `..`、规范化后仍在 `localRoot` 内；
   本地不存在的删除项进入删除集。
3. **dry-run**：输出 `PUT <path>` / `DEL <path>`，与现有 `upload --dry-run` 语义一致。
4. **执行**：
   - 单连接 + 单 SFTP 会话（复用 `upload_file_with_sftp_async`），避免逐文件重连；
   - 新增目录 `mkdir -p`；文件走现有 `.part` 续传与 3 次重试；
   - 删除按 `delete.mode`：
     - `none`：不删；
     - `tracked`：只删变更源明确记录的删除项；
     - `mirror`：删除远端不在本地集合中的文件，**跳过 `preserve`**，且默认拒绝（需 `--allow-delete`）。
5. **manifest 更新**：全部成功后写远端 `.ssh-wrapper-sync.json`（路径、大小、时间、可选 hash、
   对应 git ref）；失败则保留旧清单，便于重跑幂等。
6. **收敛判断**：`--if-changed` 时，若变更集为空直接返回 0，适合 CI 挂钩。

映射：

- `mtl`：等价 `sync_to_devs.sh` 的默认 / `--all` / `--since <ref>` / `--dry-run`；
  `--init-git` 不作为 sync 内建，保持 `exec`（远端 git 初始化是领域操作）。
- `dvw` 单文件更新：等价"只更新单个脚本"，但保留 `bin/` 与 `src/` 职责分离的提醒（`postCommands`
  可声明重编/复制，默认不自动做）。

### 6.5 `sync artifact`（sysroot / 部署包）

- 只按 `include` 白名单选文件；`deny` 命中即报错（例如 `**/*.so`、`libssl*`），
  对应 `ssh-deploy.md` 的"严禁上传系统库"。
- 不打包、不生成 BUILD_INFO、不执行 `mirror` 删除；默认 `delete=none`。
- 支持 `preCommands`（停服）与 `postCommands`（`install-units.sh`、`systemctl restart`），
  但命令必须逐条显式声明，且受连接级 `commandWhitelist`/`commandBlacklist` 约束。
- 校验：文件数 / 关键文件存在（如 `NotoSansSC-Regular.otf`）；`ldd` 等设备验证仍由用户通过 `exec` 执行，
  因为强依赖板端固件。
- `sysroot` 属于 artifact 的特例：profile 指向 sysroot 目录，`include` 为头文件/`.pc`/库，
  `deny` 防止误传系统库；传输仍走现有 SFTP，不新增协议。

### 6.6 大型仓库 / patch 工作流（不纳入）

- `rk3588_5.1_XDP`、`rk3588bsp` 保持：`exec` 执行 `git format-patch` / `git am` / `git reset --hard`，
  `upload` 传 patch 文件。
- 不实现：base commit 记录、patch 编号排序、远程批量编辑禁止、`git diff` 生成 patch 的封装。
- 原因：这类仓库的真相源是 patch 而不是工作树镜像，和 `sync` 的"目录镜像"模型冲突；
  封装会把领域纪律变成工具承诺，反而难维护。
- 可选：提供 `profile.kind = "command"`，只做 `preCommands`/`postCommands` 与变量注入；
  默认不提供，避免用户误以为 `sync bundle` 可用于内核仓库。

### 6.7 CLI 设计

```
ssh-wrapper sync bundle      [global opts] [--ref <ref>] [--dry-run] [--json] <profile>
ssh-wrapper sync incremental [global opts] [--since <ref>] [--all] [--dry-run]
                             [--if-changed] [--allow-delete] [--json] <profile>
ssh-wrapper sync artifact    [global opts] [--dry-run] [--json] <profile>
ssh-wrapper sync status      [global opts] <profile>        # 显示远端 manifest 与本地差异
```

- 全局新增 `--sync-config <path>`（默认 `<config dir>/sync.json`）。
- 子命令解析沿用 `args.rs` 的手写解析器与 `take_option`/`take_positional` 约定。
- 帮助文本同步更新 `HELP_SSH_WRAPPER` 与新增 `HELP_SYNC_*`。
- 退出码：0 成功；1 校验/传输失败；2 配置错误（与现有统一为 1 也可，需在帮助中写明）。

### 6.8 清单与文件格式

远端清单 `.ssh-wrapper-sync.json`（放在 `remoteRoot`，bundle 与 incremental 共用）：

```json
{
  "version": 1,
  "profile": "linkrs",
  "sha": "a1b2c3d",
  "ref": "HEAD",
  "generatedAt": "2026-11-29T00:00:00Z",
  "mode": "incremental",
  "files": {
    "Cargo.toml": { "size": 1234, "mtime": 1764300000, "sha256": null },
    "src/main.rs": { "size": 5678, "mtime": 1764300000, "sha256": null }
  }
}
```

- 用 `BTreeMap`/有序输出，保证 diff 稳定。
- `sha256` 默认 `null`；`verify.mode = "sha256"` 时才填充。
- 清单本身不进入代码包，避免自引用；写入用临时文件 + rename（复用 `write_private_file` 思路）。
- 远端清单缺失时：`incremental` 回退为 `bundle` 提示（或 `--init` 建立基线），不静默全量覆盖。

### 6.9 安全设计

| 风险 | 现有 | 方案 |
|---|---|---|
| 远程命令注入（`$()`、反引号） | `shell_json_quote` 返回 JSON 双引号字符串，远端 `sh` 会展开 | 新增 `shell_single_quote()`：POSIX 单引号包裹并转义 `'`；`exec -d`、bundle/incremental 的远端命令统一使用 |
| 本地路径越界 | `allowedLocalPaths` 未生效 | 在 `upload`/`sync` 入口校验 `canonicalize(local) == allowed` 前缀；`sync` 用 `localRoot` 双重约束 |
| 远端路径越界 | SFTP 依赖服务端 | 路径字符集白名单 + 规范化后前缀必须为 `remoteRoot`；拒绝 `..`、绝对路径、`~` |
| archive 穿越 / 符号链接逃逸 | 无 | 解压前 `tar -tf` 预扫描；拒绝 `../`、绝对路径；`stripComponents` 后仍校验 |
| 误删远端数据 | `delete` 无 | `delete=none` 默认；`mirror` 需 `--allow-delete` + `preserve`；删除前打印清单并二次确认（非 TTY 用 `--yes`） |
| 部署误传系统库 | 文档约束，工具不拦 | `artifact.deny` 命中即失败 |
| 主机密钥 | TOFU | 复用；`sync` 不支持 `--insecure-skip-host-key` 的持久化绕过（仅单次） |
| 凭据泄露 | 加密 secrets | profile 不存凭据；日志/JSON 输出不包含密码、passphrase |

### 6.10 失败恢复与校验

- bundle `overlay`：解压失败可能留下半棵树；通过 `verify` 发现，提示重跑（幂等：包可重下、覆盖解压）。
  可选 `--clean-staging` 清理。
- bundle `swap`：新树完整 + 校验通过后才切换；失败保留旧树，`root.new.*` 留作排查。
- incremental：逐文件 `.part` 原子落位；删除在 PUT 成功之后执行（先增后删，降低"删了又传失败"风险）；
  manifest 最后写。
- 断点：单文件复用现有续传；整包中断重启后按 `sha` 命名复用已传部分（SFTP `.part`）。
- 日志：`stagingDir/ssh-wrapper-sync-<profile>-<ts>.log`，含命令、文件数、字节数、校验结果；
  不记录凭据。

### 6.11 对现有模块的改动清单

| 文件 | 改动 |
|---|---|
| `src/sync.rs`（新） | profile 解析、模式分派、预/后命令、结果输出 |
| `src/bundle.rs`（新） | tar 打包/解包、能力探测、archive 预扫描、swap/overlay、校验 |
| `src/manifest.rs`（新） | manifest 读写、git 变更集、文件扫描与 diff |
| `src/args.rs` | `--sync-config` 与 sync 子命令解析（复用现有 helper） |
| `src/config.rs` | 新增 `SyncProfile` 结构（或独立在 `sync.rs`）；`allowedLocalPaths` 校验落地 |
| `src/utils.rs` | `shell_single_quote`、路径边界校验、字节格式化 |
| `src/main.rs` | `sync` 分派、帮助文本、别名修正（`sshls`/`sshx` 等） |
| `src/transfer.rs` | 暴露单文件上传的"会话复用"入口；可选 hash 跳过 |
| `AGENTS.md` | 新增 `sync` 架构与约束；更新模块表 |
| `docs/plan/` | 本文；更新 `ssh-enhancement-plan.md` 的后续阶段说明 |

不改：`ssh.rs` 的连接/认证、`known_hosts.rs`、`daemon.rs`（sync 不走 daemon）、`shell.rs`、`forward.rs`。

## 7. 实施计划

| 阶段 | 内容 | 交付 | 验收 |
|---|---|---|---|
| S0 | 安全修复与别名一致性 | `shell_single_quote`、`allowedLocalPaths` 生效、别名 dispatch | 单测：`$(...)` 不被执行；越界路径拒绝；`sshx` 可用 |
| S1 | profile + manifest + `incremental`（git/manifest） | `sync.rs`、`manifest.rs`、`sync status` | 在 MTL 等价物上 dry-run 与真实同步一致；删除集正确；`--since` 正确 |
| S2 | `bundle` overlay + 校验 + BUILD_INFO | `bundle.rs` | linkrs 等价物：包内无 `target/`、文件数/体积一致、`Cargo.lock` 在包内 |
| S3 | `bundle` swap + preserve | `bundle.rs` | board 等价物：只含 `HEAD`、`perf/streams` 不被动、失败可回滚 |
| S4 | `artifact` + deny | `sync.rs` | ZLM 清单：`libmk_api.so` 被拒绝，字体/许可证必传 |
| S5 | 可选 rsync 大包、并发上传、Windows `tar.exe` | `bundle.rs`/`transfer.rs` | >2 GiB 断点续传；Windows 打包 |
| 不做 | patch/`git am`、`-R/-D`、远程自由脚本编排 | — | — |

每个阶段：`cargo test` + 目标场景 dry-run；S1/S2 完成后做一次真实"本地改文件 → 同步 → 远端编译"闭环。

## 8. 风险与兼容

1. **配置兼容**：现有 `config.json` 数组格式不变；`sync.json` 为新增可选文件，不配置时 `sync` 报错并提示。
2. **行为差异**：`upload` 的目录模式仍是全量递归，不做语义变更；`sync` 是新命令，避免破坏现有调用方。
3. **远端 tar 能力**：Buildroot 的 BusyBox tar 可能不支持 `--zstd`；通过能力探测回退 `tar.gz`，
   且文档明确"远端需具备 tar"。
4. **`swap` 丢构建缓存**：文档与帮助必须标明；linkrs 用 `overlay`，board 用 `swap` 是刻意选择。
5. **删除风险**：`mirror` 默认关闭且需 `--allow-delete` + `preserve`；CI 中建议只用 `tracked`。
6. **符号链接/权限**：tar 保留 mode；SFTP 增量不保留 mode（现有行为），需要可执行位时用 `postCommands chmod`
   或改用 bundle。此限制需写入帮助。
7. **Windows**：`shell` 仍仅 unix；`sync` 的打包依赖 `tar.exe`（Win10+）；SFTP 增量可用。
8. **daemon 边界**：`sync` 不走连接池，避免长任务被 TTL/请求超时影响；与 `shell`/`forward` 的既有约定一致。

## 9. 附录：附件场景到 profile 的映射

| 附件 | profile `kind` | 默认模式 | 关键参数 | 结论 |
|---|---|---|---|---|
| `sync_to_devs.sh`（MTL） | code | incremental | `delete=tracked`、`--since`、`source=git` | 可完全替代；`--init-git` 留 `exec` |
| `linkrs-devs-sync.md` | code | incremental（日常）/ bundle（首次、submodule 升级） | 排除清单、`overlay`、`buildInfo=true`、`verify=count+size` | 可替代；>2GB 走可选 rsync |
| `board-dvw-sync.md` | code | bundle | `ref=HEAD`、`strategy=swap`、`remoteRoot=.../src` | 可替代；`perf/streams` 在同级不受影响 |
| `ssh-deploy.md`（ZLM） | artifact | artifact | `include` 清单、`deny` 系统库、`pre/postCommands` | 传输与护栏可替代；`ldd`/`file` 验证留 `exec` |
| `KERNEL_REPO_SYNC_GUIDE.md` | — | 不建 profile | `exec` + `upload` | 保持命令，不纳入 sync |

### 关键判断

- **普通项目**：`bundle` 负责"首次/大改/结构变更"，`incremental` 负责"日常小改"；
  两者共用 manifest，避免"全量覆盖不删旧文件"和"增量漏文件"两类经典问题。
- **sysroot / 部署**：走 `artifact`，核心价值是"禁传清单"与"预/后命令"，而不是打包。
- **大型仓库**：不统一，继续命令；这既是技术边界，也是避免工具过度承诺的产品边界。

## 10. 实现状态（v0.5.0，2026-11-29）

### 已落地

| 阶段 | 内容 | 文件 |
|---|---|---|
| S0 | 远程命令单引号转义、`allowedLocalPaths` 生效、别名注册 | `utils.rs`、`config.rs`、`main.rs`、`daemon.rs`、`shell.rs` |
| S1 | profile 配置、manifest、git/清单变更集、`incremental`、`status` | 新增 `sync.rs`、`manifest.rs` |
| S2 | bundle overlay、tar 打包、BUILD_INFO、归档预扫描、文件数/体积校验 | 新增 `bundle.rs` |
| S3 | bundle swap、`preserve`、失败回滚、`--keep-prev` | `bundle.rs` |
| S4 | artifact 白名单、`deny` 禁传、预/后命令 | `sync.rs` |

新增命令：

```bash
ssh-wrapper sync bundle      [--ref <ref>] [--dry-run] [--json] <profile>
ssh-wrapper sync incremental [--since <ref>] [--all] [--dry-run] [--if-changed] <profile>
ssh-wrapper sync artifact    [--dry-run] [--json] <profile>
ssh-wrapper sync status      [--json] <profile>
```

示例 profile 见仓库根 `example.sync.json`。

### 已完成的验证

- `cargo test`：40 个单元测试通过（含路径越界、glob、清单 diff、tar 排除、profile 默认值、`allowedLocalPaths`）。
- 本地 `sshd` 端到端：
  - `bundle` overlay：`target/` 未进包，远端文件数/体积与清单一致，BUILD_INFO 与 manifest 落盘；
  - `incremental`：未提交修改 + 新增 + 删除，正确产生 `PUT/DEL`，远端删除生效；
  - `status`：增量后输出空 diff；
  - `bundle` swap + `preserve`：旧 `keep/` 数据保留，新树替换成功；
  - `artifact`：只上传白名单文件，`*.so` 未进入；
  - `deny`：`lib/bad.so` 被拒绝；
  - `allowedLocalPaths`：`/etc/hostname` 被拒绝；
  - 命令注入：`-d '$(touch /tmp/pwned)'` 未执行（单引号转义生效）。

### 与第 6 节设计的差异

1. `defaultMode` 未参与分发：CLI 必须显式指定 `bundle`/`incremental`/`artifact`/`status`；字段被 serde 忽略，保持配置向后兼容。
2. 未实现 S5：`rsync` 大包、并发上传、Windows `tar.exe` 专项验证。>2 GiB 包目前仍走 SFTP 分块与续传。
3. `verify.sample` 仅打印提示，逐文件抽样哈希未实现；`verify.mode` 支持 `none`/`count`/`count+size`。
4. `swap` + `preserve` 时，post-check 使用 `count >= expected` 且跳过体积校验（`preserve` 会引入清单外文件）。
5. `bundle --ref` 使用 `git archive`，不应用 `exclude` 清单；tracked 文件本身已不含构建产物，符合 board 的"以提交为基线"语义。
6. 非 git 项目的 bundle `sha` 取 tar 内容哈希（12 位），而非固定 `nogit`。
7. manifest 默认不写 `sha256`（贴合"不同步校验和"的项目政策），需要时可在 `update-manifest` 中开启（未实现）。

### 后续（S5，可选）

- `rsync --partial --append-verify` 作为 >2 GiB 包的可选后端；
- 单会话并发上传（N workers）；
- Windows `tar.exe` 打包与路径分隔符测试；
- `verify.mode = sha256/sample` 的抽样哈希；
- `sync update-manifest` 与 `sync prune` 独立子命令。