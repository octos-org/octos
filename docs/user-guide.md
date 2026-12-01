# Octos User Guide

A comprehensive guide for deploying, configuring, and using the Octos AI agent platform.

---

## Table of Contents

1. [Overview](#1-overview)
2. [Dashboard & OTP Onboarding](#2-dashboard--otp-onboarding)
3. [Setting Up LLM Providers](#3-setting-up-llm-providers)
4. [Fallback & Adaptive Routing](#4-fallback--adaptive-routing)
5. [Search API Configuration](#5-search-api-configuration)
6. [Tool Configuration](#6-tool-configuration)
7. [Tool Policies](#7-tool-policies)
8. [Profile Management](#8-profile-management)
9. [Sub-Account Management](#9-sub-account-management)
10. [In-Chat Provider Management](#10-in-chat-provider-management)
11. [In-Chat Features & Commands](#11-in-chat-features--commands)
12. [Bundled App Skills](#12-bundled-app-skills)
    - [News Fetch](#121-news-fetch)
    - [Deep Search](#122-deep-search)
    - [Deep Crawl](#123-deep-crawl)
    - [Send Email](#124-send-email)
    - [Account Manager](#125-account-manager)
    - [Clock](#126-clock)
    - [Weather](#127-weather)
    - [WeChat Bridge](#128-wechat-bridge)
    - [Smart Home](#129-smart-home)
    - [Skill Evolve](#1210-skill-evolve)
    - [Harness Starters](#1211-harness-starters)
13. [Platform Skills (ASR/TTS)](#13-platform-skills-asrtts)
14. [Custom Skill Installation](#14-custom-skill-installation)
15. [Configuration Reference](#15-configuration-reference)
16. [Matrix Appservice (Palpo)](#16-matrix-appservice-palpo)

---

## 1. Overview

Octos is a Rust-native AI agent platform that runs in three modes:

- **`octos serve`** — Control plane with admin dashboard + ~140 REST endpoints. Manages multiple **profiles** (bot instances), each running as an isolated gateway child process with its own config, memory, sessions, and messaging channels. On first launch with no admin profile, the embedded dashboard runs the **setup wizard**.
- **`octos gateway`** — A single gateway instance serving messaging channels (Telegram, Discord, DingTalk, Slack, WhatsApp, Matrix, Feishu, Email, WeChat, WeCom, WeCom Bot, QQ Bot, Twilio).
- **`octos chat`** — Interactive CLI chat for development and testing.

Chat and `octos acp` use the same OUP session runtime as OctosCode, via an
in-process connection. Both require the default `api` feature; no extra server
process or network listener is required. They share OUP history, compaction,
permissions and cancellation. ACP supports `session/load` replay and typed tool
permissions; structured OUP user questions remain a terminal/OctosCode feature.

### Architecture

```
octos serve (control plane + dashboard, ~140 REST endpoints)
  ├── First-run wizard /api/admin/setup/{state,step,complete,skip}
  ├── Profile A → gateway process (Telegram, WhatsApp)
  ├── Profile B → gateway process (Feishu, Slack, Matrix)
  └── Profile C → gateway process (CLI)
       │
       ├── LLM Provider (15 providers via AdaptiveRouter → ProviderChain → RetryProvider)
       ├── Tool Registry (~50 built-ins + plugins + 9 user-facing app-skills)
       │     Full enabled tool set sent each turn; spawn_only auto-routes to background
       ├── Sandbox (bwrap / sandbox-exec / Docker / Windows AppContainer)
       ├── Pipeline Engine (DOT graphs, per-node model, bounded fan-out)
       ├── Swarm Dispatcher (/api/swarm/dispatch — fan-out to N sub-agents)
       ├── Sub-agent Output Router (M8.7 — summarize + persist transcript)
       ├── Task Supervisor (bounded fan-out, orphan-task reaper, runtime recovery)
       ├── Session Store (JSONL, sticky thread_id, committed_seq, three-tier compaction)
       ├── Memory (MEMORY.md + entity bank + episodes.redb + HNSW)
       └── Skills (bundled + custom; mofa-fm voice clones registered via voice_profiles)
```

Each profile has its own data directory, memory, sessions, skills, and API keys for configuration and state ownership. Profiles on the same host are mutually trusted; these boundaries and protocol scope checks are not cross-profile content-confidentiality guarantees. Sub-accounts can be created under a profile and inherit the parent's LLM configuration.

---

## 2. Dashboard & OTP Onboarding

The admin dashboard is a React web application embedded in the `octos serve` binary. It provides a visual interface for managing profiles, monitoring gateway status, and configuring the system.

### 2.1 Accessing the Dashboard

```bash
# Start the control plane
octos serve --host 0.0.0.0

# Dashboard is available at:
# http://localhost:50080
```

If you're running behind a reverse proxy (e.g., Caddy or Nginx), configure it to forward to the serve port.

Deployment behavior depends on `config.mode`:

- `local` — Standalone machine. `/` redirects to `/app/` (the octos-web app); when the web bundle isn't embedded it falls back to `/admin/`.
- `tenant` — Default end-user machine setup. Direct installs land on `/app/` the same way; managed registration setup can also configure the machine's public tunnel. `/admin/` remains the admin dashboard.
- `cloud` — Advanced relay-host setup. `/` serves the landing page, `/app/` serves the octos-web app, and `/admin/` remains the admin dashboard.

> **Deprecation (RFC #3262):** the `/app` web client (octos-web) is deprecated and will be removed in a future release — use [octoscode-web](https://github.com/octos-org/octoscode-web) as the web client instead. Until removal, `/app` loads with a visible deprecation banner announcing the replacement.

`~/.octos/config.json` is the file that `octos serve` reads at startup. Tenant and local installs create it through the normal installers; host installs can now bootstrap it with `scripts/cloud-host-deploy.sh`, which writes `mode: "cloud"` plus the relay settings used by the landing page and frps plugin.

### 2.1.1 Cloud Host Bootstrap

For the relay/host VPS itself, use:

```bash
bash scripts/cloud-host-deploy.sh
```

That script:

- creates or updates `~/.octos/config.json` for cloud mode
- installs `octos serve`
- runs `scripts/frp/setup-frps.sh`
- runs `scripts/frp/setup-caddy.sh`
- saves rerun settings to `~/.octos/cloud-bootstrap.env`

For unattended setup, pass `--config <env-file> --non-interactive`.

**Per-tenant frps authentication.** Tenants no longer share a single FRPS auth token. Each tenant gets its own `tunnel_token` (a UUID, generated at registration time) that the frpc client sends in `metadatas.token`; `frps` forwards Login and NewProxy operations to an octos plugin endpoint that validates the token against the current tenant store. Every NewProxy revalidates `content.user.metas.token`; a cached or missing run ID never grants access. HTTP and HTTPS registrations must contain only the tenant’s assigned full domain and no alternate `subdomain`; TCP must use its assigned SSH port. Other proxy types are rejected. Both `frps` and `frpc` are configured with `auth.token = ""` — the built-in token check is a no-op and all tenant identity rides in the metadata field.

### 2.1.2 Tenant Bootstrap

End users register themselves via the cloud host's public signup page (e.g., `https://octos.example.com`) and receive a personalized setup command covering macOS/Linux and Windows. The command embeds the tenant's subdomain, per-tenant tunnel token, SSH port, and dashboard auth token, so no values need to be typed manually.

A typical emitted command (macOS/Linux):

```bash
curl -fsSL https://github.com/octos-org/octos/releases/latest/download/install.sh | bash -s -- \
    --tunnel \
    --tenant-name alice \
    --frps-token <per-tenant-uuid> \
    --ssh-port 6001 \
    --domain octos.example.com \
    --frps-server frps.octos.example.com \
    --auth-token <dashboard-token>
```

The installer writes `/etc/frp/frpc.toml` with the per-tenant UUID under `metadatas.token`, brings frpc up as a launchd/systemd service, and starts `octos serve` on the configured local port. On reruns (`~/.octos/bin/install.sh --tunnel`), the installer recovers the token from the existing `metadatas.token` entry instead of prompting.

### 2.1.3 Uninstall

To remove an installation:

| Machine | Command |
|---------|---------|
| Tenant (macOS/Linux) | `~/.octos/bin/install.sh --uninstall` |
| Tenant (Windows)     | `& "$HOME\.octos\bin\install.ps1" -Uninstall` |
| Cloud VPS (services) | `bash scripts/cloud-host-deploy.sh --uninstall` |
| Cloud VPS (+ data)   | `bash scripts/cloud-host-deploy.sh --uninstall --purge` |

On a tenant, the uninstall flag stops and removes both `octos-serve` and `frpc` services, deletes `/etc/frp` and `/usr/local/bin/frpc`, stops Caddy if present, and (on Linux) removes the firewall rules it added. The data directory (`~/.octos`) is always preserved unless you delete it manually.

### 2.1.4 Windows install PATH

A Windows install is **not fully zero-config**: the binary lands in a directory that is usually not on your `PATH`, so a fresh terminal cannot run `octos` by bare name until you add it. `install.ps1` installs to `$HOME\.octos\bin` (override with `-Prefix` or `$env:OCTOS_PREFIX`); the remote `scripts/deploy.ps1` installs to `C:\octos\bin` by default. Add the directory to your user PATH once:

```powershell
[Environment]::SetEnvironmentVariable('Path', "$HOME\.octos\bin;" + [Environment]::GetEnvironmentVariable('Path', 'User'), 'User')
```

`octos doctor` locates the binary even when it is off-PATH — it scans `$HOME\.octos\bin` (via `USERPROFILE` when `HOME` is unset), any `OCTOS_PREFIX`, and the deploy default `C:\octos\bin` — and prints it as `off PATH` with the exact directory to add, rather than reporting "none found" on a correctly installed host. Until PATH is updated, run it by full path, e.g. `& "$HOME\.octos\bin\octos.exe" doctor`.

On the cloud VPS, `cloud-host-deploy.sh --uninstall` calls `install.sh --uninstall` internally and additionally stops and removes `frps.service` and the Caddy host configuration. Using plain `install.sh --uninstall` on the VPS is not recommended because it removes `/etc/frp` and `/usr/local/bin/frpc` without stopping `frps.service`.

### 2.2 OTP Email Authentication

The dashboard uses email-based One-Time Password (OTP) authentication. No passwords are stored — a 6-digit code is emailed to the user each time they log in.

#### Configure SMTP for OTP Emails

Add `dashboard_auth` to your serve config (`~/.octos/config.json` or `<cwd>/.octos/config.json`):

```json
{
  "dashboard_auth": {
    "smtp": {
      "host": "smtp.gmail.com",
      "port": 465,
      "username": "your-email@gmail.com",
      "password_env": "SMTP_PASSWORD",
      "from_address": "your-email@gmail.com"
    },
    "session_expiry_hours": 24,
    "allow_self_registration": false
  }
}
```

- **`host`** — SMTP server (e.g., `smtp.gmail.com`, `smtp.office365.com`)
- **`port`** — 465 for implicit TLS, 587 for STARTTLS
- **`username`** — SMTP login username
- **`password_env`** — Environment variable name holding the SMTP password (e.g., `SMTP_PASSWORD`). For Gmail, use an [App Password](https://support.google.com/accounts/answer/185833).
- **`from_address`** — The "From" address on OTP emails
- **`session_expiry_hours`** — How long a login session lasts (default: 24 hours)
- **`allow_self_registration`** — If `false`, only pre-registered users (created via admin API) can log in

Set the SMTP password environment variable before starting:

```bash
export SMTP_PASSWORD="your-app-password"
```

#### Login Flow

1. Open the dashboard in your browser
2. Enter your email address on the login page
3. Check your email for the 6-digit OTP code
4. Enter the code on the verification page
5. You're logged in for the configured session duration

**Security details:**
- One OTP per email per 60 seconds (rate-limited)
- OTP expires after 5 minutes
- 3 wrong attempts invalidate the OTP
- Session token: 64-character hex string (32 bytes of randomness)
- Constant-time comparison prevents timing attacks
- If `allow_self_registration` is disabled and the email isn't registered, no email is sent (but the server returns success to prevent email enumeration)

**Dev mode:** If no SMTP is configured, the OTP code is printed to the server console log instead of emailed. This is useful for local development.

### 2.3 Dashboard Features

Once logged in, the dashboard provides:

- **Overview** — Total profiles, running/stopped counts, quick status of all bots
- **Profile Management** — Create, edit, start, stop, restart, and delete profiles
- **Log Viewer** — Real-time SSE log streaming for each gateway process
- **Provider Testing** — Test LLM provider/model/API key combinations before deploying
- **WhatsApp QR** — Scan QR code to link a WhatsApp number
- **Platform Skills** — Monitor and manage ASR/TTS services; mofa-fm voice-clone registration via the voice_profiles deploy script
- **Swarm Dispatch** — Inspect running fan-out dispatches, artifacts, and per-dispatch ledger
- **Pipeline Runs** — Node tree, per-node cost, cancel/restart for in-flight runs
- **Metrics** — Per-profile LLM provider QoS metrics (latency, error rates)

### 2.4 First-Run Setup Wizard

When `octos serve` boots for the first time without an admin profile, the embedded dashboard launches a **setup wizard** that walks the operator through:

1. **Deployment mode** — choose between local-only, self-hosted cloud + tenant, or Octos Cloud signup. Guidance text differs per mode.
2. **SMTP configuration** — needed for OTP email login (skippable for local-only deployments).
3. **LLM provider** — pick a provider, enter the API key, and run a live test before saving.
4. **Admin profile** — name, channels, and optional Family Plan setup.

Progress is tracked server-side via:

- `GET /api/admin/setup/state` — current wizard step + completed flags
- `POST /api/admin/setup/step` — advance/save a step
- `POST /api/admin/setup/complete` — finalize and create the admin profile
- `POST /api/admin/setup/skip` — operator escape hatch (skips remaining optional steps)

Source: `crates/octos-cli/src/api/admin_setup.rs`, `dashboard/src/pages/wizard/`.

### 2.5 Stopping the Server

- **Ctrl+C** — in the terminal running the foreground `octos serve`.
- **Service manager** — for installed services:

  ```bash
  # Linux (systemd)
  sudo systemctl stop octos-serve

  # macOS (launchd)
  sudo launchctl unload /Library/LaunchDaemons/io.octos.serve.plist
  ```

- **`server/shutdown` (WebSocket, local solo only)** — a UI Protocol client connected over the authenticated WebSocket at `/api/ui-protocol/ws` can stop the server the same way Ctrl+C does: connections drain, gateways stop, the process exits. The call is idempotent, and the stop fires ~250 ms after the request is handled; under outbound backpressure the client may miss the acknowledgement, but the stop still happens. It is accepted only on a local deployment (`config.mode = "local"`) with solo login opted in (`octos serve --solo` / `OCTOS_SOLO_LOGIN=1`) and only by an HTTP serve (`octos serve` without `--stdio`); fleet/hosted servers and `--stdio` serve answer `invalid_request` (-32600) with `data.kind: "server_shutdown_unavailable"` and keep running, and session-scoped connections can never call it. One call stops the process for every connected client — their running turns are cancelled. On a solo serve this follows the local-solo trust model: any local process that can reach the WebSocket can stop the server. A host-managed serve (`octos serve --host-managed`, see `docs/HOST_MANAGED_SERVE.md`) never offers it: its host stops it by closing stdin.

### 2.6 Giving an External Agent Session Access (Work Secrets)

An external CLI or scripted agent should not hold your dashboard bearer token. A *work secret* is a short-lived credential that grants one agent access to exactly one session, over the session-ingress WebSocket route (`/v1/session_ingress/ws/{session_id}`):

```bash
# Operator notes go to stderr, the encoded secret to stdout
octos auth issue-work-secret \
  --session "dspfac:local:tui#coding" \
  --profile dspfac \
  --ttl 1h \
  --api-base-url http://127.0.0.1:50080

# List recorded grants (SHA-256 hash prefixes only; the token is never stored)
octos auth list-work-secrets

# Revoke before expiry
octos auth revoke-work-secret '<secret>'
```

- `--ttl` accepts values like `15m`, `1h`, or `3600s` (default `1h`); re-issuing for the same session replaces the earlier grant.
- The guest decodes the secret and connects with `Authorization: Bearer <token>`. The `?token=` query form still works for WebSocket clients that cannot set headers, but it is deprecated and logged by the server.
- The grant is revalidated before each client text frame; ping/pong does not revalidate it, and there is no background revocation watcher. A revoked, expired, or replaced grant closes the live socket with code 1008; only methods scoped to the granted session are accepted.
- Once the server observes invalidation on a text frame or the post-handshake bind check, it cancels the old generation's recursive background tasks and terminal/failure continuations, even after parents finish. This conservatively includes existing browser background work in the same profile/session. Binding validates and observes one grant snapshot, and interactive turns check the grant revision before admitting work. A pre-bind 1008 cleans only the presented token hash and grant revision's still-active generation; a stale socket cannot cancel replacement-grant (including same-token reissue) or browser work admitted after retirement.
- Without another text frame or fresh admission, revoking then disconnecting, disconnecting then revoking, or leaving a sibling socket idle does not trigger background cleanup. A silent sibling's foreground turn continues until its own revalidation or disconnect. Already-started native tools, including synchronous child calls, may run until completion or their own timeout. Ordinary browser disconnects keep server-owned turns running; a valid ingress disconnect interrupts its foreground turn but preserves background work.
- After an invalid-grant 1008 close or 401 handshake rejection, ask the session owner for a newly issued work secret. The old secret cannot reconnect. A still-valid grant can reconnect to review the retained prompt and explicitly resend it.

Full walkthrough (including a minimal Python client): `docs/OCTOS_WORK_SECRET_SESSION_INGRESS.md`.

---

## 3. Setting Up LLM Providers

Octos supports 18 LLM provider families out of the box. Cloud providers require an API key set as an environment variable; local servers (see [3.6](#36-local-models-llamacpp-ollama-vllm-lm-studio)) need none.

### 3.1 Supported Providers

| Provider | Env Variable | Default Model | API Format | Aliases |
|----------|-------------|---------------|------------|---------|
| `anthropic` | `ANTHROPIC_API_KEY` | claude-sonnet-4-20250514 | Native Anthropic | — |
| `openai` | `OPENAI_API_KEY` | gpt-4o | Native OpenAI | — |
| `gemini` | `GEMINI_API_KEY` | gemini-2.5-flash | Native Gemini | — |
| `openrouter` | `OPENROUTER_API_KEY` | anthropic/claude-sonnet-4-20250514 | Native OpenRouter | — |
| `orcarouter` | `ORCAROUTER_API_KEY` | openai/gpt-4o-mini | OpenAI-compatible (`https://api.orcarouter.ai/v1`) | — |
| `r9s` | `R9S_API_KEY` | claude-sonnet-4-6 | Anthropic / OpenAI auto-detected | `r9s.ai` |
| `deepseek` | `DEEPSEEK_API_KEY` | deepseek-chat | OpenAI-compatible | — |
| `groq` | `GROQ_API_KEY` | llama-3.3-70b-versatile | OpenAI-compatible | — |
| `moonshot` | `MOONSHOT_API_KEY` | kimi-k2.5 | OpenAI-compatible (`https://api.moonshot.ai/v1`) | `kimi` |
| `moonshot-coding` | `KIMI_CODING_API_KEY` | k3 | OpenAI-compatible (`https://api.kimi.com/coding/v1`, Kimi Coding Plan) | `kimi-coding` |
| `dashscope` | `DASHSCOPE_API_KEY` | qwen-max | OpenAI-compatible | `qwen` |
| `minimax` | `MINIMAX_API_KEY` | MiniMax-Text-01 | OpenAI-compatible | — |
| `minimax-cn` | `MINIMAX_CN_API_KEY` | MiniMax-M3 | OpenAI-compatible | `minimaxi` |
| `zhipu` | `ZHIPU_API_KEY` | glm-4-plus | OpenAI-compatible | `glm` |
| `zai` | `ZAI_API_KEY` | glm-5-turbo | OpenAI-compatible | `z.ai` |
| `nvidia` | `NVIDIA_API_KEY` | meta/llama-3.3-70b-instruct | OpenAI-compatible | `nim` |
| `ollama` | *(none)* | llama3.2 | OpenAI-compatible | — |
| `vllm` | `VLLM_API_KEY` | *(must specify)* | OpenAI-compatible | — |
| `local` | *(none)* | local-default | OpenAI-compatible | `llamacpp`, `llama.cpp`, `llama-server`, `lmstudio`, `openai-compatible` |

#### How to Get API Keys

**Google Gemini:**
1. Go to [Google AI Studio](https://aistudio.google.com/apikey)
2. Sign in with your Google account
3. Click "Create API Key" and select or create a Google Cloud project
4. Copy the generated API key
5. Set it: `export GEMINI_API_KEY="your-key"`

**Alibaba DashScope (Qwen):**
1. Go to [DashScope Console](https://dashscope.console.aliyun.com/)
2. Sign up or log in with an Alibaba Cloud account
3. Navigate to **API-KEY Management** (API-KEY 管理)
4. Click "Create API Key" (创建新的 API-KEY)
5. Copy the generated key
6. Set it: `export DASHSCOPE_API_KEY="your-key"`

**DeepSeek:**
1. Go to [DeepSeek Platform](https://platform.deepseek.com/api_keys)
2. Sign up or log in
3. Click "Create new API key"
4. Copy the key
5. Set it: `export DEEPSEEK_API_KEY="your-key"`

**Moonshot / Kimi:**
1. Go to [Moonshot Platform](https://platform.moonshot.cn/console/api-keys)
2. Sign up or log in
3. Click "Create new API key" (新建 API Key)
4. Copy the key
5. Set it: `export MOONSHOT_API_KEY="your-key"`

**Kimi Coding Plan (`moonshot-coding`, model `k3`):**
1. Subscribe to the Kimi Coding Plan and get its `sk-kimi-…` key from the
   [Kimi coding console](https://www.kimi.com/coding)
2. Set it: `export KIMI_CODING_API_KEY="sk-kimi-…"`
3. The family targets `https://api.kimi.com/coding/v1` and defaults to the
   `k3` model (aliases: `kimi-coding`; key env fallbacks: `KIMI_API_KEY`,
   `MOONSHOT_API_KEY`).
4. Coding-plan keys and standard Moonshot keys are NOT interchangeable: the
   coding endpoint rejects ordinary Moonshot keys, and the standard Moonshot
   endpoint rejects coding-plan keys. Pick the family that matches your key —
   the two are never auto-detected from a model name, so a coding key cannot
   be silently routed to the wrong endpoint.

**OpenAI:**
1. Go to [OpenAI API Keys](https://platform.openai.com/api-keys)
2. Sign up or log in
3. Click "Create new secret key"
4. Copy the key
5. Set it: `export OPENAI_API_KEY="your-key"`

**Anthropic:**
1. Go to [Anthropic Console](https://console.anthropic.com/settings/keys)
2. Sign up or log in
3. Click "Create Key"
4. Copy the key
5. Set it: `export ANTHROPIC_API_KEY="your-key"`

**MiniMax:**
1. Go to the MiniMax platform for your key's region: [international](https://platform.minimax.io/), or [China](https://platform.minimaxi.com/) — Token-plan subscription keys are issued by the China platform and are region-bound (they 401 against the international endpoint and need the `minimax-cn` family)
2. Sign up or log in
3. Navigate to **API Keys** in the console
4. Click "Create API Key"
5. Copy the key
6. Set it: `export MINIMAX_API_KEY="your-key"` (international) or `export MINIMAX_CN_API_KEY="your-key"` (China)

**Z.AI:**
1. Go to [Z.AI Platform](https://z.ai/)
2. Sign up or log in
3. Navigate to the API key management page
4. Create a new API key
5. Copy the key
6. Set it: `export ZAI_API_KEY="your-key"`
7. Note: the `zai` (`api.z.ai/api/paas/v4`) and `zai-coding` (`api.z.ai/api/coding/paas/v4`) lanes speak OpenAI Chat Completions, the only Z.AI protocol that reports prompt-cache hits. A saved `base_url` of `https://api.z.ai/api/anthropic` is migrated to the lane's OpenAI-compatible root with a warning; set `api_type: "anthropic"` to keep the (uncached) Anthropic Messages protocol

**Nvidia NIM:**
1. Go to [Nvidia NIM](https://build.nvidia.com/)
2. Sign up or log in with your Nvidia account
3. Navigate to any model page and click "Get API Key"
4. Copy the generated key
5. Set it: `export NVIDIA_API_KEY="your-key"`
6. Note: Nvidia NIM hosts many models — you must specify the model name explicitly (e.g., `meta/llama-3.3-70b-instruct`)

**OpenRouter:**
1. Go to [OpenRouter](https://openrouter.ai/keys)
2. Sign up or log in
3. Click "Create Key"
4. Copy the key
5. Set it: `export OPENROUTER_API_KEY="your-key"`
6. Note: OpenRouter is a multi-model aggregator — use model names like `anthropic/claude-sonnet-4-20250514`, `openai/gpt-4o`, etc.

### 3.2 Configuration Methods

#### Method 1: Config File

Set `provider` and `model` in your config:

```json
{
  "provider": "moonshot",
  "model": "kimi-k2.5",
  "api_key_env": "KIMI_API_KEY"
}
```

The `api_key_env` field overrides the default env variable name for the provider. For example, Moonshot's default is `MOONSHOT_API_KEY`, but you can use `KIMI_API_KEY` instead.

#### Method 2: CLI Flags

```bash
octos chat --provider deepseek --model deepseek-chat
octos chat --model gpt-4o  # auto-detects provider from model name
```

#### Method 3: Auto-Detection

When `provider` is omitted, Octos detects the provider from the model name:

| Model Pattern | Detected Provider |
|--------------|-------------------|
| `claude-*` | anthropic |
| `gpt-*`, `o1-*`, `o3-*`, `o4-*` | openai |
| `gemini-*` | gemini |
| `deepseek-*` | deepseek |
| `kimi-*`, `moonshot-*` | moonshot |
| `qwen-*` | dashscope |
| `glm-*` | zhipu |
| `llama-*` | groq |

### 3.3 Custom Endpoints

Use `base_url` to point to self-hosted or proxy endpoints:

```json
{
  "provider": "openai",
  "model": "gpt-4o",
  "base_url": "https://your-azure-endpoint.openai.azure.com/v1"
}
```

```json
{
  "provider": "ollama",
  "model": "llama3.2",
  "base_url": "http://localhost:11434/v1"
}
```

```json
{
  "provider": "vllm",
  "model": "meta-llama/Llama-3-70b",
  "base_url": "http://localhost:8000/v1"
}
```

For local servers (llama.cpp, Ollama, vLLM, LM Studio), prefer the unified `local` family — see [3.6](#36-local-models-llamacpp-ollama-vllm-lm-studio).

### 3.4 API Type Override

The `api_type` field forces a specific API wire format:

```json
{
  "provider": "zai",
  "model": "glm-5-turbo",
  "api_type": "anthropic"
}
```

- `"openai"` — OpenAI Chat Completions format (default for most providers)
- `"anthropic"` — Anthropic Messages format (for Anthropic-compatible proxies). For `zai` / `zai-coding` without a `base_url` this targets Z.AI's Anthropic-compatible root (`https://api.z.ai/api/anthropic`), which reports no prompt-cache hits

### 3.5 Auth Store (OAuth & Paste-Token)

Instead of environment variables, you can store API keys via the auth CLI:

```bash
# OAuth PKCE (OpenAI only)
octos auth login --provider openai

# Device code flow (OpenAI only)
octos auth login --provider openai --device-code

# Paste-token (all other providers)
octos auth login --provider anthropic
# → prompts: "Paste your API key:"

# Check stored credentials
octos auth status

# Remove credentials
octos auth logout --provider openai
```

Credentials are stored in `~/.octos/auth.json` (file mode 0600). The auth store is checked **before** environment variables when resolving API keys.

### 3.6 Local Models (llama.cpp, Ollama, vLLM, LM Studio)

Every popular local model server speaks the same OpenAI-compatible API, so Octos unifies them under **one provider family: `local`**. You don't need to care which engine serves the model — pick `local`, point `base_url` at the server, done. The engine names also work as aliases (`"provider": "llamacpp"`, `"lmstudio"`, … all resolve to `local`).

The zero-config default targets llama.cpp's `llama-server` on its standard port:

```json
{
  "provider": "local"
}
```

That's a complete config — no API key, no model name (single-model servers like llama.cpp and LM Studio ignore the `model` field and serve whatever they loaded), and `base_url` defaults to `http://127.0.0.1:8080/v1`.

For other engines, set `base_url` to where the server listens:

| Engine | Typical `base_url` | Notes |
|---|---|---|
| llama.cpp (`llama-server`) | `http://127.0.0.1:8080/v1` | the default — start with `llama-server -m model.gguf --jinja` |
| Ollama | `http://127.0.0.1:11434/v1` | set `model` to a pulled model (e.g. `llama3.2`) — Ollama selects by name |
| vLLM | `http://127.0.0.1:8000/v1` | set `model` to the served model id |
| LM Studio | `http://127.0.0.1:1234/v1` | single-model; `model` can stay unset |

```json
{
  "provider": "local",
  "model": "llama3.2",
  "base_url": "http://127.0.0.1:11434/v1"
}
```

If the server was started with an API key (llama.cpp's `--api-key`), supply it via `api_key_env` as usual. On a **shared or multi-user machine**, do start the server with a key: an unauthenticated localhost endpoint can be bound by any local process, which would then receive your full conversation content. The engine-branded `ollama` and `vllm` families remain available and behave identically — `local` is the recommended, engine-agnostic choice.

**Verify the setup with `octos doctor`.** For local families it queries the server's `/v1/models` endpoint, reports which models are actually loaded, and warns when your configured `model` isn't among them or when nothing answers on the configured port (listing the common local endpoints to check).

**Tool calling caveat:** the agent loop depends on tool/function calling, and with local servers that is a property of the *model and its chat template*, not of Octos. Use a tool-capable model, and for llama.cpp start the server with `--jinja` so the template's tool support is active. If chat works but tools misbehave, this is the first thing to check.

---

## 4. Fallback & Adaptive Routing

### 4.1 Static Fallback Chain

Configure a priority-ordered fallback chain. If the primary provider fails (401, 403, rate limit, 5xx), the next provider in the chain is tried:

```json
{
  "provider": "moonshot",
  "model": "kimi-k2.5",
  "fallback_models": [
    {
      "provider": "deepseek",
      "model": "deepseek-chat",
      "api_key_env": "DEEPSEEK_API_KEY"
    },
    {
      "provider": "gemini",
      "model": "gemini-2.5-flash",
      "api_key_env": "GEMINI_API_KEY"
    }
  ]
}
```

**Failover rules:**
- 401/403 (authentication errors) → failover immediately (don't retry the same provider)
- 429 (rate limit) / 5xx (server errors) → retry with exponential backoff, then failover
- Circuit breaker: 3 consecutive failures → provider marked degraded

### 4.2 Adaptive Routing

When multiple fallback models are configured, enable adaptive routing to dynamically select the best provider based on real-time metrics:

```json
{
  "adaptive_routing": {
    "enabled": true,
    "latency_threshold_ms": 10000,
    "error_rate_threshold": 0.3,
    "probe_probability": 0.1,
    "probe_interval_secs": 60,
    "failure_threshold": 3
  }
}
```

- **`latency_threshold_ms`** — Providers with average latency above this are penalized (default: 10s)
- **`error_rate_threshold`** — Providers with error rates above this are deprioritized (default: 30%)
- **`probe_probability`** — Fraction of requests sent to non-primary providers as health probes (default: 10%)
- **`probe_interval_secs`** — Minimum time between probes to the same provider (default: 60s)
- **`failure_threshold`** — Consecutive failures before circuit breaker opens (default: 3)

When adaptive routing is enabled, it replaces the static priority chain with dynamic selection based on latency and error rate metrics.

---

## 5. Search API Configuration

The `web_search` tool uses multiple search providers with automatic fallback.

### 5.1 Supported Search Providers

| Provider | Env Variable | Cost | Notes |
|----------|-------------|------|-------|
| DuckDuckGo | *(none)* | Free | Always available, HTML scraping fallback |
| Brave Search | `BRAVE_API_KEY` | Free tier: 2K queries/month | REST API |
| You.com | `YDC_API_KEY` | Paid | Rich JSON results with snippets |
| Keenable | `KEENABLE_API_KEY` | 100,000 free requests/month, then $4 per 1,000 ([pricing](https://docs.keenable.ai/pricing)) | Independent web index; results with page excerpts. Inert while the key is unset or empty |
| Perplexity Sonar | `PERPLEXITY_API_KEY` | Paid | AI-synthesized answers with citations |

### 5.2 Provider Selection

Providers are tried in order: **DuckDuckGo → Brave → You.com → Keenable → Perplexity**. The first provider returning non-empty results wins. If all fail, DuckDuckGo results are returned as fallback.

**Auto-rotate on quota / rate-limit errors** (M8.10b, #578): if the active provider returns a quota-exhaustion or rate-limit error (HTTP 402, 429, or provider-specific error strings), `web_search` rotates to the next configured provider mid-call rather than surfacing the error. This makes the tool robust against quota churn without requiring agent-side retry logic.

To use a specific provider, set its API key:

```bash
export BRAVE_API_KEY="your-brave-key"
# or
export PERPLEXITY_API_KEY="pplx-your-key"
```

### 5.3 Configuring Default Result Count

```
/config set web_search.count 10
```

This persists across sessions and applies to all searches unless the caller explicitly provides a `count`.

### 5.4 Sample Chat Usage

```
User: Search for the latest Rust 1.85 release notes

Bot: [uses web_search tool with query "Rust 1.85 release notes"]
     Here's a summary of what's new in Rust 1.85...
```

---

## 6. Tool Configuration

Tools can be configured at runtime using the `/config` slash command. Settings persist in `{data_dir}/tool_config.json`.

### 6.1 Configurable Tools

| Tool | Setting | Type | Default | Description |
|------|---------|------|---------|-------------|
| `news_digest` | `language` | `"zh"` / `"en"` | `"zh"` | Output language for news digests |
| `news_digest` | `hn_top_stories` | 5-100 | 30 | Hacker News stories to fetch |
| `news_digest` | `max_rss_items` | 5-100 | 30 | Items per RSS feed |
| `news_digest` | `max_deep_fetch_total` | 1-50 | 20 | Total articles to deep-fetch |
| `news_digest` | `max_source_chars` | 1000-50000 | 12000 | Per-source HTML char limit |
| `news_digest` | `max_article_chars` | 1000-50000 | 8000 | Per-article content limit |
| `deep_crawl` | `page_settle_ms` | 500-10000 | 3000 | JS render wait time (ms) |
| `deep_crawl` | `max_output_chars` | 10000-200000 | 50000 | Output truncation limit |
| `web_search` | `count` | 1-10 | 5 | Default number of search results |
| `web_fetch` | `extract_mode` | `"markdown"` / `"text"` | `"markdown"` | Content extraction format |
| `web_fetch` | `max_chars` | 1000-200000 | 50000 | Content size limit |
| `browser` | `action_timeout_secs` | 30-600 | 300 | Per-action timeout |
| `browser` | `idle_timeout_secs` | 60-600 | 300 | Idle session timeout |

### 6.2 In-Chat Config Commands

```
/config                              # Show all tool settings
/config web_search                   # Show web_search settings
/config set web_search.count 10      # Set default result count to 10
/config set news_digest.language en  # Switch news digests to English
/config reset web_search.count       # Reset to default (5)
```

### 6.3 Priority Order

Setting values are resolved in this order (highest priority first):
1. Explicit per-call arguments (tool invocation parameters)
2. `/config` overrides (stored in `tool_config.json`)
3. Hardcoded defaults

---

## 7. Tool Policies

Tool policies control which tools the agent can use. They can be set globally, per-provider, or per-context.

### 7.1 Global Policy

```json
{
  "tool_policy": {
    "allow": ["group:fs", "group:search", "web_search"],
    "deny": ["shell", "spawn"]
  }
}
```

- **`allow`** — If non-empty, only these tools are permitted. If empty, all tools are allowed.
- **`deny`** — These tools are always blocked. **Deny wins over allow.**

### 7.2 Named Groups

Source of truth: `TOOL_GROUPS` in `crates/octos-agent/src/tools/policy.rs:154-223`. The exact tool list:

| Group | Expands To |
|-------|-----------|
| `group:fs` | `read_file`, `write_file`, `edit_file`, `diff_edit` |
| `group:runtime` | `shell` |
| `group:web` | `web_search`, `web_fetch`, `browser` |
| `group:search` | `glob`, `grep`, `list_dir` |
| `group:sessions` | `spawn` |
| `group:memory` | `recall_memory`, `save_memory` |
| `group:research` | `deep_search`, `synthesize_research`, `deep_crawl` |
| `group:admin` | `manage_skills`, `configure_tool`, `model_check` |
| `group:media` | `mofa_comic`, `mofa_slides`, `mofa_infographic`, `mofa_cards`, `fm_tts`, `fm_voice_list` |
| `group:delegated` | `delegate_task`, `spawn`, `send_message`, `message`, `save_memory`, `execute_code` — the canonical deny list every delegated child receives. Adding it to a child's deny list closes re-delegation, background-spawn, user-messaging, memory writes, and arbitrary code execution all at once. |

Robot-tier groups under `group:robot:*` are documented in the robotics architecture (`docs/OCTOS_ROBOTICS_ARCHITECTURE.md`) and resolved by `robot_groups::group_covers_tool` rather than `TOOL_GROUPS`.

### 7.3 Wildcard Matching

Suffix `*` matches prefixes:

```json
{
  "tool_policy": {
    "deny": ["web_*"]
  }
}
```

This denies `web_search`, `web_fetch`, etc.

### 7.4 Per-Provider Policies

Different tool sets for different LLM models:

```json
{
  "tool_policy_by_provider": {
    "openai/gpt-4o-mini": {
      "deny": ["shell", "write_file"]
    },
    "gemini": {
      "deny": ["diff_edit"]
    }
  }
}
```

Model-specific keys (e.g., `openai/gpt-4o-mini`) take priority over provider-level keys (e.g., `gemini`).

### 7.5 Tag-Based Filtering

Use `context_filter` to restrict tools to specific tags:

```json
{
  "context_filter": ["gateway"]
}
```

Only tools tagged with at least one matching tag are available. Tools with no tags always pass (they are "universal").

---

## 8. Profile Management

Profiles are bot instances managed through the admin dashboard or API. Each profile has its own configuration, data directory, and gateway process.

### 8.1 Creating a Profile

#### Via Dashboard

1. Click "New Profile" on the dashboard
2. Fill in: ID (slug), display name, provider, model, API key env var
3. Add channels (Telegram token, WhatsApp bridge URL, etc.)
4. Set system prompt
5. Click "Create"

#### Via Admin API

```bash
curl -X POST http://localhost:50080/api/admin/profiles \
  -H "Content-Type: application/json" \
  -d '{
    "id": "my-bot",
    "name": "My Bot",
    "enabled": false,
    "config": {
      "provider": "moonshot",
      "model": "kimi-k2.5",
      "api_key_env": "KIMI_API_KEY",
      "gateway": {
        "channels": [
          {"type": "telegram", "allowed_senders": ["123456789"]}
        ],
        "system_prompt": "You are a helpful assistant."
      }
    }
  }'
```

#### Explicit chat → profile routing (#1506)

A gateway channel entry can pin specific chats to a specific profile with
`chat_profile_map` (and, on Discord, `guild_profile_map`) in its `settings`:

```json
{"type": "telegram",
 "settings": {"chat_profile_map": {"-1001234567890": "work-bot"}}}
```

```json
{"type": "discord",
 "settings": {"chat_profile_map": {"123456789012345678": "work-bot"},
              "guild_profile_map": {"987654321098765432": "guild-bot"}}}
```

Semantics:

- **Routing is by chat, not by sender.** Ordinary Telegram messages and
  callback-query button presses take the same authoritative route. On
  Discord a channel-id hit wins over the guild fallback.
- **No map hit = legacy behavior.** The gateway's existing single-profile
  routing applies unchanged; sessions, workspaces, and memory stay
  per-profile isolated (a chat routed to another profile never shares
  session history with the default one).
- **A mapped target must resolve.** If the mapped profile is missing or its
  runtime cannot be built, the message is **dropped and logged** (the sender
  gets no reply) — it is never silently delivered to the default profile.
  Fix the mapping or register the profile. The same refusal applies when a
  Discord thread-parent channel lookup fails while a `chat_profile_map`
  entry exists (an empty or guild-only map skips that lookup entirely).
- **Malformed maps are config errors** at channel startup (non-object,
  non-string or empty ids), not silent no-ops.
- **Same chat, different instances:** the maps live in each channel entry's
  own settings, so two bot instances can route the same chat id to two
  different profiles. There is no global map to conflict with; per-entry
  settings are the whole precedence story.

Migration: existing entries need no change (absent maps parse as empty).
Adding a map only affects messages arriving after the channel restarts.

### 8.2 Profile Lifecycle (Start / Stop / Restart)

#### Via Dashboard

Use the Start / Stop / Restart buttons on each profile card.

#### Via Admin API

```bash
# Start a profile's gateway
curl -X POST http://localhost:50080/api/admin/profiles/my-bot/start

# Stop a profile's gateway
curl -X POST http://localhost:50080/api/admin/profiles/my-bot/stop

# Restart (stop + start)
curl -X POST http://localhost:50080/api/admin/profiles/my-bot/restart

# Check status
curl http://localhost:50080/api/admin/profiles/my-bot/status
```

**Start validation:** The start endpoint validates that an LLM provider is configured before launching the gateway. If the provider or API key is missing, it returns an error.

### 8.3 Updating a Profile

Updates use **JSON merge** — only the fields you include are modified. All other fields are preserved.

```bash
curl -X PUT http://localhost:50080/api/admin/profiles/my-bot \
  -H "Content-Type: application/json" \
  -d '{
    "name": "Updated Bot Name",
    "config": {
      "model": "kimi-k2.5",
      "fallback_models": [
        {"provider": "deepseek", "model": "deepseek-chat"}
      ]
    }
  }'
```

### 8.4 Deleting a Profile

```bash
curl -X DELETE http://localhost:50080/api/admin/profiles/my-bot
```

This stops the gateway process (if running) and cascades to all sub-accounts.

### 8.5 Viewing Logs

```bash
# Gateway subprocess SSE log stream (real-time)
curl http://localhost:50080/api/admin/profiles/my-bot/logs

# Main daemon SSE log stream with initial replay and optional filters
curl -H "Authorization: Bearer $OCTOS_ADMIN_TOKEN" \
  'http://localhost:50080/api/admin/serve/logs?tail_n=200&grep=.*error.*'

# Provider metrics
curl http://localhost:50080/api/admin/profiles/my-bot/metrics
```

### 8.6 API Overview Endpoint

```bash
# Get summary of all profiles
curl http://localhost:50080/api/admin/overview
```

Returns total count, running/stopped counts, and status of each profile.

### 8.7 Testing a Provider

Before deploying, test a provider configuration:

```bash
curl -X POST http://localhost:50080/api/admin/test-provider \
  -H "Content-Type: application/json" \
  -d '{
    "provider": "moonshot",
    "model": "kimi-k2.5",
    "api_key_env": "KIMI_API_KEY"
  }'
```

Returns success/failure and the provider's response.

---

## 9. Sub-Account Management

Sub-accounts are child bot instances that inherit their parent profile's LLM provider configuration but have their own data directory (memory, sessions, skills) and messaging channels.

### 9.1 How Sub-Accounts Work

- **Inherits from parent:** LLM provider, model, API keys, fallback chain
- **Has its own:** Data directory, sessions, memory, skills, system prompt, channels
- **ID format:** `{parent-id}--{slug}` (e.g., `dspfac--work-bot`)
- **Managed via:** The `manage_account` tool (available in-chat) or the admin API

### 9.2 In-Chat Sub-Account Management

The `account-manager` bundled skill provides the `manage_account` tool. Users can manage sub-accounts by chatting with their bot naturally:

#### List Sub-Accounts

```
User: Show me all my sub-accounts

Bot: [uses manage_account tool with action="list"]
     Here are your sub-accounts:
     1. work-bot (dspfac--work-bot) - Running
     2. news-bot (dspfac--news-bot) - Stopped
```

#### Create a Sub-Account

```
User: Create a new sub-account called "coding assistant" with the system prompt
      "You are a coding expert specializing in Rust and Python."
      Connect it to Telegram with token 123:ABC...

Bot: [uses manage_account tool with action="create"]
     Created sub-account "coding assistant" (dspfac--coding-assistant).
     Telegram channel configured. Starting...
```

#### Start / Stop / Restart

```
User: Stop the work-bot sub-account
Bot: [uses manage_account with action="stop", sub_account_id="dspfac--work-bot"]
     Stopped work-bot.

User: Restart the news-bot
Bot: [uses manage_account with action="restart", sub_account_id="dspfac--news-bot"]
     Restarted news-bot.
```

#### Update Configuration

```
User: Update my work-bot to only allow messages from Telegram user 5460262597

Bot: [uses manage_account with action="update", sub_account_id="dspfac--work-bot",
      telegram_senders="5460262597"]
     Updated work-bot: Telegram sender whitelist set to [5460262597].
```

#### Delete a Sub-Account

```
User: Delete the old-bot sub-account

Bot: [uses manage_account with action="delete", sub_account_id="dspfac--old-bot"]
     Deleted sub-account old-bot and all its data.
```

#### Get Sub-Account Info

```
User: Show me details about the work-bot

Bot: [uses manage_account with action="info", sub_account_id="dspfac--work-bot"]
     work-bot (dspfac--work-bot):
     - Status: Running
     - Channels: Telegram (allowed: 5460262597)
     - System prompt: "You are a work assistant."
```

---

## 10. In-Chat Provider Management

The `switch_model` tool allows users to list available LLM providers and switch models at runtime through natural conversation. This tool is only available in gateway mode.

### 10.1 List Available Providers

```
User: What models are available?

Bot: [uses switch_model tool with action="list"]
     Current model: moonshot/kimi-k2.5

     Available providers:
       - anthropic (default: claude-sonnet-4-20250514) [ready]
       - openai (default: gpt-4o) [ready]
       - deepseek (default: deepseek-chat) [ready]
       - gemini (default: gemini-2.5-flash) [ready]
       - moonshot (default: kimi-k2.5) [ready] [aliases: kimi]
       - ollama (default: llama3.2) [no key needed]
       ...

     Configured fallback models:
       - deepseek/deepseek-chat
```

### 10.2 Switch Models

```
User: Switch to deepseek-chat

Bot: [uses switch_model tool with action="switch", model="deepseek-chat"]
     Switched to deepseek/deepseek-chat.
     Previous model (moonshot/kimi-k2.5) is kept as fallback.
```

```
User: Use GPT-4o instead

Bot: [uses switch_model tool with action="switch", model="gpt-4o"]
     Switched to openai/gpt-4o.
     Previous model (moonshot/kimi-k2.5) is kept as fallback.
```

### 10.3 How Fallback Works

When you switch models, the previous model automatically becomes a fallback:
- If the new model fails (rate limit, server error), requests automatically fall back to the original model
- The fallback uses the existing `ProviderChain` circuit breaker (3 consecutive failures triggers failover)
- The chain is always flat: `[new_model, original_model]` — repeated switches don't nest

### 10.4 Custom Provider Settings

```
User: Switch to a model at my custom endpoint

Bot: [uses switch_model with action="switch", model="my-model",
      provider="openai", base_url="https://my-endpoint.com/v1",
      api_key_env="MY_API_KEY"]
     Switched to openai/my-model.
```

### 10.5 Persistence

Model switches are persisted to the profile JSON file. On gateway restart, the bot starts with the last-selected model.

---

## 11. In-Chat Features & Commands

### 11.1 Slash Commands

| Command | Description |
|---------|-------------|
| `/new` | Clear the current session's history (same as `/clear`) |
| `/new <name>` | Switch to — or create — a named session (`/new slides <name>` / `/new site <preset>` scaffold project sessions) |
| `/config` | View and modify tool configuration (see [Section 6](#6-tool-configuration)) |
| `/exit`, `/quit`, `:q` | Exit chat (CLI mode only) |

### 11.2 Session Management

Each channel:chat_id pair maintains its own session (conversation history).

- **Session persistence:** JSONL files in `.octos/sessions/`
- **Max history:** Configurable via `gateway.max_history` (default: 50 messages)
- **Named sessions:** `/new <name>` switches to — or creates — a named session; bare `/new` clears history like `/clear`. If a background seal was interrupted — the history sits in sealed segments with no active file — the session self-heals: opening it, or `/new <name>` on a gateway, rebuilds the active file from the sealed segments and resumes the history instead of starting empty.
- **Internally-forked child sessions** (e.g. background spawns) carry a `parent_key` field linking them to their origin — user-created named sessions do not.
- **Context compaction:** Three-tier (M8.5) — working / cold / archived. When the conversation exceeds the LLM's context window, older messages are summarized to first lines (tool arguments stripped) and the oldest are pushed into the entity bank as long-term memory.
- **Sticky `thread_id` and `committed_seq` (M8.10)** — every session has a stable `thread_id` that is bound before the first streamed event and carried on subsequent UI Protocol updates. Terminal events include `committed_seq` — the durable history sequence number of the final write — so a web client can replay deterministically after reconnect. See [SESSION_EVENT_ARCHITECTURE.md](./SESSION_EVENT_ARCHITECTURE.md).
- **Structured resume (M8.6)** — when a worktree is missing or a sub-agent fails, the supervisor refuses to silently drop the turn and re-engages the LLM with a structured-resume payload describing the failure.

### 11.3 Memory System

The agent maintains long-term memory across sessions:

- **`MEMORY.md`** — Persistent notes, always loaded into context
- **Daily notes** — `.octos/memory/YYYY-MM-DD.md`, auto-created
- **Recent memory** — Last 7 days of daily notes included in context
- **Episodes** — Task completion summaries stored in `episodes.redb`

```
User: Remember that I prefer Python for scripts and Rust for systems work.

Bot: I've noted that in memory.
     [writes to MEMORY.md]
```

### 11.4 Cron Jobs (Scheduled Tasks)

The agent can schedule recurring tasks using the `cron` tool:

```
User: Schedule a daily news digest at 8am Beijing time

Bot: [uses cron tool]
     Created cron job "daily-news" running at 8:00 AM Asia/Shanghai every day.
     Expression: 0 0 8 * * * *
```

```
User: Show my scheduled jobs

Bot: [uses cron tool with action="list"]
     Active cron jobs:
     1. daily-news — "Generate news digest" — 0 0 8 * * * * (Asia/Shanghai) — enabled
```

Cron jobs can also be managed via CLI:

```bash
octos cron list                              # List active jobs
octos cron list --all                        # Include disabled
octos cron add --name "report" --message "Generate daily report" --cron "0 0 9 * * * *"
octos cron add --name "check" --message "Check status" --every 3600
octos cron remove <job-id>
octos cron enable <job-id>
octos cron enable <job-id> --disable
```

### 11.5 Multi-Turn Tool Use

The agent can use multiple tools in sequence within a single response:

```
User: Find all Python files in the project, then search for TODO comments

Bot: [uses glob tool to find *.py files]
     [uses grep tool to search for TODO]
     Found 12 Python files with 5 TODO comments:
     - src/main.py:42: # TODO: add error handling
     ...
```

### 11.6 File Operations

```
User: Read the config file at /etc/nginx/nginx.conf

Bot: [uses read_file tool]
     Here's the contents of nginx.conf:
     ...
```

```
User: Create a new Python script that fetches weather data

Bot: [uses write_file tool]
     Created weather.py with the following contents...
```

### 11.7 Shell Commands

```
User: Run the test suite

Bot: [uses shell tool: cargo test --workspace]
     All 464 tests passed.
```

### 11.8 Web Browsing

```
User: Open https://example.com and take a screenshot

Bot: [uses browser tool to navigate and screenshot]
     Here's the screenshot of example.com...
```

### 11.9 Spawning Sub-Agents and Swarms

There are three sub-agent surfaces:

| Tool / API | Shape | Output handling |
|---|---|---|
| `spawn` (`mode: "sync"`) | One child, parent blocks | Inline in same turn |
| `spawn` (`mode: "background"`) | One child, parent continues | New inbound message via gateway |
| `delegate` | One scoped child, parent blocks | Summary inline + transcript file (M8.7 sub-agent output router) |
| `/api/swarm/dispatch` | N parallel sub-agents | Aggregated artifacts, validator-gated, per-dispatch ledger |

```
User: Research this topic in depth using a sub-agent

Bot: [uses spawn tool to create a sub-agent with the research task]
     The sub-agent found the following...
```

Sub-agents can use different LLM models via `sub_providers`:

```json
{
  "sub_providers": [
    {
      "key": "cheap",
      "provider": "deepseek",
      "model": "deepseek-chat",
      "description": "Fast model for simple tasks"
    }
  ]
}
```

**Sub-agent output router (M8.7)**: long sub-agent transcripts are summarized by `AgentSummaryGenerator` and the compact summary is surfaced in parent context, while the full transcript is persisted to disk for later inspection. This keeps parent context small even when delegating large research tasks.

**Swarm dispatch**: for fan-out workloads use the swarm API instead of multiple spawns. A swarm dispatch fans a contract to N sub-agents, aggregates artifacts, runs them through a validator, and rolls cost up to the parent. State persisted at `crates/octos-swarm/src/persistence.rs`; ledger at `crates/octos-swarm/src/ledger.rs`.

**`spawn_only` skill tools auto-route to background**: any plugin tool whose manifest declares `spawn_only: true` is intercepted at the execution layer (`crates/octos-agent/src/agent/execution.rs`) and forced into background mode regardless of caller intent. The agent gets an immediate "task started" acknowledgement, and the result is delivered later as a new inbound message. Sub-agents cannot spawn further sub-agents (deny-wins via `group:delegated`).

### 11.10 Message Queue Modes

When a user sends messages while the agent is processing:

- **`followup`**: Queued messages are processed one at a time (FIFO)
- **`collect`** (default): Messages from the same session are concatenated and processed as one
- **`steer`**: Apply queued messages as a steer/redirect to the in-flight turn
- **`interrupt`**: Cancel the in-flight turn and start a new one
- **`speculative`**: Run a parallel speculative turn while the in-flight one finishes; return whichever completes first

```json
{
  "gateway": {
    "queue_mode": "collect"
  }
}
```

### 11.10a Background Tasks

`spawn_only` skill tools (long-running research, deep crawls, voice-clone training, etc.) run as background tasks under the per-profile `task_supervisor`. Users can:

- Receive progress as periodic plugin protocol v2 events surfaced through UI Protocol task/progress updates
- Inspect outstanding background work with the `check_background_tasks` tool
- Get terminal status via the UI Protocol session/task event stream — the supervisor commits a terminal event with `committed_seq` (#629) so the dashboard updates deterministically once the work is durable

**Fleet stability** (#610): `spawn`, pipeline fan-out, and swarm dispatch share a global concurrency cap so a runaway agent cannot exhaust runner CPU/memory. Orphan tasks (whose owning session has terminated) are reaped by `task_supervisor`.

**Runtime failure recovery** (M8.9): if a `spawn_only` task fails, the supervisor re-engages the LLM with a structured-resume payload describing the failure — the turn is not silently dropped.

### 11.11 Heartbeat

The heartbeat service reads `.octos/HEARTBEAT.md` every 30 minutes and sends its content to the agent. Use it for background task instructions:

```markdown
<!-- .octos/HEARTBEAT.md -->
Check for new issues in the GitHub repo and summarize any urgent ones.
```

---

## 12. Bundled App Skills

Bundled app skills ship as compiled binaries alongside the `octos` binary. On gateway startup they are written into `<octos_home>/bundled-app-skills/<name>/`, while operator or user customizations are installed into the active profile's `~/.octos/profiles/<profile>/data/skills/` directory so a re-deploy never overwrites them. The full list lives in `BUNDLED_APP_SKILLS` (`crates/octos-agent/src/bundled_app_skills.rs`):

> **Bundled (auto-installed):** news, deep-search, deep-crawl, send-email, account-manager, time (binary `clock`), weather, smart-home, skill-evolve. Plus the platform-skill `voice`.

Sections 12.8 (WeChat Bridge) and 12.11 (Harness Starters) below describe **workspace example crates** under `crates/app-skills/` that are *not* in `BUNDLED_APP_SKILLS` — they ship in the source tree as templates / transport helpers, not as auto-installed runtime skills.

### 12.1 News Fetch

**Tool name:** `news_fetch`
**Always active:** Yes (automatically included in every conversation)

Fetches raw news headlines and full article content from Google News RSS, Hacker News API, Yahoo News, Substack, and Medium. The tool returns raw data — the agent synthesizes it into a formatted digest.

#### Parameters

| Parameter | Type | Default | Description |
|-----------|------|---------|-------------|
| `categories` | array of strings | all | News categories to fetch |
| `language` | `"zh"` / `"en"` | `"zh"` | Language for the output digest |

**Available categories:** `politics`, `world` / `international`, `business` / `commerce`, `technology` / `tech`, `science`, `entertainment` / `social`, `health`, `sports`

#### Sample Chat Usage

```
User: Give me today's tech and world news in English

Bot: [uses news_fetch with categories=["tech", "world"], language="en"]
     📰 Tech News:
     1. AI startup raises $500M in Series C funding...
     2. New quantum computing breakthrough at MIT...

     🌍 World News:
     1. EU passes new digital regulations...
     ...
```

```
User: 请生成今日新闻速递

Bot: [uses news_fetch with language="zh"]
     📰 今日新闻速递

     🔬 科技:
     1. OpenAI发布新模型...

     💼 商业:
     ...
```

#### Cron Scheduling

```
User: Schedule a daily news digest at 8am Shanghai time

Bot: [creates cron job]
     Done! I'll send a news digest every morning at 8:00 AM (Asia/Shanghai).
```

#### Configuration

```
/config set news_digest.language en          # English output
/config set news_digest.hn_top_stories 50    # Fetch 50 HN stories
/config set news_digest.max_deep_fetch_total 30  # Deep-fetch 30 articles
```

---

### 12.2 Deep Search

**Tool name:** `deep_search`
**Timeout:** 600 seconds (10 minutes)

Multi-round web research tool. Performs iterative searches across multiple angles, parallel page crawling, reference chasing, and generates structured reports.

#### Parameters

| Parameter | Type | Default | Description |
|-----------|------|---------|-------------|
| `query` | string | *(required)* | Research topic or question |
| `depth` | 1-3 | 2 | Research depth level |
| `max_results` | 1-10 | 8 | Results per search round |
| `search_engine` | string | auto | `perplexity`, `duckduckgo`, `brave`, `you` |

**Depth levels:**
- **1 (Quick):** Single search round + crawl, ~1 minute, up to 10 pages
- **2 (Standard):** 3 search rounds + reference chasing, ~3 minutes, up to 30 pages
- **3 (Thorough):** 5 search rounds + aggressive link chasing, ~5 minutes, up to 50 pages

#### Output Files

Results are saved to `./research/<query-slug>/`:
- `_report.md` — Structured research report
- `_search_results.md` — Combined raw search results
- `01_<domain>.md`, `02_<domain>.md`, etc. — Full page content

#### Required Environment Variables

At least one: `PERPLEXITY_API_KEY` (preferred), `BRAVE_API_KEY`, or `YDC_API_KEY`. Falls back to DuckDuckGo if none is set.

#### Sample Chat Usage

```
User: Research the current state of AI regulations worldwide

Bot: [uses deep_search with query="AI regulations worldwide 2026", depth=2]
     🔍 Deep Research Report: AI Regulations Worldwide

     ## Summary
     AI regulation varies significantly by region...

     ## Key Findings
     1. **EU AI Act** — Entered into force in 2024...
     2. **US Executive Order** — ...
     3. **China's approach** — ...

     ## Sources
     - [EU AI Act official text](...)
     - [Congressional Research Service](...)
     ...

     Full report saved to: ./research/ai-regulations-worldwide-2026/
```

```
User: Do a quick search on Rust async runtime comparison

Bot: [uses deep_search with query="Rust async runtime comparison tokio vs async-std",
      depth=1]
     Quick research findings:
     - **Tokio** is the most widely used (90%+ of ecosystem)...
```

---

### 12.3 Deep Crawl

**Tool name:** `deep_crawl`
**Requires:** Google Chrome/Chromium in PATH

Recursively crawls a website using headless Chrome via CDP (Chrome DevTools Protocol). Renders JavaScript, follows same-origin links via BFS, extracts clean text from each page.

#### Parameters

| Parameter | Type | Default | Description |
|-----------|------|---------|-------------|
| `url` | string | *(required)* | Starting URL |
| `max_depth` | integer 1-10 | *(required)* | Maximum link-following depth — the tool prompts the LLM to ask the user before calling |
| `max_pages` | integer 1-100 | *(required)* | Maximum pages to crawl — the tool prompts the LLM to ask the user before calling |
| `path_prefix` | string | none | Only follow links with this path prefix |

#### Output

Saves crawled pages to `crawl-<hostname>/` directory:
- `000_index.md` — Landing page
- `001_docs_install.md` — First discovered page
- `002_...` — etc.

#### Sample Chat Usage

```
User: Crawl the Rust documentation at docs.rs/tokio, limit to the guide section

Bot: [uses deep_crawl with url="https://docs.rs/tokio/latest/tokio/",
      max_depth=3, max_pages=30, path_prefix="/tokio/"]
     Crawled 28 pages from docs.rs/tokio:

     Sitemap:
     - /tokio/ (index)
     - /tokio/runtime/ (runtime module)
     - /tokio/sync/ (synchronization primitives)
     ...

     Full content saved to: crawl-docs.rs/
```

```
User: Crawl my company's documentation site

Bot: [uses deep_crawl with url="https://docs.example.com", max_depth=4, max_pages=100]
     Crawled 87 pages. Content saved to crawl-docs.example.com/
```

#### Configuration

```
/config set deep_crawl.page_settle_ms 5000      # Wait 5s for JS rendering
/config set deep_crawl.max_output_chars 100000   # Larger output limit
```

---

### 12.4 Send Email

**Tool name:** `send_email`

Sends emails via SMTP or Feishu/Lark Mail API.

#### Parameters

| Parameter | Type | Default | Description |
|-----------|------|---------|-------------|
| `to` | string | *(required)* | Recipient email address |
| `subject` | string | *(required)* | Email subject |
| `body` | string | *(required)* | Email body (plain text or HTML) |
| `provider` | `"smtp"` / `"feishu"` | auto | Auto-detected from available env vars |
| `html` | boolean | false | Treat body as HTML |
| `attachments` | array | none | File attachments (SMTP only) |

#### SMTP Environment Variables

```bash
export SMTP_HOST="smtp.gmail.com"
export SMTP_PORT="465"
export SMTP_USERNAME="your-email@gmail.com"
export SMTP_PASSWORD="your-app-password"
export SMTP_FROM="your-email@gmail.com"
```

#### Feishu Mail Environment Variables

```bash
export LARK_APP_ID="cli_..."
export LARK_APP_SECRET="..."
export LARK_FROM_ADDRESS="your-feishu-email@company.com"
# Optional: LARK_REGION="global" for larksuite.com (default: feishu.cn)
```

#### Sample Chat Usage

```
User: Send an email to john@example.com with the subject "Meeting Notes"
      and include today's meeting summary

Bot: [uses send_email tool]
     Email sent to john@example.com with subject "Meeting Notes".
```

```
User: Send an HTML newsletter to newsletter@example.com

Bot: [uses send_email with html=true]
     Sent HTML email to newsletter@example.com.
```

```
User: Email the report.pdf to the team lead

Bot: [uses send_email with attachments=[{path: "/path/to/report.pdf"}]]
     Sent email with attachment report.pdf to team-lead@example.com.
```

---

### 12.5 Account Manager

**Tool name:** `manage_account`

Manages sub-accounts under the current profile. See [Section 9](#9-sub-account-management) for detailed usage and examples.

#### Actions

| Action | Description |
|--------|-------------|
| `list` | List all sub-accounts |
| `create` | Create a new sub-account |
| `update` | Update sub-account settings |
| `delete` | Delete a sub-account |
| `info` | Get detailed sub-account info |
| `start` | Start the sub-account's gateway |
| `stop` | Stop the sub-account's gateway |
| `restart` | Restart the sub-account's gateway |

#### Sample Chat Usage

```
User: Create a sub-account for my work team with a Telegram bot

Bot: [uses manage_account with action="create", name="work team",
      system_prompt="You are a work assistant for the engineering team.",
      telegram_token="123:ABC...", enable=true]
     Created sub-account "work team" (mybot--work-team) and started it.
     Telegram bot is now active.
```

---

### 12.6 Clock

**Tool name:** `get_time`
**Timeout:** 5 seconds
**Requires network:** No
**Context-triggered:** Activated when conversation mentions "time", "clock", "what time", "几点", "现在时间"

Returns current date, time, day of week, and UTC offset for any timezone.

#### Parameters

| Parameter | Type | Default | Description |
|-----------|------|---------|-------------|
| `timezone` | string | server local | IANA timezone name |

**Common timezones:** `UTC`, `US/Eastern`, `US/Central`, `US/Pacific`, `Europe/London`, `Europe/Paris`, `Europe/Stockholm`, `Europe/Berlin`, `Asia/Shanghai`, `Asia/Tokyo`, `Asia/Seoul`, `Asia/Singapore`, `Australia/Sydney`

#### Sample Chat Usage

```
User: What time is it in Tokyo?

Bot: [uses get_time with timezone="Asia/Tokyo"]
     It's currently 2:30 PM on Thursday, March 6, 2026 in Tokyo (JST, UTC+9).
```

```
User: 现在纽约几点？

Bot: [uses get_time with timezone="US/Eastern"]
     纽约现在是凌晨12:30，2026年3月6日，星期五 (EST, UTC-5)。
```

---

### 12.7 Weather

**Tools:** `get_weather`, `get_forecast`
**Timeout:** 15 seconds
**API:** Open-Meteo (free, no API key required)
**Context-triggered:** Activated when conversation mentions "weather", "forecast", "temperature", "天气", "气温"

#### get_weather Parameters

| Parameter | Type | Default | Description |
|-----------|------|---------|-------------|
| `city` | string | *(required)* | City name in English, optionally with country |

#### get_forecast Parameters

| Parameter | Type | Default | Description |
|-----------|------|---------|-------------|
| `city` | string | *(required)* | City name in English |
| `days` | 1-16 | 7 | Forecast days |

**Note:** Always use English city names. Non-English names should be translated (e.g., "北京" → "Beijing").

#### Sample Chat Usage

```
User: What's the weather like in Paris?

Bot: [uses get_weather with city="Paris"]
     Current weather in Paris:
     🌤 Partly cloudy, 12°C
     💧 Humidity: 65%
     💨 Wind: 15 km/h NW
```

```
User: 上海未来一周天气怎么样？

Bot: [uses get_forecast with city="Shanghai", days=7]
     上海未来7天天气预报：

     周四 3/6: ☁ 8°C / 14°C — 多云
     周五 3/7: 🌧 6°C / 11°C — 小雨
     周六 3/8: ☀ 7°C / 16°C — 晴
     ...
```

```
User: Will it rain in New York this weekend?

Bot: [uses get_forecast with city="New York, US", days=5]
     Looking at the New York forecast:
     - Saturday: 30% chance of rain, 8°C/15°C
     - Sunday: Clear skies, 10°C/18°C
     Looks like Saturday might have some light rain, but Sunday should be clear!
```

### 12.8 WeChat Bridge

**Binary:** `wechat-bridge`

WebSocket bridge for WeChat personal accounts. Connects to the WeChat client via WebSocket and forwards messages to the gateway.

### 12.9 Smart Home

**Tools:** `smart_home_list_devices`, `smart_home_control_device`
**Timeout:** 10 seconds
**Requires:** A bridge configured for the profile first (Settings → Smart Home)
**Context-triggered:** Activated when conversation mentions "smart home", "device", "light", "thermostat", "智能家居", "开灯", "关灯", "空调", "窗帘"

Lists and controls smart-home devices (lights, thermostats, curtains, speakers, etc.) through the bridge configured for the active profile (e.g. Home Assistant). Reads the bridge URL and token directly from the profile — does not proxy through the running gateway. Camera video streaming stays a human-facing, WebSocket-only feature in octos-web and is not exposed to the agent.

#### smart_home_list_devices Parameters

| Parameter | Type | Default | Description |
|-----------|------|---------|-------------|
| `room` | string | *(none)* | Optional room name filter (case-insensitive) |

#### smart_home_control_device Parameters

| Parameter | Type | Default | Description |
|-----------|------|---------|-------------|
| `device_id` | string | *(required)* | Target device ID, as returned by `smart_home_list_devices` |
| `params` | object | *(required)* | Command fields, e.g. `{"on": true}`, `{"brightness": 80}`, `{"temperature": 22}` |

#### Sample Chat Usage

```
User: What smart home devices do I have in the living room?

Bot: [uses smart_home_list_devices with room="living room"]
     Living Room Lamp (id: lamp_1, light) — on | brightness: 80
     Living Room AC (id: ac_1, thermostat) — on | temperature: 24
```

```
User: 把客厅的灯调暗一点

Bot: [uses smart_home_control_device with device_id="lamp_1", params={"brightness": 30}]
     Sent to lamp_1: brightness=30
```

### 12.10 Skill Evolve

**Binary:** `skill-evolve`
**Tool:** `skill_evolve` (single tool, foreground — not `spawn_only`)

Manages **skill-evolution patches** that the runtime auto-generates whenever a plugin tool fails. Patches are proposed edits to a skill's `SKILL.md` that would have prevented the failure (clarified argument descriptions, missing trigger keywords, etc.). The agent invokes `skill_evolve` to inspect and act on the queue.

`action` field selects the operation:

| action | Effect |
|---|---|
| `list` | Show pending patches across all skills |
| `apply` | Apply a queued patch to its target `SKILL.md` |
| `discard` | Drop a queued patch without applying |
| `consolidate` | Fold multiple related patches into a single edit |

Patches are reviewed/applied through this tool — the skill does not self-modify silently. Useful when adapting a starter template to a specific deployment, or when a long-running deep-search session generated repeated friction-pattern feedback.

### 12.11 Harness Starters

Four starter-template skills under `crates/app-skills/harness-starter-{audio, coding, generic, report}/`. Each is a working example of a harnessed skill (with the contract tests, manifest, and SKILL.md) that you can copy and adapt for a custom domain skill:

- `harness-starter-generic` — minimal echo-style harness for any text task
- `harness-starter-coding` — code-task harness with worktree integration
- `harness-starter-report` — report-generation harness with artifact production
- `harness-starter-audio` — audio-task harness with attachment validation

These are intended as templates — the `SKILL.md` for each says "Replace with a real ... when adapting the starter." See [docs/app-skill-dev-guide.md](./app-skill-dev-guide.md) for the full skill development guide.

---

## 13. Platform Skills (ASR/TTS)

Platform skills are server-level voice tools. Transcription can use a dedicated
batch-ASR service through `ASR_API_URL`, with OMiniX as the backward-compatible
fallback. Preset-voice synthesis and model management continue to use OMiniX on
Apple Silicon.

### 13.1 Prerequisites

- Apple Silicon Mac when using OMiniX-backed ASR or local TTS
- For ASR, either a compatible service configured with `ASR_API_URL`, or an
  OMiniX API server with `Qwen3-ASR-1.7B-8bit`
- For local TTS, an OMiniX API server with
  `Qwen3-TTS-12Hz-1.7B-CustomVoice-8bit`

### 13.2 Managing OminiX via Dashboard

The dashboard provides controls for:
- Starting/stopping the OminiX engine
- Viewing logs
- Downloading/removing models
- Checking service health

Or via admin API:

```bash
# Start OminiX
curl -X POST http://localhost:50080/api/admin/platform-skills/ominix-api/start

# Check health
curl http://localhost:50080/api/admin/platform-skills/asr/health

# Download a model
curl -X POST http://localhost:50080/api/admin/platform-skills/ominix-api/models/download \
  -H "Content-Type: application/json" \
  -d '{"model_id": "Qwen3-ASR-1.7B-8bit"}'

# View logs
curl http://localhost:50080/api/admin/platform-skills/ominix-api/logs?lines=100
```

### 13.3 Voice Transcription (`voice_transcribe`)

Transcribes audio files to text.

Set `ASR_API_URL` to the service base URL before starting `octos serve` or
`octos gateway` to route AppUI voice turns, gateway voice messages, and the
`voice_transcribe` tool to a dedicated ASR service:

```bash
ASR_API_URL=http://127.0.0.1:8091 octos serve --port 50080
```

The service must accept `POST /v1/audio/transcriptions` with JSON fields
`file` (base64 audio), optional `language`, and `response_format`. It must
return JSON containing a string `text` field. A successful empty `text` is
treated as a no-speech rejection. Octos probes `GET /health` for readiness;
services without that route may return `404` or `405`. If `ASR_API_URL` is
unset or blank, Octos uses the existing OMiniX ASR route.

| Parameter | Type | Default | Description |
|-----------|------|---------|-------------|
| `audio_path` | string | *(required)* | Absolute path to audio file (WAV, OGG, MP3, FLAC, M4A) |
| `language` | string | `"Chinese"` | `"Chinese"`, `"English"`, `"Japanese"`, `"Korean"`, `"Cantonese"` |

```
User: Transcribe this audio file /tmp/meeting.wav

Bot: [uses voice_transcribe with audio_path="/tmp/meeting.wav", language="Chinese"]
     Transcription:
     "大家好，今天的会议主要讨论三个议题..."
```

### 13.4 Voice Synthesis (`voice_synthesize`)

Converts text to speech using preset voices.

| Parameter | Type | Default | Description |
|-----------|------|---------|-------------|
| `text` | string | *(required)* | Text to synthesize |
| `output_path` | string | `/tmp/octos_tts_<ts>.wav` | Output file path |
| `language` | string | `"chinese"` | `"chinese"`, `"english"`, `"japanese"`, `"korean"` |
| `speaker` | string | `"vivian"` | Voice preset |

**Available voices:**
- **English/Chinese:** `vivian`, `serena`, `ryan`, `aiden`, `eric`, `dylan`
- **Chinese only:** `uncle_fu`
- **Japanese:** `ono_anna`
- **Korean:** `sohee`

```
User: Read this text aloud: "Welcome to the daily briefing"

Bot: [uses voice_synthesize with text="Welcome to the daily briefing",
      language="english", speaker="ryan"]
     [sends audio file to user]
```

### 13.5 Voice Cloning (handled by `mofa-fm`, not the platform voice skill)

The platform `voice` skill (this section) only exposes preset-voice TTS via `voice_synthesize`. **Voice cloning and custom voice profiles are handled by the separate `mofa-fm` skill via its `fm_tts` tool** — see the `mofa-fm` skill repo for the cloning interface. The platform voice skill's manifest documents this routing:

> "NOTE: This tool only supports preset voices. For voice cloning or custom voice profiles, use mofa-fm (`fm_tts`)."

If `voice_synthesize` is called with a name that isn't a preset, it returns an error directing the caller to use `fm_tts` instead.

#### 13.5.1 Registering Cloned Voices on Deploy (#653)

`fm_tts` produces clone reference WAVs under `~/.octos/profiles/<profile>/data/voice_profiles/<name>.wav`. The OminiX-API voice registry that `fm_tts` validates against is in-memory at startup and loads from `~/.OminiX/models/voices.json` — saved profile WAVs are **not** auto-discovered.

`scripts/register-fleet-voices.sh` writes `voices.json` on the remote host so OminiX-API's `/v1/voices` enumerates every saved voice profile, then nudges the daemon to pick up the change. It is idempotent (operator hand-tunes to `ref_text` / aliases are preserved). Run it as part of `./scripts/deploy.sh` post-deploy, or directly to fix a single host:

```bash
./scripts/register-fleet-voices.sh           # all minis (skips mini5)
./scripts/register-fleet-voices.sh 1         # mini1 only
./scripts/register-fleet-voices.sh user@host --password <pw>
```

After registration, `fm_tts` calls referencing those voice names succeed; without it they fail with `"voice 'X' is not registered on ominix-api"`.

### 13.6 Podcast Generation (`generate_podcast`)

Creates multi-speaker podcast audio from a script.

| Parameter | Type | Default | Description |
|-----------|------|---------|-------------|
| `script` | array | *(required)* | Array of `{speaker, voice, text}` objects |
| `output_path` | string | auto | Output file path |
| `language` | string | `"chinese"` | Language |

```
User: Generate a short podcast episode about AI safety with two speakers

Bot: [uses generate_podcast with script=[
      {speaker: "Host", voice: "vivian", text: "Welcome to AI Weekly..."},
      {speaker: "Guest", voice: "ryan", text: "Thanks for having me..."},
      ...
    ], language="english"]
     Generated podcast (2:30 duration). [sends audio file]
```

### 13.7 Gateway Voice Configuration

Auto-transcription and auto-TTS for voice messages from messaging channels:

```json
{
  "voice": {
    "auto_asr": true,
    "auto_tts": true,
    "default_voice": "vivian",
    "asr_language": null
  }
}
```

- **`auto_asr`**: Automatically transcribe incoming voice/audio messages before sending to the agent
- **`auto_tts`**: Automatically synthesize voice replies when the user sends voice
- **`default_voice`**: Voice preset for auto-TTS
- **`asr_language`**: Force a specific language for transcription (`null` = auto-detect)

---

## 14. Custom Skill Installation

Custom skills extend the agent with new tools and instructions. They can be installed from GitHub repositories or created locally.

### 14.1 Installing from GitHub

```bash
# Install all skills from a repo
octos skills install user/repo

# Install a specific skill subdirectory
octos skills install user/repo/skill-name

# Install from a specific branch
octos skills install user/repo --branch develop

# Force overwrite existing
octos skills install user/repo --force

# Install into a specific profile
octos skills --profile my-bot install user/repo
```

The path after `user/repo` is resolved against the repository root, so a skill
kept in a nested directory is addressed by its full path (e.g., a skill at
`skills/my-skill` installs with `octos skills install user/repo/skills/my-skill`).

**Installation process:**
1. Tries to download pre-built binary from the skill registry (SHA-256 verified)
2. Falls back to `cargo build --release` if `Cargo.toml` is present and source builds are allowed
3. Runs `npm install` if `package.json` is present and dependency scripts are allowed
4. Writes `.source` file for update tracking

Third-party install-time code execution is off by default. Remote source
builds require `OCTOS_SKILLS_CARGO_BUILD=1`; npm dependency scripts require
`OCTOS_SKILLS_NPM_INSTALL=1`; remote lifecycle commands require
`OCTOS_SKILLS_LIFECYCLE=1` (also required for shutdown hooks). Selecting a
local development directory is the explicit opt-in for its init lifecycle and
Cargo build. Allowed lifecycle commands run in an OS sandbox confined to the
skill directory, with network only when `requires_network` is true and only
the environment names listed in `hardware_lifecycle.env` (plus a minimal
process baseline). If no sandbox backend is available, lifecycle execution is
refused rather than silently running unconfined.

### 14.2 Managing Skills

```bash
# List installed skills
octos skills list

# Show detailed skill info
octos skills info skill-name

# Update a specific skill
octos skills update skill-name

# Update all skills
octos skills update all

# Remove a skill
octos skills remove skill-name

# Search the online registry
octos skills search "web scraping"
```

### 14.3 Skill Directory Structure

A skill lives in `.octos/skills/<name>/` and contains:

```
.octos/skills/my-skill/
├── SKILL.md         # Required: instructions + frontmatter
├── manifest.json    # Required for tool skills: tool definitions
├── main             # Compiled binary (or script)
└── .source          # Auto-generated: tracks install source
```

### 14.4 SKILL.md Format

```markdown
---
name: my-skill
version: 1.0.0
author: Your Name
description: A brief description of what this skill does
always: false
requires_bins: curl,jq
requires_env: MY_API_KEY
---

# My Skill Instructions

Instructions for the agent on how and when to use this skill.

## When to Use
- Use this skill when the user asks about...

## Tool Usage
The `my_tool` tool accepts:
- `query` (required): The search query
- `limit` (optional): Maximum results (default: 10)

## Examples
User: "Find me information about X"
→ Use my_tool with query="X"
```

**Frontmatter fields:**
- **`name`** — Skill identifier (must match directory name)
- **`version`** — Semantic version
- **`author`** — Skill author
- **`description`** — Short description
- **`always`** — If `true`, skill instructions are always included in the system prompt. If `false`, the agent can read them on demand.
- **`requires_bins`** — Comma-separated binary names checked via `which`. Skill is unavailable if any are missing.
- **`requires_env`** — Comma-separated environment variable names. Skill is unavailable if any are unset.

### 14.5 manifest.json Format

For skills that provide executable tools:

```json
{
  "name": "my-skill",
  "version": "1.0.0",
  "description": "My custom skill",
  "tools": [
    {
      "name": "my_tool",
      "description": "Does something useful",
      "timeout_secs": 60,
      "input_schema": {
        "type": "object",
        "properties": {
          "query": {
            "type": "string",
            "description": "The search query"
          },
          "limit": {
            "type": "integer",
            "description": "Maximum results",
            "default": 10
          }
        },
        "required": ["query"]
      }
    }
  ],
  "entrypoint": "main"
}
```

The tool binary receives JSON input on stdin and outputs JSON on stdout:

```json
// Input (stdin)
{"query": "test", "limit": 5}

// Output (stdout)
{"output": "Results here...", "success": true}
```

### 14.6 Skill Resolution Order

Profile gateways load skills from these directories, in priority order:

1. `~/.octos/profiles/<profile>/data/skills/` (profile-scoped custom skills)
2. `<octos_home>/bundled-app-skills/` (bundled: news, deep-search, etc.)
3. `<octos_home>/platform-skills/` (admin-loaded platform skills, such as ASR/TTS)

Standalone project runs can also load `<project>/.octos/plugins/` and
`<project>/.octos/skills/`. The old HOME-rooted global directories
`~/.octos/plugins/` and `~/.octos/skills/` are migration-only and are no longer
part of the normal scan path.

### 14.7 Creating a Custom Skill

#### Example: A Translation Skill (Python)

1. Create the skill directory:

```bash
mkdir -p .octos/skills/translator
```

2. Create `SKILL.md`:

```markdown
---
name: translator
version: 1.0.0
description: Translate text between languages using DeepL API
always: false
requires_env: DEEPL_API_KEY
---

# Translator Skill

Use the `translate` tool when the user asks to translate text between languages.

## Usage
- `text` (required): Text to translate
- `target_lang` (required): Target language code (EN, DE, FR, JA, ZH, etc.)
- `source_lang` (optional): Source language code (auto-detected if omitted)
```

3. Create `manifest.json`:

```json
{
  "name": "translator",
  "version": "1.0.0",
  "tools": [
    {
      "name": "translate",
      "description": "Translate text between languages using DeepL",
      "timeout_secs": 30,
      "input_schema": {
        "type": "object",
        "properties": {
          "text": {"type": "string", "description": "Text to translate"},
          "target_lang": {"type": "string", "description": "Target language code"},
          "source_lang": {"type": "string", "description": "Source language code"}
        },
        "required": ["text", "target_lang"]
      }
    }
  ],
  "entrypoint": "main"
}
```

4. Create `main` (executable script):

```python
#!/usr/bin/env python3
import json, sys, os, urllib.request

input_data = json.loads(sys.stdin.read())
text = input_data["text"]
target = input_data["target_lang"]
source = input_data.get("source_lang", "")

api_key = os.environ["DEEPL_API_KEY"]
data = json.dumps({
    "text": [text],
    "target_lang": target,
    **({"source_lang": source} if source else {})
}).encode()

req = urllib.request.Request(
    "https://api-free.deepl.com/v2/translate",
    data=data,
    headers={"Authorization": f"DeepL-Auth-Key {api_key}", "Content-Type": "application/json"}
)

with urllib.request.urlopen(req) as resp:
    result = json.loads(resp.read())
    translated = result["translations"][0]["text"]
    print(json.dumps({"output": translated, "success": True}))
```

5. Make it executable:

```bash
chmod +x .octos/skills/translator/main
```

6. Test it:

```
User: Translate "Hello world" to Japanese

Bot: [uses translate tool with text="Hello world", target_lang="JA"]
     Translation: こんにちは世界
```

---

## 15. Configuration Reference

### 15.1 Full Config Structure

```json
{
  "version": 1,

  // LLM Provider
  "provider": "anthropic",
  "model": "claude-sonnet-4-20250514",
  "base_url": null,
  "api_key_env": null,
  "api_type": null,

  // Fallback chain
  "fallback_models": [
    {
      "provider": "deepseek",
      "model": "deepseek-chat",
      "base_url": null,
      "api_key_env": "DEEPSEEK_API_KEY"
    }
  ],

  // Adaptive routing
  "adaptive_routing": {
    "enabled": false,
    "latency_threshold_ms": 10000,
    "error_rate_threshold": 0.3,
    "probe_probability": 0.1,
    "probe_interval_secs": 60,
    "failure_threshold": 3
  },

  // Gateway
  "gateway": {
    "channels": [{"type": "cli"}],
    "max_history": 50,
    "system_prompt": null,
    "queue_mode": "followup",
    "max_sessions": 1000,
    "max_concurrent_sessions": 10,
    "llm_timeout_secs": null,
    "llm_connect_timeout_secs": null,
    "tool_timeout_secs": null,
    "session_timeout_secs": null,
    "browser_timeout_secs": null
  },

  // Tool policies
  "tool_policy": {"allow": [], "deny": []},
  "tool_policy_by_provider": {},
  "context_filter": [],

  // Sub-providers (for spawn tool)
  "sub_providers": [
    {
      "key": "cheap",
      "provider": "deepseek",
      "model": "deepseek-chat",
      "description": "Fast model for simple tasks"
    }
  ],

  // Agent settings
  "max_iterations": 0, // Unlimited interactive turn; spawn/MCP remain bounded

  // Embedding (for vector search in memory).
  // Remote, OpenAI-compatible:
  "embedding": {
    "provider": "openai",
    "api_key_env": "OPENAI_API_KEY",
    "base_url": null,
    "model": null,       // default text-embedding-3-small (1536 dims)
    "dimensions": null   // pin the output size when the model's native size differs
  },
  // ...or in-process, no API key, any GGUF model over llama.cpp. Needs a
  // build with `--features embed-llama` (add embed-llama-metal / -cuda to
  // offload); CPU otherwise. Changing provider or model changes the vector
  // DIMENSION, which invalidates a populated index — re-embed stored
  // episodes after switching, or their recall silently degrades to BM25.
  // "embedding": {
  //   "provider": "llamacpp",
  //   "model_path": "/path/to/embeddinggemma-300M-Q8_0.gguf"
  // },

  // Voice
  "voice": {
    "auto_asr": true,
    "auto_tts": false,
    "default_voice": "vivian",
    "asr_language": null
  },

  // Hooks
  "hooks": [],

  // MCP servers — external tool providers octos connects to as a client.
  // stdio: command + args (+ optional env). HTTP: url (+ headers, or oauth).
  "mcp_servers": [
    // {
    //   "command": "/path/to/server",   // stdio transport
    //   "args": ["serve", "--root", "/path/to/repo"],
    //   // stdio children get a SANITIZED environment: only names listed in
    //   // this map are forwarded, and injection vectors (LD_PRELOAD,
    //   // DYLD_INSERT_LIBRARIES, NODE_OPTIONS, …) are stripped even from it.
    //   // A server expecting inherited credentials fails silently — pass
    //   // keys explicitly here or let the server read its own secrets file.
    //   "env": {},
    //   // "safe" (default) runs this server's tools concurrently;
    //   // "exclusive" serializes them — right for a single-device driver or
    //   // any one-at-a-time resource. Unknown values fail safe to exclusive.
    //   "concurrency_class": "exclusive"
    // },
    // { "url": "https://mcp.example.com/mcp", "oauth": true, "scopes": [] }
    // Timeouts: 30s handshake, 60s per tools/call — long-running work should
    // be started detached by the server (return a handle) and polled via
    // read-only tools.
  ],

  // Sandbox — see docs/SANDBOX.md for full reference.
  // Backends: bwrap (Linux), sandbox-exec (macOS), AppContainer (Windows,
  // via the octos-sandbox helper crate), docker (any OS). Auto picks per-OS.
  "sandbox": {
    "enabled": true,
    "mode": "auto",
    "allow_network": false,
    "read_allow_paths": []        // macOS only: tighten read access
  },

  // Email (for email channel)
  "email": null,

  // Deployment role for octos serve
  "mode": "local",           // local | tenant | cloud
  "tunnel_domain": null,      // optional for tenant/cloud tunnel setups
  "frps_server": null,        // optional for tenant/cloud tunnel setups

  // Dashboard auth (serve mode only)
  "dashboard_auth": null,

  // Monitor (serve mode only)
  "monitor": null
}
```

### 15.2 Environment Variables

| Variable | Description |
|----------|-------------|
| **Long-running turns** | |
| `OCTOS_CONVERGENCE_LLM_CALLS` | Tools-disabled reflection interval by LLM calls (default `20`) |
| `OCTOS_CONVERGENCE_ACTIVE_TOKENS` | Reflection interval by uncached input + output tokens (default `100000`) |
| `OCTOS_CONVERGENCE_SECS` | Reflection interval by elapsed seconds (default `300`) |
| `OCTOS_FILE_CHURN_THRESHOLD` | Successful edits to one file before an early reflection; the second threshold also requests model/provider escalation (default `5`) |
| **LLM Providers** | |
| `ANTHROPIC_API_KEY` | Anthropic (Claude) API key |
| `OPENAI_API_KEY` | OpenAI API key |
| `GEMINI_API_KEY` | Google Gemini API key |
| `OPENROUTER_API_KEY` | OpenRouter API key |
| `ORCAROUTER_API_KEY` | OrcaRouter API key (`sk-orca-…`) |
| `DEEPSEEK_API_KEY` | DeepSeek API key |
| `GROQ_API_KEY` | Groq API key |
| `MOONSHOT_API_KEY` | Moonshot/Kimi API key |
| `DASHSCOPE_API_KEY` | Alibaba DashScope (Qwen) API key |
| `MINIMAX_API_KEY` | MiniMax API key |
| `ZHIPU_API_KEY` | Zhipu (GLM) API key |
| `ZAI_API_KEY` | Z.AI API key |
| `NVIDIA_API_KEY` | Nvidia NIM API key |
| **Search** | |
| `BRAVE_API_KEY` | Brave Search API key |
| `PERPLEXITY_API_KEY` | Perplexity Sonar API key |
| `YDC_API_KEY` | You.com API key |
| `KEENABLE_API_KEY` | Keenable Search API key |
| **Channels** | |
| `TELEGRAM_BOT_TOKEN` | Telegram bot token |
| `DISCORD_BOT_TOKEN` | Discord bot token |
| `DINGTALK_BOT_WEBHOOK` | DingTalk custom robot webhook URL |
| `DINGTALK_BOT_SECRET` | DingTalk robot signing secret |
| `SLACK_BOT_TOKEN` | Slack bot token |
| `SLACK_APP_TOKEN` | Slack app-level token |
| `FEISHU_APP_ID` | Feishu/Lark app ID |
| `FEISHU_APP_SECRET` | Feishu/Lark app secret |
| `WECOM_CORP_ID` | WeCom corp ID |
| `WECOM_AGENT_SECRET` | WeCom agent secret |
| `EMAIL_USERNAME` | Email account username |
| `EMAIL_PASSWORD` | Email account password |
| **Email (send-email skill)** | |
| `SMTP_HOST` | SMTP server hostname |
| `SMTP_PORT` | SMTP server port |
| `SMTP_USERNAME` | SMTP username |
| `SMTP_PASSWORD` | SMTP password |
| `SMTP_FROM` | SMTP from address |
| `LARK_APP_ID` | Feishu mail app ID |
| `LARK_APP_SECRET` | Feishu mail app secret |
| `LARK_FROM_ADDRESS` | Feishu mail from address |
| **Voice** | |
| `ASR_API_URL` | Dedicated batch-ASR service base URL; overrides OMiniX for transcription |
| `OMINIX_API_URL` | OminiX ASR/TTS API URL |
| **Session storage** | |
| `OCTOS_SESSION_SEGMENT_BYTES` | Active session file size at which it seals into a segment (default 8 MiB) |
| `OCTOS_SESSION_LOAD_BUDGET_BYTES` | Session history bytes a plain load reads, newest first (default 32 MiB; `0` = unlimited) |
| **System** | |
| `RUST_LOG` | Log level (error/warn/info/debug/trace) |
| `OCTOS_LOG_JSON` | Enable JSON-formatted logs (set to any value) |
| `OCTOS_HOME` | Override the global data/config directory (default: `~/.octos`) |
| `TUNNEL_DOMAIN` | Tunnel base domain for tenant/cloud deployments |
| `FRPS_SERVER` | frps relay host for tenant/cloud deployments |

### 15.3 File Layout

```
~/.octos/                        # Global config directory
├── auth.json                   # Stored API credentials (mode 0600)
├── profiles/                   # Per-profile data root (serve mode)
│   └── <profile-id>/
│       ├── config.json
│       └── data/
│           ├── voice_profiles/  # mofa-fm clone-reference WAVs (registered with OminiX-API by scripts/register-fleet-voices.sh)
│           ├── media/           # Persisted audio/image attachments
│           └── skills/          # Per-profile skill overrides
├── skills/                     # Global custom skills
└── serve.log                   # Serve mode log file

.octos/                          # Project/profile data directory
├── config.json                 # Configuration
├── cron.json                   # Scheduled jobs
├── AGENTS.md                   # Agent instructions
├── SOUL.md                     # Personality definition
├── USER.md                     # User information
├── TOOLS.md                    # Tool-specific guidance
├── IDENTITY.md                 # Custom identity
├── HEARTBEAT.md                # Background task instructions
├── sessions/                   # Conversation history (JSONL, sticky thread_id in meta)
├── memory/                     # Memory files
│   ├── MEMORY.md               # Long-term persistent memory
│   └── 2026-04-30.md           # Daily notes
├── bundled-app-skills/         # Auto-installed by gateway bootstrap
│   │                           # (BUNDLED_APP_SKILLS_DIR = "bundled-app-skills";
│   │                           #  contents come from
│   │                           #  crates/octos-agent/src/bundled_app_skills.rs).
│   │                           # Re-deploy refreshes this; user edits here are
│   │                           # overwritten — put customizations under skills/.
│   ├── news/                   # news_fetch
│   ├── deep-search/            # multi-step research (plugin protocol v2)
│   ├── deep-crawl/             # site crawl + synthesis (plugin protocol v2)
│   ├── send-email/             # SMTP send
│   ├── account-manager/        # sub-account ops
│   ├── time/                   # time / timezone (binary "clock")
│   ├── weather/                # Open-Meteo weather
│   ├── smart-home/             # List/control devices via profile bridge
│   └── skill-evolve/           # SKILL.md patch queue (foreground)
├── skills/                     # User-installed custom skills (precedence:
│   │                           #  project > profile > global; not overwritten
│   │                           #  by re-deploy).
│   └── my-custom-skill/
├── platform-skills/            # Platform-skill data (voice ASR/TTS).
│                               # Voice cloning is OminiX-API + mofa-fm/fm_tts;
│                               # the platform voice skill itself is preset-only.
├── episodes.redb               # Episodic memory database
├── tool_config.json            # Tool configuration overrides
└── history/
    └── chat_history            # Readline history (CLI)
```

> **Not present in the runtime tree:** `harness-starter-{audio,coding,generic,report}` and `wechat-bridge` are workspace-only example/utility crates under `crates/app-skills/`. They build with `cargo build --workspace` but are not part of `BUNDLED_APP_SKILLS`, so the gateway never copies them into `~/.octos/bundled-app-skills/`. Don't expect to find them at runtime — open the source tree if you want the templates.

---

## 16. Matrix Appservice (Palpo)

Octos can run as a [Matrix Application Service](https://spec.matrix.org/latest/application-service-api/) (appservice) behind a Matrix homeserver. This section describes how to deploy Octos alongside [Palpo](https://github.com/palpo-im/palpo) using Docker Compose so that users can talk to the bot from any Matrix client.

### 16.1 How It Works

```
Matrix Client (Element, etc.)
       │
       ▼
  Palpo (homeserver :8008)
       │  pushes events via Appservice API
       ▼
  Octos (appservice listener :8009)
       │  sends responses back via Palpo's client-server API
       ▼
  Palpo ──► Matrix Client
```

Palpo loads a **registration YAML** at startup that tells it which user namespaces belong to Octos and where to forward events. Octos listens on a dedicated port (default `8009`) for those events and replies through Palpo's client-server API.

### 16.2 Directory Layout

```
palpo_with_octos/
├── compose.yml                        # Docker Compose file
├── palpo.toml                         # Palpo homeserver config
├── appservices/
│   └── octos-registration.yaml        # Appservice registration
├── config/
│   ├── botfather.json                 # Octos profile (Matrix channel)
│   └── octos.json                     # Octos global config
├── data/
│   ├── pgsql/                         # PostgreSQL data
│   ├── octos/                         # Octos runtime data
│   └── media/                         # Palpo media store
└── static/
    └── index.html                     # Palpo home page
```

### 16.3 Step-by-Step Setup

#### 1. Generate Tokens

The appservice registration and the Octos profile must share two tokens. Generate them once:

```bash
# Generate as_token and hs_token (any random hex string works)
openssl rand -hex 32   # → as_token
openssl rand -hex 32   # → hs_token
```

Keep them handy — you will paste them into two files below.

#### 2. Create the Appservice Registration

Create `appservices/octos-registration.yaml` (it carries both tokens in plaintext, so keep it owner-only: `chmod 600 appservices/octos-registration.yaml`):

```yaml
# Matrix Appservice Registration — octos
id: octos-matrix-appservice

# URL where Palpo pushes events to octos (Docker service name, NOT localhost)
url: "http://octos:8009"

# Tokens — must match config/botfather.json
as_token: "<your-as-token>"
hs_token: "<your-hs-token>"

sender_localpart: octosbot
rate_limited: false

namespaces:
  users:
    - exclusive: true
      regex: "@octosbot_.*:your\\.server\\.name"
    - exclusive: true
      regex: "@octosbot:your\\.server\\.name"
  aliases: []
  rooms: []
```

Key fields:

| Field | Description |
|-------|-------------|
| `url` | Where Palpo sends events. Use the Docker service name (e.g. `http://octos:8009`), not `localhost`. |
| `as_token` | Token that Octos uses when calling Palpo's API. |
| `hs_token` | Token that Palpo uses when pushing events to Octos. |
| `sender_localpart` | The bot's Matrix local username (becomes `@octosbot:your.server.name`). |
| `namespaces.users` | Regex patterns for user IDs the appservice manages. Include both the bot itself and any bridged-user prefix. |

#### 3. Configure Palpo

In `palpo.toml`, point to the directory containing the registration file:

```toml
server_name = "your.server.name"
listen_addr = "0.0.0.0:8008"

allow_registration = true
allow_federation = true

# Palpo auto-loads all .yaml files from this directory on startup
appservice_registration_dir = "/var/palpo/appservices"

[db]
url = "postgres://palpo:<db-password>@palpo_postgres:5432/palpo"
pool_size = 10

[well_known]
server = "your.server.name"
client = "https://your.server.name"
```

#### 4. Create the Octos Profile

Create `config/botfather.json` with a Matrix channel that uses the same tokens:

```json
{
  "id": "botfather",
  "name": "BotFather",
  "enabled": true,
  "config": {
    "provider": "deepseek",
    "model": "deepseek-chat",
    "api_key_env": "DEEPSEEK_API_KEY",
    "channels": [
      {
        "type": "matrix",
        "homeserver": "http://palpo:8008",
        "as_token": "<your-as-token>",
        "hs_token": "<your-hs-token>",
        "server_name": "your.server.name",
        "sender_localpart": "octosbot",
        "user_prefix": "octosbot_",
        "port": 8009,
        "mention_only": true,
        "allowed_senders": ["@alice:your.server.name"]
      }
    ],
    "gateway": {
      "max_history": 50,
      "queue_mode": "followup"
    }
  }
}
```

Matrix channel fields:

| Field | Description |
|-------|-------------|
| `type` | Must be `"matrix"`. |
| `homeserver` | Palpo's internal URL (Docker service name). |
| `as_token` / `hs_token` | Must match the registration YAML. |
| `server_name` | The Matrix domain (must match `palpo.toml`). |
| `sender_localpart` | Bot username (must match the registration). |
| `user_prefix` | Prefix for bridged user IDs managed by this appservice. |
| `port` | Port Octos listens on for appservice events from Palpo. The listener binds `127.0.0.1` by default; cross-container deployments override the bind address with `OCTOS_MATRIX_APPSERVICE_BIND` (see the compose file below). |
| `allowed_senders` | Matrix user IDs that may talk to the bot. Empty array = allow all. |
| `ignored_senders` | Matrix user IDs whose messages are dropped before any handler runs (breaks bot-to-bot loops). Applies to message events only — invites are not filtered. |
| `mention_only` | Optional, default `true`. Outside a true 1:1 DM, a bot only replies when explicitly addressed (an `m.mentions` entry, an MXID pill/mention, or a client-supplied target). A true 1:1 DM — a single human plus a single managed bot in the room, counted from the appservice's own room map — always replies. Rooms with multiple managed bots require a mention even when only one human is present, so bots don't all answer every message. Set to `false` to make the bot reply to every message in every room (messages carrying `org.octos.explicit_room` are still gated). |

#### 5. Docker Compose

```yaml
services:
  palpo_postgres:
    image: postgres:17
    restart: always
    volumes:
      - ./data/pgsql:/var/lib/postgresql/data
    environment:
      POSTGRES_PASSWORD: <db-password>
      POSTGRES_USER: palpo
      POSTGRES_DB: palpo
    healthcheck:
      test: ["CMD-SHELL", "pg_isready -U palpo"]
      interval: 5s
      timeout: 5s
      retries: 5
    networks:
      - internal

  palpo:
    image: ghcr.io/palpo-im/palpo:latest
    restart: unless-stopped
    ports:
      - 8128:8008     # Client-server API
      - 8348:8448     # Federation API
    environment:
      PALPO_CONFIG: "/var/palpo/palpo.toml"
    volumes:
      - ./palpo.toml:/var/palpo/palpo.toml:ro
      - ./appservices:/var/palpo/appservices:ro
      - ./data/media:/var/palpo/media
      - ./static:/var/palpo/static:ro
    depends_on:
      palpo_postgres:
        condition: service_healthy
    networks:
      - internal

  octos:
    build:
      context: /path/to/octos       # Path to Octos source repo
      dockerfile: Dockerfile
    restart: unless-stopped
    ports:
      # 8009 is intentionally NOT published: Palpo reaches the appservice
      # listener over the internal bridge (http://octos:8009), and the
      # listener authenticates with the hs_token alone, so it should not be
      # reachable from outside the compose network.
      - 8010:8080     # Octos dashboard / admin API
    environment:
      DEEPSEEK_API_KEY: ${DEEPSEEK_API_KEY}
      RUST_LOG: octos=debug,info
      # The appservice listener binds loopback by default; cross-container
      # homeserver pushes need an explicit opt-out.
      OCTOS_MATRIX_APPSERVICE_BIND: 0.0.0.0:8009
    volumes:
      - ./data/octos:/root/.octos
      - ./config/botfather.json:/root/.octos/profiles/botfather.json:ro
      - ./config/octos.json:/config/octos.json:ro
    command: ["serve", "--host", "0.0.0.0", "--port", "8080", "--config", "/config/octos.json"]
    depends_on:
      - palpo
    networks:
      - internal

networks:
  internal:
    attachable: true
```

#### 6. Start Everything

```bash
docker compose up -d
```

Palpo reads `appservices/octos-registration.yaml` on startup. When a Matrix user sends a message in a room where the bot is invited, Palpo pushes the event to `http://octos:8009`, Octos processes it through the agent loop, and replies via Palpo's client-server API.

### 16.4 Token Matching Checklist

The most common misconfiguration is a token mismatch. All three of these must agree:

| Value | `octos-registration.yaml` | `botfather.json` |
|-------|--------------------------|-------------------|
| `as_token` | `as_token: "abc..."` | `"as_token": "abc..."` |
| `hs_token` | `hs_token: "def..."` | `"hs_token": "def..."` |
| `sender_localpart` | `sender_localpart: octosbot` | `"sender_localpart": "octosbot"` |
| server name | `regex: "@octosbot:your\\.server\\.name"` | `"server_name": "your.server.name"` |

Transaction retries are deduplicated by `txn_id` over a rolling window (the last 1,000 transaction IDs, 60 seconds). A retry that arrives after its ID has left the window is re-executed; this is acceptable against a trusted homeserver, which authenticates with the `hs_token` above.

### 16.5 Troubleshooting

| Symptom | Cause | Fix |
|---------|-------|-----|
| Bot does not respond | Token mismatch between registration and profile | Verify the [token checklist](#164-token-matching-checklist) |
| `Connection refused` in Palpo logs | Octos not running, wrong `url` in registration, or the listener not reachable from the Palpo container | Ensure Octos is up; use Docker service name (`http://octos:8009`), not `localhost`. Cross-container setups must set `OCTOS_MATRIX_APPSERVICE_BIND: 0.0.0.0:8009` — the listener binds loopback by default |
| `User ID not in namespace` | `sender_localpart` doesn't match registration `namespaces.users` regex | Update the regex to include the bot's full user ID |
| Messages from unauthorized users ignored | `allowed_senders` filtering | Add the user's Matrix ID to the array, or set it to `[]` to allow everyone |

---

*This guide reflects the post-M8.10 state (April 2026). For the latest updates, see the repository at [github.com/octos-org/octos](https://github.com/octos-org/octos).*
