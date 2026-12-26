# GAAC inference over HTTP and native OASP

Octos supports two ways to reach GAAC from `octos chat`. Both examples use the same model ID and prompt. Use an account authorized for the chosen endpoint and model.

| Transport | `--provider` | Default endpoint |
|---|---|---|
| OpenAI-compatible Chat Completions | `gaac` | `https://infer.gaac.cloud/v1` |
| Native OASP WebSocket | `gaac-oasp` | `wss://infer.gaac.cloud/v1/oasp/ws` |

## Run one turn

Set `GAAC_API_KEY` through your secret manager and set `GAAC_MODEL` to the model ID assigned to your account. Export `GAAC_API_KEY` in the process environment. The shell expands `GAAC_MODEL` for the `--model` flag. Use fresh data directories to isolate the two runs from saved fallback routes.

```bash
: "${GAAC_API_KEY:?Set GAAC_API_KEY}" "${GAAC_MODEL:?Set GAAC_MODEL}"
OCTOS_DATA_DIR="$HOME/.octos-gaac-http" \
  octos chat --provider gaac \
  --model "$GAAC_MODEL" --temperature 0 --session example --json \
  --prompt 'What is the difference between a Rust crate and a package?'
```

The HTTP client appends the Chat Completions path. The native OASP provider selects the WebSocket endpoint automatically. Clear any OASP temperature override for a comparison.

```bash
OCTOS_DATA_DIR="$HOME/.octos-gaac-oasp" \
  OASP_TEMPERATURE= octos chat --provider gaac-oasp \
  --model "${GAAC_MODEL:?}" --temperature 0 --session example --json \
  --prompt 'What is the difference between a Rust crate and a package?'
```

Check the exit status and inspect `text`, `model` and `usage`. To verify continuity, repeat the OASP command with the same session ID and change the prompt to `Give an example of the distinction we just discussed.` To exercise tools in a trusted checkout, ask the agent to read a named source file and cite a specific function. Confirm the actual tool result and the answer against the file.

## What happens on the wire

The [native adapter](../crates/octos-llm/src/oasp.rs) uses `oasp-sdk` for `OASP/1.0-draft`. It negotiates `oasp/hello`, sends `task.submit` and consumes `task/event` updates until completion, cancellation, failure or deadline expiry. A provider can carry multiple tasks on one connection. When context reuse is available, subsequent requests can send a context ID and the new messages.

The local `--session` ID names conversation history. A remote `ctx_id` belongs to the inference service. Octos checks saved context metadata against the model, endpoint and conversation before reuse. If the service supplies a pre-warmed root, `--ctx-id` takes precedence over `OASP_SHARED_CTX_ID` for the first turn. If that root is refused, the adapter can submit the full request.

Optional process-wide controls include `OASP_GROUP_ID`, `OASP_SEED`, `OASP_TEMPERATURE`, `OASP_SCHEDULE_CLASS` and `OASP_PRIORITY`. Leave these unset unless the deployment supports them. See [configuration](CONFIGURATION.md) for route and credential selection.

## Reasoning effort on DeepSeek V4

For Chat Completions, Octos translates `--effort off` and `--effort none` to `"reasoning_effort": "none"` on DeepSeek V4 models. A raw HTTP client sending `"off"` can receive HTTP 400. The CLI accepts named effort levels. Numeric values in a gateway error message describe the HTTP API.

For example, with a 131,072-token context window and an explicit 16,384-token output limit, a truncated reply with no tool calls can trigger one recovery request with a 32,768-token limit and reasoning disabled. The [HTTP regression test](../crates/octos-server/tests/truncation_recovery.rs) exercises this case. A validation error that mentions the field does not by itself trigger a retry without the field.

## Plan output for timed tasks

At a sustained 90 output tokens per second, generating 65,536 tokens takes about 12 minutes and 8 seconds. A 15-minute task would have less than three minutes left for prompt processing, tool calls, retries and verification. Measure throughput at the concurrency you plan to use.

For a short task, try `--max-output-tokens 16384` and compare completion rates under the same time limit. This sets the initial request budget. Truncation recovery can raise it as described above. Set the task timeout in the evaluation runner. For large edits, write and check smaller sections so that a single long response consumes less of the available time.

## Linux binaries for evaluation containers

A dynamically linked binary may require a newer glibc than the task image provides. Build in a compatible Linux environment or use a musl toolchain for the target architecture. For a native build in a musl-based Rust environment with the required build dependencies installed, run the following from the repository root.

```bash
cargo build --release --locked -p octos-cli --bin octos
file target/release/octos
readelf -l target/release/octos
```

Check the architecture and linkage reported by `file`. A static PIE should have no `INTERP` segment. For a trusted dynamically linked binary, use `ldd` inside the target image to check shared libraries. Run `octos --version` in that image before starting the evaluation. Record the source commit, binary hash, endpoint, concurrency and timeout settings with the scores.

## Diagnose a failed request

| Observation | Check |
|---|---|
| HTTP 400 on `reasoning_effort` | Check the model and Octos version. For DeepSeek V4 Chat, verify that the disabled setting reaches the server as `none`. |
| HTTP 401 or 403 | Confirm the credential, model access and target host. Both GAAC providers use `GAAC_API_KEY` at their default endpoints. |
| HTTP 404 | Check the base path. For HTTP use `/v1` once. For OASP include `/v1/oasp/ws`. |
| WebSocket upgrade fails | Check TLS, proxy support for WebSocket upgrades and the OASP route. |
| HTTP 502 or 503 | Check `https://infer.gaac.cloud/health` and `https://infer.gaac.cloud/v1/oasp/health` separately. A gateway can respond while its upstream is unavailable. |
| Text succeeds but tools fail | Check the selected model's tool support, the transport and the local approval or sandbox error. |

Health responses establish service availability only at the time of the check. Verify inference with a complete turn. For performance comparisons, follow [the measurement notes](TESTING.md#comparing-inference-runs).
