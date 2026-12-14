# 部署说明

本目录存放 `ssh-wrapper` 的构建、安装与发布资产。与参考项目的服务端部署不同，
`ssh-wrapper` 是单二进制 CLI：连接池 daemon 按需自启动、无需 systemd 单元，
配置模板内嵌在二进制里（`ssh-wrapper init-config` 写入），因此安装脚本调用
二进制自身初始化配置，而不是手工拷贝模板。

## 文件清单

| 文件 | 作用 |
|---|---|
| `build.sh` | 构建 `ssh-wrapper` 到 `build/` |
| `install.sh` | 安装二进制到 `$BIN_DIR` 并运行 `init-config`（仓库/解包双模式） |
| `package.sh` | 组装发布包到 `dist/ssh-wrapper-<version>-<os>-<arch>.tar.gz` |
| `scripts/uninstall.sh` | 移除二进制，默认保留配置（`--purge` 连配置一起删） |

## 本地安装

```bash
# 用户级（默认 ~/.local/bin，无需 root；缺二进制时自动构建）
./deploy/install.sh

# 仅安装已有构建，不触发 cargo
./deploy/install.sh --no-build

# 系统级（需 root）
sudo ./deploy/install.sh --system

# 自定义位置 / 覆盖已有配置
./deploy/install.sh --bin-dir /opt/bin
./deploy/install.sh --force
```

安装后校验：`ssh-wrapper --version`。若 `~/.local/bin` 不在 `PATH`，脚本会提示补加。

## 发布包（下载后的安装方式）

```bash
# 组装发布包（含二进制、示例、LICENSE、install.sh、README.md）
./deploy/package.sh

# 产物：dist/ssh-wrapper-<version>-<os>-<arch>.tar.gz
tar xzf dist/ssh-wrapper-*.tar.gz
cd ssh-wrapper-*
./install.sh          # 解包目录内运行，自动进入免构建模式
```

发布包内的 `install.sh` 就是 `deploy/install.sh` 的拷贝：检测不到仓库布局时
直接使用包内二进制，不调用 cargo。

## 卸载

```bash
./deploy/scripts/uninstall.sh           # 保留 ~/.agent-ssh-cli
./deploy/scripts/uninstall.sh --purge   # 连配置、密钥、host keys 一起删
sudo ./deploy/scripts/uninstall.sh --system
```

## 路径约定

- 二进制：用户级 `~/.local/bin/ssh-wrapper`，系统级 `/usr/local/bin/ssh-wrapper`
- 配置：`~/.agent-ssh-cli/config.json`（`--config` 或 `AGENT_SSH_CONFIG` 可覆盖）
- 同目录：`secrets.json`、`secret.key`、`known_hosts.json`、`sync.json`、`locks/`

配置细节见 `docs/user-guide/config.md`，命令总览见 `docs/user-guide/README.md`。
