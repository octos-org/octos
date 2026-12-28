# Octos

[English](README.md)

> **在找旧版外围模块（`octos-bus`、`browser`、`research`、`office`、`voice`）？**
> 它们已拆分为独立的按需安装扩展仓库或精简重构。详见 **[`docs/EXTENSIONS.md`](docs/EXTENSIONS.md)** 获取完整迁移清单与一行 `octos ext install` 安装方式。旧版服务端保留在 [`release/v2`](https://github.com/octos-org/octos/tree/release/v2) 分支。

极简、高速的 Rust 编码 Agent Harness、轻量 WebSocket/HTTP 服务端与 CLI。

Octos 3.0 由 **7 个核心 crate** 组成，具备无策略的 L1 内核循环、清晰的 L0/L1/L2 分层、极简多用户认证，以及通过 MCP / OUP 挂载的按需外部扩展。

## 架构（7 个 Crate）

| Crate | 职责 |
|---|---|
| `crates/octos-llm` | L0 流式 LLM 客户端，支持 OpenAI、OpenAI Responses、Anthropic、Gemini、Vertex AI 与 OASP，内置重试退避、多线路 failover、前缀缓存（`cache_read_tokens`）与 `effort` 透传。 |
| `crates/octos-kernel` | L1 无策略 Agent 主循环（`Agent::run`）、`Tools` trait、`Hook` 策略/遥测接口与 `Budget`。 |
| `crates/octos-harness` | L2 Harness 策略钩子、上下文压缩、核心编码工具（`exec_command`、`read_file`、`write_file`、`edit_file`、`apply_patch`、`search`、`subagent`、`workflow_run`）、跨平台沙箱（Linux `bwrap` / Landlock+seccomp、macOS Seatbelt、Windows AppContainer）与 MCP 客户端（`stdio` + Streamable HTTP）。 |
| `crates/octos-ui-protocol` | 极简 Octos UI 协议（OUP）JSON-RPC 2.0 线缆类型与帧编解码器。 |
| `crates/octos-store` | 统一的 SQLite + JSONL 持久化层，管理会话、消息、用量统计、用户、一次性登录链接、团队工作区授权、Goal/Cron、LLM 线路与 MCP 连接器。 |
| `crates/octos-server` | 轻量 Axum HTTP + `/api/ui-protocol/ws` 服务端，通过 `HarnessTurnBackend` 驱动 `octos-harness`，支持本机 Solo 模式与极简多用户 / 团队工作区。 |
| `crates/octos-cli` | 轻量 `octos` 命令行工具：`chat`、`serve`、`init`、`ext`、`skill`、`mcp`、`goal`、`cron`、`user`、`migrate`。 |

## 从 2.x 升级

先升级 [Web](https://github.com/octos-org/octoscode-web)。当前 Web 同时支持 `octos-ui/v1alpha1` 和 `octos-ui/v2`，Octos 3.0 提供后者。首次导入建议保留原目录，另建目标目录。正式导入前先停止对相关数据目录的写入。

```bash
cargo build --locked -p octos-cli
export OCTOS_DATA_DIR="$HOME/.octos-v3"
./target/debug/octos migrate --from "$HOME/.octos" --dry-run
# 核对计划后，在终端确认导入
./target/debug/octos migrate --from "$HOME/.octos"
```

迁移工具读取用户配置、模型线路、MCP 连接器和会话，也会读取缺少 `config.json` 的根目录会话。写入前会备份配置和目标目录中已有的数据库。请按提示重新填写原先由系统钥匙串管理的密钥。每个来源的 `media/` 下不超过 50 MiB 的普通文件可以复制，缺失、外部或通过符号链接引用的文件只保留引用。回滚时配套使用[旧版服务端](https://github.com/octos-org/octos/tree/release/v2)、[旧版 Web](https://github.com/octos-org/octoscode-web/tree/release/v2) 和原始数据目录。3.0 新增的会话留在新目录中。

## 快速开始

```bash
# 构建并运行工作区测试
cargo test --workspace --locked
cargo install --locked --path crates/octos-cli

# 初始化本机配置与默认 LLM 线路
octos init --provider openai --base-url https://api.openai.com/v1 --model gpt-5

# 按需安装官方扩展（自动编译二进制、注册 MCP 并安装 SKILL.md）
octos ext list
octos ext install web-tools office voice

# 可选：为 stdio MCP 连接器设置加密环境变量（如搜索 API Key）
octos mcp env web-tools TAVILY_API_KEY=... BRAVE_API_KEY=...

# 终端编码 Agent（交互式 REPL 或单次执行）
octos chat --prompt "Inspect this repo and run tests"

# 启动本机 Solo 服务端供 octoscode-web 连接
octos serve --solo --port 8080

# 极简多用户服务端 + 一次性免密登录链接
octos user create alice@example.com --name "Alice" --admin
octos user create-login-link alice@example.com --base-url https://octos.example.com
octos serve --host 0.0.0.0 --port 8080

# 或使用 Docker Compose 启动服务端 / 单次终端对话
docker compose up -d
docker compose --profile chat run --rm octos-chat --prompt "Inspect this repo"
```

服务端使用 `OCTOS_ADMIN_TOKEN` 配置静态管理员令牌，使用 `GET /healthz` 检查服务状态。安装脚本应与二进制文件来自同一发布版本。

每轮开始时，`octos serve` 都会按当前模型确定上下文窗口和输出上限。使用 OASP 时，Octos 读取 `oasp/hello` 中与模型 ID 匹配的部署参数。引擎未报告的字段采用[模型目录](model_catalog.json)中的默认值。两处都没有提供时，默认上下文窗口为 65,536 词元，输出上限为 16,384 词元。思考强度决定上限内的初始输出预算。服务端忽略 `OCTOS_CONTEXT_WINDOW` 和 `OCTOS_MAX_OUTPUT_TOKENS`。单次运行 `octos chat` 时仍可显式指定 `--context-window` 和 `--max-output-tokens`。

## 官方扩展（原外围功能迁移）

3.0 发行包（`install.sh`、`install.ps1`、Docker，以及 `3.0.0` 打标发布后的 Homebrew——仓库根目录 `Formula/octos.rb` 始终跟踪最新已发布稳定版本）已**随包预装 `office`**（包含 `octos-office` 二进制与 `office`、`pptx`、`designcraft-editorial` skills，首次启动自动注册、开箱即用）；其余扩展通过 `octos ext install` 按需安装：

| 扩展 | 替代原 2.x 模块 | 独立仓库 | 安装 / 升级 |
|---|---|---|---|
| `web-tools` | `tools/browser`、`octos-research`、`deep-search`、`deep-crawl` | [`octos-org/octos-web-tools`](https://github.com/octos-org/octos-web-tools) | `octos ext install web-tools` |
| `office` | `app-skills/office`、`pptx-runtime` | [`octos-org/octos-office`](https://github.com/octos-org/octos-office) | 发行包已预装（源码升级：`octos ext install office`） |
| `voice` | `octos-ext-voice`、`platform-skills/voice` | [`octos-org/octos-voice`](https://github.com/octos-org/octos-voice) | `octos ext install voice` |
| `channels` | `octos-bus`（Telegram、Discord、Feishu、WeCom、Matrix） | [`octos-org/octos-channels`](https://github.com/octos-org/octos-channels) | `octos ext install channels` |

完整迁移说明、`octos skill install` 与自定义 MCP 接入见 **[`docs/EXTENSIONS.md`](docs/EXTENSIONS.md)**；开发与架构约束见 **[`AGENTS.md`](AGENTS.md)**。

## 许可

Apache-2.0，见 [LICENSE](LICENSE)。
