# Architecture Document: octos

## Overview

octos is a Rust workspace (Edition 2024, rust-version 1.85.0) providing both a coding agent CLI and a multi-channel messaging gateway. Pure Rust TLS via rustls (no OpenSSL). Error handling via `eyre`/`color-eyre`.

The workspace member list lives in the [root Cargo manifest](https://github.com/octos-org/octos/blob/main/Cargo.toml).

[Octoscode Web](https://github.com/octos-org/octoscode-web) and the [Octoscode terminal client](https://github.com/octos-org/octoscode) connect to `octos serve` over the UI Protocol.

```
┌─────────────────────────────────────────────────────────────┐
│                        octos-cli                             │
│           (CLI: chat, gateway, init, status)                │
├──────────────────────────┬──────────────────────────────────┤
│       octos-agent         │           octos-bus               │
│  (Agent, Tools, Skills)  │  (Channels, Sessions, Cron)     │
├──────────┬───────────────┼──────────────────────────────────┤
│octos-memory│  octos-llm    │       octos-workflows             │
│(Episodes) │ (Providers)  │  (Native workflows)               │
├──────────┴───────────────┴──────────────────────────────────┤
│                       octos-core                             │
│            (Types, Messages, Gateway Protocol)              │
└─────────────────────────────────────────────────────────────┘
```

---

{{#include ../../docs/ARCHITECTURE.md:arch-octos-core-a}}

For multi-agent coordination — sub-agents spawned within a turn and sovereign **Peers** communicating through a file blackboard rather than in-band messages — see [Sub-Agents & Peers](#sub-agents--peers).

{{#include ../../docs/ARCHITECTURE.md:arch-octos-core-b}}

{{#include ../../docs/ARCHITECTURE.md:arch-octos-llm-providers}}

### Anthropic-Compatible Provider

| Provider | Aliases | Base URL | Default Model | API Key Env |
|----------|---------|----------|---------------|-------------|
| Z.AI | zai, z.ai | api.z.ai/api/paas/v4 | glm-5-turbo | ZAI_API_KEY |

{{#include ../../docs/ARCHITECTURE.md:arch-octos-llm-model-streaming}}

### Provider Failover Chain

`ProviderChain` wraps multiple `Arc<dyn LlmProvider>` and transparently fails over on retriable errors. Configured via `fallback_models` in config.

```rust
pub struct ProviderChain {
    slots: Vec<ProviderSlot>,       // provider + AtomicU32 failure count
    failure_threshold: u32,         // default: 3
}
```

**Behavior**: Tries providers in order, skipping degraded ones (failures >= threshold). On retriable error, moves to the next. On success, resets failure count. If all degraded, picks the one with fewest failures.

**Failoverable**: Broader than retryable — includes 401/403, timeouts, and content-format 400 errors (e.g. `"must not be empty"`, `"reasoning_content"`, `"API key not valid"`, `"invalid_value"`). These should not retry on the *same* provider but *should* failover to a different one.

### AdaptiveRouter (`adaptive.rs`)

Metrics-driven provider selection with three mutually exclusive modes (Off, Hedge, Lane). Tracks per-provider EMA latency (configurable `ema_alpha`, default 0.3), p95 latency (64-sample circular buffer), error rates, throughput (output tokens/sec EMA), and cost. Four-factor scoring: stability, quality, priority, cost (all weights configurable). Includes circuit breaker, probe requests, model catalog seeding from `model_catalog.json`, and QoS ranking. Scoring uses EMA blending: baseline catalog data at cold start, live metrics gradually replace it (weight ramps from 0 to 1 over 10 calls).

```rust
pub struct AdaptiveSlot {
    provider: Arc<dyn LlmProvider>,
    metrics: ProviderMetrics,
    priority: usize,
    cost_per_m: f64,
    model_type: Mutex<ModelType>,        // Strong | Fast
    cost_in: AtomicU64,
    ds_output: AtomicU64,                // deep search output quality
    baseline_stability: AtomicU64,
    baseline_tool_avg_ms: AtomicU64,
    baseline_p95_ms: AtomicU64,
    context_window: AtomicU64,
    max_output: AtomicU64,
}
```

**Hedge mode**: Races primary + cheapest alternate via `tokio::select!`, cancels loser. Only completed requests record metrics (cancelled loser metrics are discarded). If primary fails, alternate is tried sequentially.

**Lane mode**: Scores all providers, picks single best. Probe requests sent to stale providers (configurable probability, default 0.1; interval, default 60s).

### FallbackProvider (`fallback.rs`)

Wraps primary + QoS-ranked fallbacks. On failure, records cooldown via `ProviderRouter`. Tries each fallback in order.

### SwappableProvider (`swappable.rs`)

Runtime model switching via `RwLock`. Leaks ~50 bytes per swap (acceptable for rare user-initiated changes). `cached_model_id` and `cached_provider_name` are leaked `&'static str` to satisfy the `&str` return type.

### ProviderRouter (`router.rs`)

Sub-agent multi-model routing with prefix-based key resolution. Supports cooldown (60s default), QoS-scored `compatible_fallbacks()` (sorted by model catalog score), cost info auto-derived from `pricing.rs`, and metadata for LLM-visible tool schemas.

```rust
pub struct ProviderRouter {
    providers: RwLock<HashMap<String, Arc<dyn LlmProvider>>>,
    active_key: RwLock<Option<String>>,
    metadata: RwLock<HashMap<String, SubProviderMeta>>,
    cooldowns: RwLock<HashMap<String, Instant>>,
    qos_scores: RwLock<HashMap<String, f64>>,
}
```

### OminixClient (`ominix.rs`)

Client for local ASR/TTS via Ominix runtime.

{{#include ../../docs/ARCHITECTURE.md:arch-octos-llm-estimation-embedding}}

### Transcription

**Voice platform skill** — audio is transcribed at the gateway layer, not in `octos-llm`. The gateway spawns the installed `voice` platform-skill binary (`platform-skills/voice/main` under the gateway home: `--octos-home`, else `<cwd>/.octos`) with the `voice_transcribe` subcommand, `{"audio_path", "language"?}` JSON on stdin and `{"success", "output"}` JSON on stdout; 120s timeout. Transcript text merges into the inbound message content (`voice_transcript` metadata), audio-only messages whose transcripts are all rejected skip agent dispatch, and the per-profile ASR language override is re-resolved per message (`octos-cli/src/commands/gateway/message_preprocessing.rs:515`, wiring at `octos-cli/src/commands/gateway/gateway_runtime.rs:613`).

{{#include ../../docs/ARCHITECTURE.md:arch-octos-llm-capabilities}}

## octos-memory — Persistence & Search

### EpisodeStore

redb database at `.octos/episodes.redb` with three tables:

| Table | Key | Value | Purpose |
|---|---|---|---|
| episodes | &str (episode_id) | &str (JSON) | Full episode records |
| cwd_index | &str (working_dir) | &str (JSON array of IDs) | Directory-scoped lookup |
| embeddings | &str (episode_id) | &[u8] (bincode Vec<f32>) | Vector embeddings |

```rust
pub struct Episode {
    pub id: String,                   // UUID v7
    pub task_id: TaskId,
    pub agent_id: AgentId,
    pub working_dir: PathBuf,
    pub summary: String,              // LLM-generated, truncated to 500 chars
    pub outcome: EpisodeOutcome,      // Success | Failure | Blocked | Cancelled
    pub key_decisions: Vec<String>,
    pub files_modified: Vec<PathBuf>,
    pub created_at: DateTime<Utc>,
}
```

**Operations**:
- `store(episode)` — serialize to JSON, update cwd_index, insert into in-memory HybridIndex
- `get(id)` — direct lookup by episode_id
- `find_relevant(cwd, query, limit)` — keyword matching scoped to directory
- `recent_for_cwd(cwd, n)` — N most recent by created_at descending
- `store_embedding(id, Vec<f32>)` — bincode serialize, store in embeddings table, update HybridIndex
- `find_relevant_hybrid(query, query_embedding, limit)` — global hybrid search across all episodes

**Initialization**: On `open()`, rebuilds in-memory HybridIndex by iterating all episodes and loading embeddings from DB.

### MemoryStore

File-based persistent memory at `{data_dir}/memory/`:

- `MEMORY.md` — long-term memory (full overwrite)
- `YYYY-MM-DD.md` — daily notes (append with date header)

**`get_injectable_context(max_tokens)`** assembles the memory block within a token budget:
1. `## Long-term Memory` — MEMORY.md, truncated if needed
2. `## Recent Activity` — 7-day rolling window of daily notes
3. `## Today's Notes` — current day
4. `## Memory Bank` — entity summaries

### HybridIndex — BM25 + Vector Search

```rust
pub struct HybridIndex {
    inverted: HashMap<String, Vec<(usize, u32)>>,  // term → [(doc_idx, raw_tf_count)]
    doc_lengths: Vec<usize>,
    total_len: usize,                         // running total for O(1) avg_dl
    avg_dl: f64,
    ids: Vec<String>,
    hnsw: Option<Hnsw<'static, f32, DistCosine>>,
    has_embedding: Vec<bool>,
    dimension: usize,                               // default: 1536
}
```

**BM25 scoring** (constants: K1=1.2, B=0.75):
- Tokenization: lowercase, split on non-alphanumeric, filter tokens < 2 chars
- IDF: `ln((N - df + 0.5) / (df + 0.5) + 1.0)`
- Score: `IDF * (tf * (K1 + 1)) / (tf + K1 * (1 - B + B * dl/avg_dl))` — uses **raw term counts** (not normalized)
- Duplicate detection: `ids.contains(episode_id)` skips already-indexed documents (line 76-78)
- Normalized to [0, 1] range (epsilon `1e-10` prevents NaN from near-zero max scores)

**HNSW vector index** (via `hnsw_rs`):
- Named constants: `HNSW_MAX_NB_CONNECTION=16`, `HNSW_CAPACITY=10_000`, `HNSW_EF_CONSTRUCTION=200`, `HNSW_MAX_LAYER=16`, `DistCosine`
- L2 normalization before insertion/search; zero vectors rejected (returns `None`)
- Cosine similarity = `1 - distance` (DistCosine returns 1-cos_sim)

**Hybrid ranking** — fetches `limit * 4` candidates from each:
- Configurable weights via `with_weights(vector_weight, bm25_weight)` (defaults: 0.7 / 0.3)
- Without vectors: BM25 only (graceful fallback)

---

## octos-agent — Agent Runtime

### Agent Core

```rust
pub struct Agent {
    id: AgentId,
    llm: Arc<dyn LlmProvider>,
    tools: ToolRegistry,
    memory: Arc<EpisodeStore>,
    embedder: Option<Arc<dyn EmbeddingProvider>>,
    system_prompt: RwLock<String>,
    config: AgentConfig,
    reporter: Arc<dyn ProgressReporter>,
    shutdown: Arc<AtomicBool>,       // Acquire/Release ordering
}

pub struct AgentConfig {
    pub max_iterations: u32,          // default: 50 (CLI overrides to 20)
    pub max_tokens: Option<u32>,      // None = unlimited
    pub max_timeout: Option<Duration>,// default: 600s wall-clock timeout
    pub save_episodes: bool,          // default: true
}
```

### Execution Loop (`run_task` / `process_message`)

```
1. Build messages: system prompt + history + memory context + input
2. Loop (up to max_iterations):
   a. Check shutdown flag and token budget
   b. trim_to_context_window() — compact if needed
   c. Call LLM via chat_stream()
   d. Consume stream → accumulate text, tool_calls, tokens
   e. Match stop_reason:
      - EndTurn/StopSequence → save episode, return result
      - ToolUse → execute_tools() → append results → continue
      - MaxTokens → return result
```

**ConversationResponse**: `content: String`, `token_usage: TokenUsage`, `files_modified: Vec<PathBuf>`, `streamed: bool`

**Episode saving**: After task completion, fires-and-forgets embedding generation if embedder present.

**Wall-clock timeout**: Agent aborts after `max_timeout` (default 600s) regardless of iteration count.

### Tool Output Sanitization

Before feeding tool results back to the LLM, `sanitize_tool_output()` (in `sanitize.rs`) strips noise:
- **Base64 data URIs**: `data:...;base64,<payload>` → `[base64-data-redacted]`
- **Long hex strings**: 64+ contiguous hex chars (SHA-256, raw keys) → `[hex-redacted]`

### Context Compaction

Triggered when estimated tokens exceed 80% of context window / 1.2 safety margin.

**Algorithm**:
1. Keep MIN_RECENT_MESSAGES (6) most recent non-system messages
2. Don't split inside tool call/result pairs
3. Summarize old messages: first line (200 chars), strip tool arguments, drop media
4. Budget: 40% of total for summary (BASE_CHUNK_RATIO = 0.4)
5. Replace: `[System, CompactionSummary, Recent1, Recent2, ...]`

**Format**:
- User: `> User: first line [media omitted]`
- Assistant: `> Assistant: content` or `- Called tool_name`
- Tool: `-> tool_name: ok|error - first 100 chars`

### Bundled App Skills (`bundled_app_skills.rs`)

Compile-time embedded app-skill entries. Each app-skill crate (news, deep-search, deep-crawl, etc.) is registered as a bundled skill available at runtime.

### Bootstrap (`bootstrap.rs`)

Bootstraps bundled skills at gateway startup. Ensures all bundled app-skills are registered and available.

{{#include ../../docs/ARCHITECTURE.md:arch-octos-agent-tools}}

### Built-in Tools (14)

| Tool | Parameters | Key Behavior |
|---|---|---|
| **read_file** | path, start_line?, end_line? | Line numbers (NNN\|), 100KB truncation, symlink rejection |
| **write_file** | path, content | Creates parent dirs, returns file_modified |
| **edit_file** | path, old_string, new_string | Exact match required, error on 0 or >1 occurrences |
| **diff_edit** | path, diff | Unified diff with fuzzy matching (+-3 lines), reverse hunk application |
| **glob** | pattern, limit=100 | Rejects absolute paths and `..`, relative results |
| **grep** | pattern, file_pattern?, limit=50, context=0, ignore_case=false | .gitignore-aware via `ignore::WalkBuilder`, regex with `(?i)` flag |
| **list_dir** | path | Sorted, `[dir]`/`[file]` prefix |
| **shell** | command, timeout_secs=120 | SafePolicy check, 50KB output truncation, sandbox-wrapped, timeout clamped to [1, 600]s |
| **web_search** | query, count=5 | Brave Search API (BRAVE_API_KEY) |
| **web_fetch** | url, extract_mode="markdown", max_chars=50000 | SSRF protection, htmd HTML→markdown, 30s timeout |
| **message** | content, channel?, chat_id? | Cross-channel messaging via OutboundMessage. **Gateway-only** |
| **spawn** | task, label?, mode="background", allowed_tools, context? | Subagent with inherited provider policy. sync=inline, background=async. **Gateway-only** |
| **cron** | action, message, schedule params | Schedule add/list/remove/enable/disable. **Gateway-only** |
| **browser** | action, url?, selector?, text?, expression? | Headless Chrome via CDP (always compiled). Actions: navigate (SSRF + scheme check), get_text, get_html, click, type, screenshot, evaluate, close. 5min idle timeout, env sanitization, 10s JS timeout, early action validation |

**Registration**: Core tools registered in `ToolRegistry::with_builtins()` (all modes). Browser is always compiled. Message, spawn, and cron are registered only in gateway mode (`gateway.rs`).

### Tool Policies

```rust
pub struct ToolPolicy {
    pub allow: Vec<String>,   // empty = allow all
    pub deny: Vec<String>,    // deny-wins
}
```

**Groups**: `group:fs` (read_file, write_file, edit_file, diff_edit), `group:runtime` (shell), `group:web` (web_search, web_fetch, browser), `group:search` (glob, grep, list_dir), `group:sessions` (spawn).

**Wildcards**: `exec*` matches prefix. Provider-specific policies via config `tools.byProvider`.

### Command Policy (ShellTool)

```rust
pub enum Decision { Allow, Deny, Ask }
```

**SafePolicy deny patterns**: `rm -rf /`, `rm -rf /*`, `dd if=`, `mkfs`, `:(){:|:&};:`, `chmod -R 777 /`. Commands are whitespace-normalized before matching to prevent evasion via extra spaces/tabs.

**SafePolicy ask patterns**: `sudo`, `rm -rf`, `git push --force`, `git reset --hard`

### Sandbox

```rust
pub enum SandboxMode { Auto, Bwrap, Macos, Docker, None }
```

**BLOCKED_ENV_VARS** (18 vars, shared across all backends + MCP):
`LD_PRELOAD, LD_LIBRARY_PATH, LD_AUDIT, DYLD_INSERT_LIBRARIES, DYLD_LIBRARY_PATH, DYLD_FRAMEWORK_PATH, DYLD_FALLBACK_LIBRARY_PATH, DYLD_VERSIONED_LIBRARY_PATH, NODE_OPTIONS, PYTHONSTARTUP, PYTHONPATH, PERL5OPT, RUBYOPT, RUBYLIB, JAVA_TOOL_OPTIONS, BASH_ENV, ENV, ZDOTDIR`

| Backend | Isolation | Network | Path Validation |
|---|---|---|---|
| **Bwrap** (Linux) | RO bind /usr,/lib,/bin,/sbin,/etc; RW bind workdir; tmpfs /tmp; unshare-pid | `--unshare-net` if !allow_network | N/A |
| **Macos** (sandbox-exec) | SBPL profile: process-exec/fork, file-read*, writes to workdir+/private/tmp | `(allow network*)` or `(deny network*)` | Rejects control chars, `(`, `)`, `\`, `"` |
| **Docker** | `--rm --security-opt no-new-privileges --cap-drop ALL` | `--network none` | Rejects `:`, `\0`, `\n`, `\r` |

**Docker resource limits**: `--cpus`, `--memory`, `--pids-limit`. Mount modes: None (/tmp workdir), ReadOnly, ReadWrite.

{{#include ../../docs/ARCHITECTURE.md:arch-octos-agent-hooks-skills}}

#### Built-in Skills (3, compile-time `include_str!()`)

```rust
pub struct BuiltinSkill {
    pub name: &'static str,
    pub content: &'static str,  // full SKILL.md including frontmatter
}
pub const BUILTIN_SKILLS: &[BuiltinSkill] = &[...];
```

| Skill | Purpose |
|---|---|
| cron | Task scheduling instructions |
| skill-store | Skill store browsing and installation |
| skill-creator | Create new skills |
| tmux | Terminal multiplexer control |
| weather | Weather information retrieval |

{{#include ../../docs/ARCHITECTURE.md:arch-octos-agent-skill-integration}}

#### PluginManifest

```rust
pub struct PluginManifest {
    pub name: String,
    pub version: String,
    pub tools: Vec<PluginToolDef>,    // default: empty vec
}

pub struct PluginToolDef {
    pub name: String,                 // must be unique across all plugins
    pub description: String,
    pub input_schema: serde_json::Value,  // default: {"type": "object"}
}
```

**Example manifest.json**:
```json
{
  "name": "my-plugin",
  "version": "0.1.0",
  "tools": [
    {
      "name": "greet",
      "description": "Greet someone by name",
      "input_schema": {
        "type": "object",
        "properties": { "name": { "type": "string" } }
      }
    }
  ]
}
```

#### PluginLoader

```rust
pub struct PluginLoader;  // stateless, all methods are associated functions
```

**`load_into_with_options(registry, dirs, extra_env, options)`**:
1. Scan each directory for subdirectories
2. For each subdirectory, look for `manifest.json`
3. Parse manifest, find executable (try directory name first, then `main`)
4. Validate executable permissions (Unix: `mode & 0o111 != 0`; non-Unix: existence check)
5. Wrap each tool definition as a `PluginTool` implementing the `Tool` trait
6. Register into `ToolRegistry`
7. Log warning: `"loaded unverified plugin (no signature check)"`
8. Return total tool count. Failed plugins are skipped with warning, not fatal.

{{#include ../../docs/ARCHITECTURE.md:arch-octos-agent-plugin-tool}}

{{#include ../../docs/ARCHITECTURE.md:arch-octos-agent-progress}}

## octos-bus — Gateway Infrastructure

### Message Bus

`create_bus() -> (AgentHandle, BusPublisher)` linked by mpsc channels (capacity 256). AgentHandle receives InboundMessage; BusPublisher dispatches OutboundMessage.

**Queue Modes** (configured via `gateway.queue_mode`):
- `Followup` (default): FIFO — process queued messages one at a time
- `Latest`: Keep only the latest queued message, discarding older ones (the `steer` alias keeps old configs parsing)
- Retired names still parse: `collect` and `speculative` load as `Followup`, `interrupt` loads as `Latest`

### Channel Trait

```rust
#[async_trait]
pub trait Channel: Send + Sync {
    fn name(&self) -> &str;
    async fn start(&self, inbound_tx: mpsc::Sender<InboundMessage>) -> Result<()>;
    async fn send(&self, msg: &OutboundMessage) -> Result<()>;
    fn is_allowed(&self, sender_id: &str) -> bool;
    async fn stop(&self) -> Result<()>;
}
```

### Channel Implementations

| Channel | Transport | Feature Flag | Auth | Dedup |
|---|---|---|---|---|
| **CLI** | stdin/stdout | (always) | N/A | N/A |
| **Telegram** | teloxide long-poll | `telegram` | Bot token (env) | teloxide built-in |
| **Discord** | serenity gateway | `discord` | Bot token (env) | serenity built-in |
| **Feishu** | WebSocket (tokio-tungstenite) | `feishu` | App ID + Secret → tenant token (TTL 6000s) | HashSet (10K cap, clear on overflow) |
| **Email** | IMAP poll + SMTP send | `email` | Username/password, rustls TLS | IMAP UNSEEN flag |
| **WeCom** | WeCom/WeChat Work API | `wecom` | Corp ID + Agent Secret | message_id |

**Email specifics**: IMAP `async-imap` with rustls for inbound (poll unseen, mark \Seen). SMTP `lettre` for outbound (port 465=implicit TLS, other=STARTTLS). `mailparse` for RFC822 body extraction. Body truncated via `truncate_utf8(max_body_chars)`.

**Feishu specifics**: Tenant access token with TTL cache (6000s). WebSocket gateway URL from `/callback/ws/endpoint`. Message type detection via `header.event_type == "im.message.receive_v1"`. Supports `oc_*` (chat_id) vs `ou_*` (open_id) routing.

**Markdown to HTML**: `markdown_html.rs` converts Markdown to Telegram-compatible HTML for rich message formatting.

**Media**: `download_media()` helper downloads photos/voice/audio/documents to `.octos/media/`.

**Transcription**: Voice/audio auto-transcribed by the voice platform skill before agent processing (see Transcription).

{{#include ../../docs/ARCHITECTURE.md:arch-octos-bus-services}}

## octos-cli — CLI & Configuration

### Commands

| Command | Description |
|---|---|
| `chat` | Interactive multi-turn chat. Readline with history. Exit: exit/quit/:q |
| `gateway` | Persistent multi-channel daemon with session management |
| `init` | Initialize .octos/ with config, templates, directories |
| `status` | Show config, provider, API keys, bootstrap files |
| `auth login/logout/status` | OAuth PKCE (OpenAI), device code, paste-token |
| `cron list/add/remove/enable` | CLI cron job management |
| `channels status` | Channel compilation status |
| `skills list/install/remove` | Skill management, GitHub fetch |
| `office` | Office/workspace management |
| `account` | Account management |
| `clean` | Remove .redb files with dry-run support |
| `completions` | Shell completion generation (bash/zsh/fish) |
| `docs` | Generate tool + provider documentation |
| `serve` | REST API server (feature: api) — axum on 127.0.0.1:50080 (`--host` to override) |

{{#include ../../docs/ARCHITECTURE.md:arch-octos-cli-configuration}}

### REST API (feature: `api`)

| Route | Method | Description |
|---|---|---|
| `/api/ui-protocol/ws` | WS | JSON-RPC 2.0 UI Protocol v1 — the primary **HTTP** chat + control-plane endpoint (legacy `POST /api/chat` retired). The same protocol is also served over `octos serve --stdio`. See below. |
| `/health` | GET | Liveness probe (was `/api/status`; data plane moved to WS `system/status.get` in M12 Phase D-5) |
| `/metrics` | GET | Prometheus text exposition format (unauthenticated) |
| `/*` (fallback) | GET | Embedded web UI (static files via rust-embed) |

**UI Protocol v1 method families** (`/api/ui-protocol/ws`, JSON-RPC 2.0): the WS endpoint is far more than a chat stream — it is the full control plane the web/TUI clients drive:

- **Session/turn**: `session/open`, `session/hydrate`, `session/list`, `session/messages_page`, `session/status/read`, `turn/start`, `turn/interrupt`, `session/rollback`, `session/snapshot`.
- **Autonomy**: `session/goal/set|get|clear` (goals) and `loop/create|list|pause|resume|delete` (recurring loops) — see [Autonomy & Session Control](./advanced.md#autonomy--session-control).
- **Tasks**: `task/list`, `task/cancel`, `task/restart_from_node`, `task/output/read`, `task/artifact/list`.
- **Approvals & questions**: `approval/respond`, `approval/scopes/list`, `user_question/respond`, `diff/preview/get`.
- **Config/profile**: `profile/llm/*`, `profile/skills/*`, `permission/profile/*`, `content/list`, `config/capabilities/list`.
- **Notifications** (server→client): `message/delta`, `message/persisted`, `tool/*`, `turn/spawn_complete`, `session/goal/updated`, `loop/fired`, `context/compaction_started`, etc.

Many methods are gated by a **negotiated capability flag** (~22 `*.v1` tokens such as `coding.goal_runtime.v1`, `harness.task_control.v1`, `auxiliary.rest_to_ws.v1`) advertised at connect time — over WebSocket via `ui_feature`/`X-Octos-Ui-Features`, or over `serve --stdio` via `client_hello`'s `supported_features`. Core chat/turn/session methods are always available; the autonomy, task-artifact, and auxiliary groups sit behind flags. The exact **advertised-versus-callable** rules are intricate: a method can appear in the default capability list yet still require its flag to actually be *called* (e.g. the `auxiliary.rest_to_ws.v1` methods and `user_question/respond`), so a client should rely on the negotiated capability list and handle `method_not_supported` defensively rather than assume callability from advertisement alone.

**Auth**: Optional bearer token with constant-time comparison (API routes only; `/metrics` and static files are public). Browser Origin policy is resolved once at serve startup into `AppState`: legacy OminiX/base-domain and development entries, exact normalized `appui.allowed_origins`, and the active serve port's loopback entries. The router CORS predicate and both `/api/ui-protocol/ws` and `/v1/session_ingress/ws/*` upgrade gates consume that same list; authentication/work-secret checks remain independent, and CORS does not enable credentials. Hosted single-label tenant compatibility remains an additional WS rule. Reverse-proxy and LAN origins are never inferred from request `Host`/forwarding headers. **Max message**: 1MB.

**Web UI**: Embedded SPA via `rust-embed` served as the fallback handler. Session sidebar, chat interface, UI Protocol WebSocket streaming, and dashboard/admin surfaces share the same `octos serve` process.

**Prometheus Metrics**: `octos_tool_calls_total` (counter, labels: tool, success), `octos_tool_call_duration_seconds` (histogram, label: tool), `octos_llm_tokens_total` (counter, label: direction). Powered by `metrics` + `metrics-exporter-prometheus` crates.

### Session Compaction (Gateway)

Triggered when message count > 40 (threshold). Keeps 10 recent messages. Summarizes older messages via LLM to <500 words. Rewrites JSONL session file.

---

## Removed pipeline crate

The unused `octos-pipeline` crate was removed in #3044; see git history.

---

{{#include ../../docs/ARCHITECTURE.md:arch-data-flows-features}}

## File Layout

```
crates/
├── octos-core/src/
│   └── lib.rs, task.rs, types.rs, gateway.rs, utils.rs, abort.rs, bounded_read.rs,
│       media.rs, resource_rules.rs, resume.rs, secret_redaction.rs, spend.rs, task_inputs.rs
├── octos-llm/src/
│   ├── lib.rs, provider.rs, config.rs, types.rs, retry.rs, failover.rs, sse.rs
│   ├── embedding.rs, pricing.rs, context.rs, transcription.rs, vision.rs
│   ├── adaptive.rs, swappable.rs, router.rs, ominix.rs
│   ├── anthropic.rs, openai.rs, gemini.rs, openrouter.rs  (protocol impls)
│   └── registry/ (mod.rs + 14 provider entries: anthropic, openai, gemini,
│                   openrouter, deepseek, groq, moonshot, dashscope, minimax,
│                   zhipu, zai, nvidia, ollama, vllm)
├── octos-memory/src/
│   ├── lib.rs, episode.rs, store.rs, memory_store.rs, hybrid_search.rs
├── octos-agent/src/
│   ├── lib.rs, agent.rs, progress.rs, policy.rs, compaction.rs, sanitize.rs, hooks.rs
│   ├── sandbox.rs, mcp.rs, skills.rs, builtin_skills.rs
│   ├── bundled_app_skills.rs, bootstrap.rs, prompt_guard.rs
│   ├── plugins/ (mod.rs, loader.rs, manifest.rs, tool.rs)
│   ├── skills/ (cron, skill-store, skill-creator SKILL.md)
│   └── tools/ (mod, policy, shell, read_file, write_file, edit_file, diff_edit,
│               list_dir, glob_tool, grep_tool, web_search, web_fetch,
│               message, spawn, browser, ssrf, tool_config,
│               deep_search, site_crawl, recall_memory, save_memory,
│               send_file, take_photo, code_structure, git,
│               deep_research_pipeline, synthesize_research, research_utils,
│               admin/ (profiles, skills, sub_accounts, system,
│                       platform_skills, update))
├── octos-bus/src/
│   ├── lib.rs, bus.rs, channel.rs, session.rs, coalesce.rs, media.rs
│   ├── cli_channel.rs, telegram_channel.rs, discord_channel.rs
│   ├── feishu_channel.rs, email_channel.rs
│   ├── wecom_channel.rs, markdown_html.rs
│   ├── cron_service.rs, cron_types.rs, heartbeat.rs
└── octos-cli/src/
    ├── main.rs, config.rs, config_watcher.rs, cron_tool.rs, compaction.rs
    ├── auth/ (mod.rs, store.rs, oauth.rs, token.rs)
    ├── api/ (mod.rs, router.rs, handlers.rs, sse.rs, metrics.rs, public_pages.rs)
    └── commands/ (mod, chat, init, status, gateway, clean,
                   completions, cron, channels, auth, skills, docs, serve,
                   office, account)
```

---

## Security

### Workspace-Level Safety
- `#![deny(unsafe_code)]` — workspace-wide lint via `[workspace.lints.rust]`
- `secrecy::SecretString` — all provider API keys are wrapped; prevents accidental logging/display

### Authentication & Credentials
- API keys: auth store (`~/.octos/auth.json`, mode 0600) checked before env vars
- OAuth PKCE with SHA-256 challenges, state parameter (CSRF protection)
- Constant-time byte comparison for API bearer tokens (timing attack prevention)

### Execution Sandbox
- Three backends: bwrap (Linux), sandbox-exec (macOS), Docker — `SandboxMode::Auto` detection
- 18 BLOCKED_ENV_VARS shared across all sandbox backends, MCP server spawning, hooks, and browser tool: `LD_PRELOAD, LD_LIBRARY_PATH, LD_AUDIT, DYLD_INSERT_LIBRARIES, DYLD_LIBRARY_PATH, DYLD_FRAMEWORK_PATH, DYLD_FALLBACK_LIBRARY_PATH, DYLD_VERSIONED_LIBRARY_PATH, NODE_OPTIONS, PYTHONSTARTUP, PYTHONPATH, PERL5OPT, RUBYOPT, RUBYLIB, JAVA_TOOL_OPTIONS, BASH_ENV, ENV, ZDOTDIR`
- Path injection prevention per backend (Docker: `:`, `\0`, `\n`, `\r`; macOS: control chars, `(`, `)`, `\`, `"`)
- Docker: `--cap-drop ALL`, `--security-opt no-new-privileges`, `--network none`, blocked bind mount sources (`docker.sock`, `/proc`, `/sys`, `/dev`, `/etc`)

### Tool Safety
- ShellTool SafePolicy: deny `rm -rf /`, `dd`, `mkfs`, fork bombs, `chmod -R 777 /`; ask for `sudo`, `rm -rf`, `git push --force`, `git reset --hard`. Whitespace-normalized before matching. Timeout clamped to [1, 600]s. SIGTERM→grace period→SIGKILL cleanup for child processes.
- Tool policies: allow/deny with deny-wins semantics, 8 named groups (`group:fs`, `group:runtime`, `group:web`, `group:search`, `group:sessions`, etc.), wildcard matching, provider-specific filtering via `tools.byProvider`
- Tool argument size limit: 1MB per invocation (non-allocating `estimate_json_size` with escape char accounting)
- Symlink-safe file I/O via `O_NOFOLLOW` on Unix (atomic kernel-level check, eliminates TOCTOU races); metadata-based symlink check fallback on Windows
- SSRF protection via `octos_research::net::check_url` — the one shared implementation, adapted for the agent tools by `octos-agent/src/tools/ssrf.rs`: DNS resolution with fail-closed behavior (blocks on DNS failure), private IP blocking (10/8, 172.16/12, 192.168/16, 169.254/16), IPv6 coverage (ULA `fc00::/7`, link-local `fe80::/10`, site-local `fec0::/10`, IPv4-mapped `::ffff:0:0/96`, IPv4-compatible `::/96`), loopback blocking. Used by web_fetch and browser.
- Browser: URL scheme allowlist (http/https only), 10s JS execution timeout, zombie process reaping, secure tempfiles for screenshots
- MCP: input schema validation (max depth 10, max size 64KB) prevents malicious tool definitions
- Prompt injection guard (`prompt_guard.rs`): 5 threat categories (SystemOverride, RoleConfusion, ToolCallInjection, SecretExtraction, InstructionInjection), 10 detection patterns. Sanitizes threats by wrapping in `[injection-blocked:...]`.

### Data Safety
- Tool output sanitization (`sanitize.rs`): strips base64 data URIs, long hex strings (64+ chars), and **credential redaction** through `octos_core::secret_redaction` in code-safe mode (`redact_secret_tokens_in_text`). It replaces with `[REDACTED]`: token shapes (OpenAI/Anthropic `sk-`, AWS `AKIA`/`ASIA` and secret keys, GitHub, GitLab, Slack, JWT), PEM private keys, URL passwords, cookies and `Authorization`/`Bearer` credentials. A `password`/`api_key`-style assignment is redacted when its value is a quoted literal or `NAME=value` env line of 8+ characters, or an unquoted value of 8+ characters that is all digits or mixes letters and digits; code such as `token: String` stays unchanged
- UTF-8 safe truncation via `truncate_utf8()` across all tool outputs and email bodies
- Session file collision prevention via percent-encoded filenames with hash suffix on truncation
- Session files roll into 8 MiB segments and loads stop at `OCTOS_SESSION_LOAD_BUDGET_BYTES` (32 MiB), preventing OOM on oversized histories
- Atomic write-then-rename for session persistence (crash safety)
- API server binds to 127.0.0.1 by default (not 0.0.0.0)
- Channel access control via `allowed_senders` lists
- MCP response limit: 1MB per JSON-RPC line (DoS prevention)
- Message coalescing: MAX_CHUNKS=50 DoS limit
- API message limit: 1MB per request

---

{{#include ../../docs/ARCHITECTURE.md:arch-concurrency}}

### Sub-Agents & Peers

octos supports two multi-agent shapes with opposite ownership models.

**Sub-agents** (`spawn` tool) are children of the current turn:

| Aspect | Sync | Background |
|--------|------|------------|
| Parent blocks? | Yes | No (`tokio::spawn()`) |
| Result delivery | Same conversation turn | New inbound message via gateway |
| Token accounting | Counted toward parent budget | Independent |
| Use case | Sequential delegation | Fire-and-forget long tasks |

Sub-agents cannot spawn further sub-agents (spawn tool is always denied in sub-agent policy).

**Peers** (`peer_handoff` / `peer_send_input` / `peer_gather` / `peer_list` / `peer_close` tools) are *sovereign sessions*, not children: a peer has its own durable brief, workspace, `session/open` + `turn/start` lifecycle, and `peers/<slug>/result.md` output, and it survives the originating turn (closing only on client disconnect). Peers are staged on disk (`peer/prepare` stages a 1–8 fleet), tracked live in a process-global peer wire registry (`{profile}:peer:{slug}` → session), and coordinate only through the file blackboard read by `peer_gather` — they never share context in-band. `peer_send_input` reaches a running peer through the gateway actor inbox (gateway) or a durable, persisted **continuation queue** drained ~2 s per-connection / 5 s globally (serve); delivery is **best-effort, single-user**, guarded by an originator check (fail-closed), a depth-1 rail (peers cannot hand off or inject), and a redelivery cap (5 attempts, sequence-advanced so a stuck injection cannot starve newer work). See [Multi-Agent Orchestration](./multi-agent.md) for the full model, delivery path, and known limitations.

### Multi-Tenant Dashboard

The dashboard (`octos serve`) runs each user profile as a **separate gateway OS process**:

```
Dashboard (octos serve)
  ├─ Profile "alice" → octos gateway --config alice.json  (deepseek, own semaphore)
  ├─ Profile "bob"   → octos gateway --config bob.json    (kimi, own semaphore)
  └─ Profile "carol" → octos gateway --config carol.json  (openai, own semaphore)
```

Each profile has its own LLM provider, API keys, channels, data directory, and `max_concurrent_sessions` semaphore. These are separate configuration and state-ownership boundaries for correctness, not content-confidentiality guarantees between mutually trusted profiles on the same host. Different trust domains require an externally provisioned deployment boundary.

---

## Testing

5,000+ tests across the workspace. See [TESTING.md](./TESTING.md) for the full inventory and CI guide.

- **Unit**: type serde round-trips, tool arg parsing, config validation, provider detection, tool policies, compaction, coalescing, BM25 scoring, L2 normalization, SSE parsing
- **Adaptive routing**: Off/Hedge/Lane modes, circuit breaker, failover, scoring, metrics, provider racing (19 tests)
- **Responsiveness**: baseline learning, degradation detection, recovery, threshold boundaries (8 tests)
- **Queue modes**: Followup, Latest, auto-escalation/deescalation of hedge racing
- **Session persistence**: JSONL storage, LRU eviction, fork, rewrite, timestamp sort, concurrent access (28 tests)
- **Integration**: CLI commands, file tools, cron jobs, session forking, plugin loading
- **Security**: sandbox path injection, env sanitization, SSRF blocking, symlink rejection (O_NOFOLLOW), private IP detection, dedup overflow, tool argument size limits, session segment rolling and load budget, circuit breaker threshold edge cases, MCP schema validation
- **Channel**: allowed_senders, message parsing, dedup logic, email address extraction

CI: see [Testing](./testing.md).
