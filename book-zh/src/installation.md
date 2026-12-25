# 安装与部署

> **Octos 2.x** — 本文说明适用于 [release/v2](https://github.com/octos-org/octos/tree/release/v2)。使用 3.0 请参阅[安装与迁移说明](https://github.com/octos-org/octos/blob/main/README-zh.md)。

## 前置条件

| 条件 | 版本 | 备注 |
|------|------|------|
| Rust | 1.85.0+ | 通过 [rustup.rs](https://rustup.rs) 安装 |
| macOS | 13+ | Apple Silicon 或 Intel |
| Linux | glibc 2.31+ | Ubuntu 20.04+、Debian 11+、Fedora 34+ |
| Windows | 10/11 | 原生编译或 WSL2 |

你还需要至少一个受支持的 LLM 供应商的 API 密钥。

### 可选依赖

| 依赖 | 用途 | 安装方式 |
|------|------|----------|
| Node.js | PPTX 创建技能 | `brew install node` / `apt install nodejs` |
| ffmpeg | 媒体/视频技能 | `brew install ffmpeg` / `apt install ffmpeg` |
| Chrome/Chromium | 浏览器自动化工具 | `brew install --cask chromium` |
| LibreOffice | Office 文档转换 | `brew install --cask libreoffice` |
| Poppler | PDF 渲染（`pdftoppm`） | `brew install poppler` / `apt install poppler-utils` |

## 预编译发行资产

最快的安装路径是已发布的 bundle——无需克隆仓库、Rust 或 Node.js。发行版提供
`install.sh`、各平台 `octos-bundle-<target>` 压缩包（Linux x86-64/ARM64、macOS
ARM64、Windows x86-64）、每个压缩包对应的 `.sha256` 校验文件，以及
`octos-doctor.sh`。

```bash
# 安装 v2.1.0 预览 bundle 并注册后台服务：
curl -fsSL https://github.com/octos-org/octos/releases/download/v2.1.0-rc.1/install.sh | bash -s -- --version v2.1.0-rc.1

# 用 --version 固定到某个发行版（默认 latest）：
curl -fsSL https://github.com/octos-org/octos/releases/download/v2.1.0-rc.1/install.sh \
  | bash -s -- --version v2.1.0-rc.1 --prefix ~/.octos/bin --port 8080
```

脚本依次执行：下载 `octos-bundle-<target>` 及其 `.sha256` 校验文件、按校验文件
验证压缩包、解压到 `~/.octos/bin`（可用 `--prefix` 覆盖）、写入配置并注册服务。

**sudo 边界：** 二进制安装全部在你的主目录内完成，但服务注册（Linux 的
`octos-serve` systemd 单元、macOS 的 `io.octos.serve` LaunchDaemon）需要
`sudo systemctl` / `sudo launchctl`。没有 sudo 的机器请跳过服务直接运行——
校验文件随每个 bundle 一起发布：

```bash
set -e   # 任一下载或校验失败即停止
TAG=v2.1.0-rc.1
TARGET=x86_64-unknown-linux-gnu   # 平台目标见发行页
curl -fSLO "https://github.com/octos-org/octos/releases/download/${TAG}/octos-bundle-${TARGET}.tar.gz"
curl -fSLO "https://github.com/octos-org/octos/releases/download/${TAG}/octos-bundle-${TARGET}.tar.gz.sha256"
sha256sum -c "octos-bundle-${TARGET}.tar.gz.sha256"
mkdir -p ~/.octos/bin
tar xzf "octos-bundle-${TARGET}.tar.gz" -C ~/.octos/bin
~/.octos/bin/octos serve --port 8080   # 管理仪表板 http://127.0.0.1:8080/admin/
```

`install.sh --uninstall` 移除服务与二进制；`install.sh --doctor` 检查安装与服务健康。
升级就是用新 bundle 替换二进制——精确的替换/回滚命令和 v2.1.0 Chat 工作区布局约束见
[升级到 Octos v2.1.0](https://github.com/octos-org/octos/blob/release/v2/docs/UPGRADE-v2.1.0.md)。

## 从源码编译

```bash
git clone --branch release/v2 https://github.com/octos-org/octos
cd octos

# 推荐：规范特性集。
# 包含 REST API + 仪表板（`octos serve`）以及常用的消息渠道适配器——
# 这是 CI 所构建的集合。（发布工作流使用相近的集合；确切的发布特性
# 请查看 .github/workflows。）如需其他渠道（email、matrix），
# 从下方列表按需添加。
cargo install --path crates/octos-cli \
    --features "api,telegram,discord,feishu,wecom,wecom-bot,audio_mp3"

# 最小：仅 CLI + chat + gateway（仅 CLI 渠道）。
# 该二进制不含 `octos serve`（是 api 特性注册了该子命令），
# 也不编译任何消息渠道适配器。
cargo install --path crates/octos-cli

# 按需裁剪特性列表。可用的渠道特性：
#   telegram、discord、feishu、email、wecom、wecom-bot、matrix
# `octos serve` 必需：api
# 其他特性：git（gitoxide）、ast（tree-sitter）、
#   audio_mp3（用于音频工作区契约校验的 MP3 解码）
# 注意：浏览器工具（通过 CDP 的无头 Chrome）始终编译在内——没有 `browser` 特性。
cargo install --path crates/octos-cli --features "api,telegram"

# 验证安装
octos --version
```

## 部署脚本

使用部署脚本可以简化安装流程：

```bash
# 最小安装（仅 CLI + 对话）
./scripts/local-tenant-deploy.sh --minimal

# 完整安装（所有渠道 + 仪表板 + 应用技能）
./scripts/local-tenant-deploy.sh --full

# 自定义渠道
./scripts/local-tenant-deploy.sh --channels telegram,discord,api
```

<a id="node-name-guidelines"></a>
### 节点名称说明

在云端注册和托管租户安装场景下，节点名称会同时作为租户 ID 和公网子域名的一部分，例如 `alice.your-cloud.example`。

- 长度为 1 到 64 个字符。
- 仅允许小写字母、数字和连字符。
- 名称不能以连字符开头或结尾。
- 建议选择稳定、容易记住的名称，因为重装、支持和排障时通常会继续使用同一个节点名称。
- 如果你希望保留同一个公网地址，尽量不要使用只适合当前临时状态的一次性名称。

## 各平台安装指南

### NixOS

如果你使用 Nix，Octos 提供了包含软件包、开发环境以及 NixOS / nix-darwin 模块的 Flake。详见 [Nix](nix.md) 页面。

### macOS

```bash
# 1. 安装 Rust
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source "$HOME/.cargo/env"

# 2. 安装可选依赖
brew install node ffmpeg poppler
brew install --cask libreoffice

# 3. 克隆并部署
git clone --branch release/v2 https://github.com/octos-org/octos.git
cd octos
./scripts/local-tenant-deploy.sh --full

# 4. 设置 API 密钥并运行
export ANTHROPIC_API_KEY=sk-ant-...
octos chat
```

**后台服务（launchd 系统守护进程）：**

部署脚本会创建 `/Library/LaunchDaemons/io.octos.serve.plist`。

```bash
# 启动服务（需要 sudo）
sudo launchctl load /Library/LaunchDaemons/io.octos.serve.plist

# 停止服务
sudo launchctl unload /Library/LaunchDaemons/io.octos.serve.plist

# 查看状态
sudo launchctl print system/io.octos.serve

# 查看日志
tail -f ~/.octos/serve.log
```

### Linux (Ubuntu/Debian)

```bash
# 1. 安装系统依赖
sudo apt update
sudo apt install -y build-essential pkg-config libssl-dev

# 2. 安装 Rust
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source "$HOME/.cargo/env"

# 3. 安装可选依赖
sudo apt install -y nodejs npm ffmpeg poppler-utils

# 4. 克隆并部署
git clone --branch release/v2 https://github.com/octos-org/octos.git
cd octos
./scripts/local-tenant-deploy.sh --full

# 5. 设置 API 密钥并运行
export ANTHROPIC_API_KEY=sk-ant-...
octos chat
```

**后台服务（systemd 系统单元）：**

部署脚本会创建 `/etc/systemd/system/octos-serve.service`。

```bash
# 启动服务
sudo systemctl start octos-serve

# 开机自启
sudo systemctl enable octos-serve

# 查看状态
sudo systemctl status octos-serve

# 查看日志
sudo journalctl -u octos-serve -f

# 停止服务
sudo systemctl stop octos-serve
```

### Linux (Fedora/RHEL)

```bash
# 安装系统依赖
sudo dnf install -y gcc pkg-config openssl-devel

# 然后按照上方 Ubuntu 的步骤从第 2 步开始操作
```

### Windows（原生）

Octos 支持在 Windows 上原生编译和运行。Shell 命令通过 `cmd /C` 执行。

```powershell
# 1. 安装 Rust（从 https://rustup.rs 下载 rustup-init.exe）
rustup-init.exe

# 2. 克隆并使用规范特性集编译
#    （若只想要 `octos chat` 可省略特性；`octos serve` 需要 api 特性）
git clone --branch release/v2 https://github.com/octos-org/octos.git
cd octos
cargo install --path crates/octos-cli `
    --features "api,telegram,discord,feishu,wecom,wecom-bot,audio_mp3"

# 3. 设置 API 密钥并运行
$env:ANTHROPIC_API_KEY = "sk-ant-..."
octos chat
```

**Windows 注意事项：**

- Windows 上沙箱功能不可用（没有 bubblewrap/sandbox-exec 的等效工具）；Shell 命令在无隔离环境下运行。如果安装了 Docker Desktop，Docker 沙箱模式仍然可用。
- API 密钥通过 Windows 凭据管理器存储。
- 进程管理使用 `taskkill` 进行清理。

### Windows (WSL2)

也可以使用 WSL2 获得 Linux 环境：

```powershell
# 1. 安装 WSL2（以管理员身份运行 PowerShell）
wsl --install -d Ubuntu

# 2. 打开 Ubuntu 终端，然后按照上方 Linux (Ubuntu) 的步骤操作
```

在 WSL2 中运行 `octos serve` 时，可以通过 Windows 浏览器访问 `http://localhost:50080`（WSL2 自动转发端口）。

## Docker

```bash
docker compose --profile gateway up -d
```

## 部署脚本参考

```
./scripts/local-tenant-deploy.sh [OPTIONS]

Options:
  --minimal          仅 CLI + 对话（不含渠道和仪表板）
  --full             所有渠道 + 仪表板 + 应用技能
  --channels LIST    逗号分隔的渠道列表：telegram,discord,feishu,email,wecom
  --no-skills        跳过编译应用技能
  --no-service       跳过 launchd/systemd 服务配置
  --uninstall        移除二进制文件和服务文件
  --debug            以 debug 模式编译（编译更快，二进制更大）
  --prefix DIR       安装路径前缀（默认：~/.cargo/bin）
  --no-tunnel        即使在 --full 模式下也跳过 frpc 隧道配置
  --tenant-name NAME 租户子域名（例如 "alice"）
  --frps-token TOKEN frps 认证令牌
  --frps-server ADDR frps 中继服务器地址（隧道必需，无默认值；也可设置 FRPS_SERVER，
                     例如 frps.example.com。未设置时跳过隧道配置）
  --ssh-port PORT    SSH 隧道远端端口（默认：6001）
  --domain DOMAIN    隧道域名（默认：octos-cloud.org）
  --auth-token TOKEN 仪表板认证令牌（默认：自动生成）
```

在 Windows 原生环境中，请使用 `.\scripts\install.ps1`（PowerShell）。

**脚本执行流程：**

1. 检查前置条件（Rust、平台依赖）
2. 使用所选特性编译 `octos` 二进制文件
3. 编译应用技能二进制文件（除非指定了 `--no-skills`）
4. 在 macOS 上对二进制文件进行签名（ad-hoc codesign）
5. 创建运行时数据目录，并写入 `~/.octos/config.json`，其中 `mode` 为 `"local"` 或 `"tenant"`
6. 在启用 dashboard/API 功能时创建后台服务
7. 在租户部署场景下可选配置 `frpc` 隧道

**卸载：**

```bash
./scripts/local-tenant-deploy.sh --uninstall
# 数据目录（~/.octos）不会被移除。如需删除请手动执行：
rm -rf ~/.octos
```

## 安装后验证

### 设置 API 密钥

至少设置一个 LLM 供应商的密钥：

```bash
# 添加到 ~/.bashrc、~/.zshrc 或 ~/.profile
export ANTHROPIC_API_KEY=sk-ant-...
# 或
export OPENAI_API_KEY=sk-...
# 或使用 OAuth 登录
octos auth login --provider openai
```

### 验证

```bash
octos --version              # 检查二进制文件
octos status                 # 检查配置和 API 密钥
octos chat --message "Hello" # 快速测试
```

## 升级

```bash
cd octos
git pull origin main
./scripts/local-tenant-deploy.sh --full   # 重新编译并安装

# 如果以服务方式运行，需要重启：
# macOS：
sudo launchctl unload /Library/LaunchDaemons/io.octos.serve.plist
sudo launchctl load /Library/LaunchDaemons/io.octos.serve.plist
# Linux：
sudo systemctl restart octos-serve
```

## 常见问题

| 问题 | 解决方案 |
|------|----------|
| `octos: command not found` | 将 `~/.cargo/bin` 加入 PATH：`export PATH="$HOME/.cargo/bin:$PATH"` |
| Linux 上编译失败 | 安装 `build-essential pkg-config libssl-dev` |
| macOS 代码签名警告 | 执行：`codesign -s - ~/.cargo/bin/octos` |
| 无法访问仪表板 | 检查端口：`octos serve --port 50080`，打开 `http://localhost:50080` |
| WSL2 端口未转发 | 重启 WSL：`wsl --shutdown`，然后重新打开终端 |
| 服务无法启动 | 检查日志：`tail -f ~/.octos/serve.log` 或 `journalctl --user -u octos-serve` |
| 找不到 API 密钥 | 确保环境变量在服务环境中已设置，而不仅仅在你的 Shell 中 |
