# Octos

[English](README.md)

> **在找旧版外围模块（`octos-bus`、`browser`、`research`、`office`、`voice`）？**
> 它们已拆分为独立的按需安装扩展仓库或精简重构。详见 **[`docs/EXTENSIONS.md`](docs/EXTENSIONS.md)** 获取完整迁移清单与一行 `octos ext install` 安装方式。拆分前的旧代码完整保留在 `main` 分支。

极简、高速的 Rust 编码 Agent Harness、轻量 WebSocket/HTTP 服务端与 CLI。

`next` 分支（3.0.0）将 Octos 收敛为 **7 个核心 crate（约 20K 行代码）**，具备无策略的 L1 内核循环、清晰的 L0/L1/L2 分层、极简多用户认证，以及通过 MCP / OUP 挂载的按需外部扩展。

## 架构（7 个 Crate）

| Crate | 职责 |
|---|---|
| `crates/octos-llm` | L0 流式 LLM 客户端，支持 OpenAI、OpenAI 兼容端、Anthropic、Gemini 与 OASP，内置重试退避、多线路 failover、前缀缓存（`cache_read_tokens`）与 `effort` 透传。 |
| `crates/octos-kernel` | L1 无策略 Agent 主循环（`Agent::run`）、`Tools` trait、`Hook` 策略/遥测接口与 `Budget`。 |
| `crates/octos-harness` | L2 Harness 策略钩子、上下文压缩、核心编码工具（`exec_command`、`read_file`、`write_file`、`edit_file`、`apply_patch`、`search`、`subagent`、`workflow_run`）、跨平台沙箱（Linux `bwrap` / macOS Seatbelt）与 MCP 客户端（`stdio` + Streamable HTTP）。 |
| `crates/octos-ui-protocol` | 极简 Octos UI 协议（OUP）JSON-RPC 2.0 线缆类型与帧编解码器。 |
| `crates/octos-store` | 统一的 SQLite + JSONL 持久化层，管理会话、消息、用量统计、用户、一次性登录链接、团队工作区授权、Goal/Cron、LLM 线路与 MCP 连接器。 |
| `crates/octos-server` | 轻量 Axum HTTP + `/api/ui-protocol/ws` 服务端，通过 `HarnessTurnBackend` 驱动 `octos-harness`，支持本机 Solo 模式与极简多用户 / 团队工作区。 |
| `crates/octos-cli` | 轻量 `octos` 命令行工具：`chat`、`serve`、`init`、`ext`、`skill`、`mcp`、`goal`、`cron`、`user`。 |

## 快速开始

```bash
# 构建并运行工作区测试
cargo test --workspace --locked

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

## 官方按需扩展（原外围功能迁移）

| 扩展 | 替代原 `main` 模块 | 独立仓库 | 安装命令 |
|---|---|---|---|
| `web-tools` | `tools/browser`、`octos-research`、`deep-search`、`deep-crawl` | [`octos-org/octos-web-tools`](https://github.com/octos-org/octos-web-tools) | `octos ext install web-tools` |
| `office` | `app-skills/office`、`pptx-runtime` | [`octos-org/octos-office`](https://github.com/octos-org/octos-office) | `octos ext install office` |
| `voice` | `octos-ext-voice`、`platform-skills/voice` | [`octos-org/octos-voice`](https://github.com/octos-org/octos-voice) | `octos ext install voice` |
| `channels` | `octos-bus`（Telegram、Discord、Feishu、WeCom、Matrix） | [`octos-org/octos-channels`](https://github.com/octos-org/octos-channels) | `octos ext install channels` |

完整迁移说明、`octos skill install` 与自定义 MCP 接入见 **[`docs/EXTENSIONS.md`](docs/EXTENSIONS.md)**；开发与架构约束见 **[`AGENTS.md`](AGENTS.md)**。

## 许可

Apache-2.0，见 [LICENSE](LICENSE)。
