# Octos

[English](README.md) · [架构](docs/ARCHITECTURE.md) · [配置与使用](docs/CONFIGURATION.md) · [GAAC 与 OASP](docs/GAAC.md) · [扩展](docs/EXTENSIONS.md)

`next` 分支提供 Octos 3.0。这款用 Rust 编写的编码助手支持终端和 HTTP/WebSocket 服务。两种入口共用同一套执行循环、编码工具和工作区策略。

## 快速开始

在 `next` 源码目录中，使用 [CI 采用的 Rust 工具链](docs/TESTING.md) 安装 CLI。以下示例使用 GAAC 推理服务。通过密钥管理工具提供 `GAAC_API_KEY`，并将 `GAAC_MODEL` 设为账号可用的模型 ID。

```bash
cargo install --locked --path crates/octos-cli
OCTOS_DATA_DIR="$HOME/.octos-gaac-http" \
  octos chat --provider gaac \
  --model "${GAAC_MODEL:?}" --prompt '请说明当前仓库的目录结构。'
```

使用原生 OASP 时，将参数改为 `--provider gaac-oasp`。详见[两种接入示例](docs/GAAC.md)和[其他模型服务配置](docs/CONFIGURATION.md)。在终端中省略 `--prompt` 即可进入交互会话。

配置好本地用户后，运行 `octos serve --solo --port 4173 --web-dir /path/to/octoscode-web/apps/web/dist`，即可在同一端口提供构建好的 Web 客户端和 API。省略 `--web-dir` 时只提供 API。部署方式与命令执行权限分别见[服务端配置](docs/CONFIGURATION.md#serving-clients)和[沙箱说明](docs/SANDBOX.md)。

Octos 3.0 由 **9 个核心 crate** 组成，具备无策略的 L1 内核循环、清晰的 L0/L1/L2 分层、内置三层核心记忆引擎与纯 Rust 本地向量推理引擎、极简多用户认证，以及通过 MCP / OUP 挂载的按需外部扩展。

## 架构（9 个 Crate）

| Crate | 职责 |
|---|---|
| `crates/octos-llm` | L0 流式 LLM 客户端，支持 OpenAI、OpenAI Responses、Anthropic、Gemini、Vertex AI 与 OASP，内置重试退避、多线路 failover、前缀缓存（`cache_read_tokens`）、`effort` 透传与纯 Rust HTTP `EmbeddingProvider`。 |
| `crates/octos-embed` | 纯 Rust 进程内 GGUF 向量推理引擎（`EmbeddingGemma-300M`，Q8_0/F16/F32、SentencePiece BPE、Matryoshka 256 维，零 C++/CMake，`deny(unsafe_code)`）。 |
| `crates/octos-kernel` | L1 无策略 Agent 主循环（`Agent::run`）、`Tools` trait、`Hook` 策略/遥测接口与 `Budget`。 |
| `crates/octos-memory` | 内置三层个人记忆引擎：热层 `MEMORY.md`、温层实体知识库（`bank/`）、BM25 + HNSW 混合检索 `RecallStore`、情景存储 `EpisodeStore`、内容注入检测与加锁 LLM 整合（`consolidate`）。 |
| `crates/octos-harness` | L2 Harness 策略钩子、上下文压缩、核心编码与记忆工具（`exec_command`、`read_file`、`write_file`、`edit_file`、`apply_patch`、`search`、`subagent`、`workflow_run`、`memory_search`、`memory_load`、`memory_note`、`record_memory_use`）、跨平台沙箱（Linux `bwrap` / Landlock+seccomp、macOS Seatbelt、Windows AppContainer）与 MCP 客户端（`stdio` + Streamable HTTP）。 |
| `crates/octos-ui-protocol` | 极简 Octos UI 协议（OUP）JSON-RPC 2.0 线缆类型与帧编解码器。 |
| `crates/octos-store` | 统一的 SQLite + JSONL 持久化层，管理会话、消息、用量统计、用户、一次性登录链接、团队工作区授权、Goal/Cron、LLM 线路与 MCP 连接器。 |
| `crates/octos-server` | 轻量 Axum HTTP + `/api/ui-protocol/ws` 服务端，通过 `HarnessTurnBackend` 驱动 `octos-harness`，支持本机 Solo 模式、租户隔离 `memory/*` RPC 与极简多用户 / 团队工作区。 |
| `crates/octos-cli` | 轻量 `octos` 命令行工具：`chat`、`serve`、`init`、`ext`、`skill`、`memory`、`mcp`、`goal`、`cron`、`user`、`migrate`。 |

## 从 2.x 升级

先升级 [Web](https://github.com/octos-org/octoscode-web)。当前 Web 同时支持 `octos-ui/v1alpha1` 和 `octos-ui/v2`，Octos 3.0 提供后者。首次导入建议保留原目录，另建目标目录。正式导入前先停止对相关数据目录的写入。

```bash
cargo build --locked -p octos-cli
export OCTOS_DATA_DIR="$HOME/.octos-v3"
./target/debug/octos migrate --from "$HOME/.octos" --dry-run
# 核对计划后，在终端确认导入
./target/debug/octos migrate --from "$HOME/.octos"
```

迁移工具读取用户配置、模型线路、MCP 连接器和会话，也会读取缺少 `config.json` 的根目录会话。写入前会备份配置和目标目录中已有的数据库。请按提示重新填写原先由系统钥匙串管理的密钥。每个来源的 `media/` 下不超过 50 MiB 的普通文件可以复制，缺失、外部或通过符号链接引用的文件只保留引用。请保留原始数据目录和版本匹配的 2.x 服务端与 Web 客户端，以便回滚。3.0 新增的会话留在新目录中。

## 扩展

使用 `octos ext list` 查看当前版本已安装的扩展，缺少的扩展可通过 CLI 按需安装。

| 扩展 | 替代原 2.x 模块 | 独立仓库 | 安装 / 升级 |
|---|---|---|---|
| `web-tools` | `tools/browser`、`octos-research`、`deep-search`、`deep-crawl` | [`octos-org/octos-web-tools`](https://github.com/octos-org/octos-web-tools) | `octos ext install web-tools` |
| `office` | `app-skills/office`、`pptx-runtime` | [`octos-org/octos-office`](https://github.com/octos-org/octos-office) | 发行包已预装（源码升级：`octos ext install office`） |
| `voice` | `octos-ext-voice`、`platform-skills/voice` | [`octos-org/octos-voice`](https://github.com/octos-org/octos-voice) | `octos ext install voice` |
| `channels` | `octos-bus`（Telegram、Discord、Feishu、WeCom、Matrix） | [`octos-org/octos-channels`](https://github.com/octos-org/octos-channels) | `octos ext install channels` |

完整迁移说明、`octos skill install` 与自定义 MCP 接入见 **[`docs/EXTENSIONS.md`](docs/EXTENSIONS.md)**；开发与架构约束见 **[`AGENTS.md`](AGENTS.md)**。

## 许可

Apache-2.0，见 [LICENSE](LICENSE)。
