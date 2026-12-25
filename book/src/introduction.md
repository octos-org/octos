# Introduction

> **Octos 2.x** — These instructions apply to [release/v2](https://github.com/octos-org/octos/tree/release/v2). For 3.0, see the [installation and migration instructions](https://github.com/octos-org/octos/blob/main/README.md#upgrading-from-2x).

<img src="images/octos-logo.svg" alt="Octos logo" width="96" height="96">

> 🌐 **[中文文档](/octos/zh/)**

## What is Octos?

Octos is an open-source AI agent platform that turns any LLM into a multi-channel, multi-user intelligent assistant. You deploy a single Rust binary, connect your LLM API keys and messaging channels (Telegram, Discord, Feishu, Email, WeCom, and more), and Octos handles everything else -- conversation routing, tool execution, memory, provider failover, and multi-profile state ownership. Profiles on one host are mutually trusted; different trust domains require externally provisioned isolation.

Think of it as the **backend operating system for AI agents**. Instead of building a chatbot from scratch for each use case, you configure Octos profiles -- each with their own system prompt, model, tools, and channels -- and manage them all through a web dashboard or REST API. A small team can run hundreds of specialized AI agents on a single machine.

Octos is built for people who need more than a personal assistant: teams deploying AI for customer support across Telegram and Feishu, developers building AI-powered products on top of a REST API, researchers orchestrating multi-step research pipelines with different LLMs at each stage, or families sharing a single AI setup with per-person customization.

## Operating Modes

Octos operates in three primary modes:

- **Chat mode** (`octos chat`): Interactive multi-turn conversation with tools, or single-message execution via `--message`.
- **Gateway mode** (`octos gateway`): Persistent daemon serving multiple messaging channels simultaneously.
- **Serve mode** (`octos serve`): Web dashboard + REST API + the WS UI Protocol. Hosts the multi-tenant operator dashboard and the embedded chat/studio SPA, and is the backend every graphical client talks to.

## Clients

The `octos serve` backend speaks a single versioned **UI Protocol** (JSON-RPC over WebSocket or stdio), so several front-ends share one server:

- **Web** ([Octoscode Web](https://github.com/octos-org/octoscode-web)): the browser client (chat, Slides Studio, Sites, Voice); see its [getting-started guide](https://github.com/octos-org/octoscode-web/blob/main/docs/getting-started.md). Use the Octoscode Web origin for chat bookmarks. Core's `/admin/` bookmark opens Octoscode Web administration.
- **Terminal** ([octoscode](https://github.com/octos-org/octoscode)): a Rust TUI that connects over the UI Protocol (WebSocket to a running `serve`, or a spawned `serve --stdio` child) with live streaming, approvals, diffs, and onboarding.

## Key Concepts

| Term | Description |
|------|-------------|
| **Agent** | AI that executes tasks using tools |
| **Profile** | A named, isolated agent config (prompt, model, tools, channels, data dir); the unit of multi-tenancy |
| **Tool** | A capability (shell, file ops, search, messaging) |
| **Provider** | LLM API service (Anthropic, OpenAI, etc.) |
| **Channel** | Messaging platform (CLI, Telegram, Feishu, etc.) |
| **UI Protocol** | Versioned JSON-RPC contract (WS/stdio) between `octos serve` and its clients (web, TUI) |
| **Session** | Conversation history per channel and chat ID |
| **Sandbox** | Isolated execution environment (bwrap, macOS sandbox-exec, Docker) |
| **Tool Policy** | Allow/deny rules controlling which tools are available |
| **Skill** | Reusable instruction template (SKILL.md) |
| **Bootstrap** | Context files loaded into system prompt (AGENTS.md, SOUL.md, etc.) |
