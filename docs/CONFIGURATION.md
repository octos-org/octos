# Configuring Octos on next

Use [GAAC and OASP](GAAC.md) for a single turn without saving a route. For repeated use, `octos init` stores a local profile and its primary route. Run it from the intended workspace. Export `GAAC_API_KEY` through your secret manager and choose an unused data directory for this example.

```bash
export OCTOS_DATA_DIR="$HOME/.octos-next"
octos init --provider gaac \
  --model "${GAAC_MODEL:?Set GAAC_MODEL to an available model ID}"
octos chat --session project
```

The shell passes `GAAC_MODEL` to the CLI as the model ID. Keep secrets out of command arguments, tracked files and transcripts.

## How chat selects a route

The [CLI](../crates/octos-cli/src/main.rs) reads the data directory from `--data-dir`, then `OCTOS_DATA_DIR`, then `~/.octos`. For the primary chat route, the first available value in each row wins.

| Setting | Order |
|---|---|
| Protocol | `--api-type`, `--provider`, saved route provider, OpenAI Chat |
| Endpoint | `--base-url`, eligible saved route URL, protocol default |
| Model | `--model`, profile default, first model on the saved route, `OCTOS_MODEL` |
| Credential for generic protocols | `--api-key`, `OCTOS_API_KEY`, protocol environment variables, eligible saved key |

Setting either protocol flag skips the saved primary URL and key. Pass the endpoint and model explicitly when switching providers. A URL override that changes the endpoint prevents reuse of the saved primary key. Use a separate data directory for a different trust domain. Additional saved routes can participate in failover.

For `--provider gaac` and `--provider gaac-oasp`, chat uses an explicit key first, then `GAAC_API_KEY` at the provider’s default endpoint, then an eligible saved key. These providers ignore `OCTOS_API_KEY`, `OPENAI_API_KEY` and `OASP_API_KEY`. If you also specify `--api-type`, the protocol must match the provider.

| `--api-type` | CLI credential variables in lookup order |
|---|---|
| `openai`, `openai-responses` | `OPENAI_API_KEY` |
| `anthropic` | `ANTHROPIC_API_KEY` |
| `gemini` | `GEMINI_API_KEY`, `GOOGLE_API_KEY` |
| `vertex`, `vertex-anthropic` | `VERTEX_SA_JSON`, `GOOGLE_APPLICATION_CREDENTIALS` |
| `oasp` | `OASP_API_KEY`, `OPENAI_API_KEY` |

## Limits and sampling

For `octos chat`, place optional `config.json` in the data directory. Merge the fields you need into any existing configuration.

```json
{
  "max_model_calls": 24,
  "max_images": 0,
  "gateway": {
    "llm_temperature": 0,
    "max_output_tokens": 4096,
    "reasoning_effort": "low"
  }
}
```

This example disables image attachments and limits each turn to 24 model calls. `max_output_tokens` sets the initial output limit for a model request. Truncation recovery can raise this limit. Both call and output limits must be positive. Choose values supported by the selected model. A small output budget can leave too little room for an answer after reasoning.

`--context-window`, `--max-model-calls`, `--max-output-tokens`, `--temperature` and `--effort` override the corresponding file values. The context window is a top-level `context_window` field. Other gateway options include `llm_top_p`, `llm_top_k` and `system_prompt`. Providers differ in which sampling controls they accept. For OASP, `OASP_TEMPERATURE` overrides the request temperature.

`max_output_tokens` is resolved in the order `--max-output-tokens`, `OCTOS_MAX_OUTPUT_TOKENS`, `config.json` `gateway.max_output_tokens`, then the catalog default. The server resolves `OCTOS_MAX_OUTPUT_TOKENS` over the catalog default. `OCTOS_WRAP_UP_MAX_OUTPUT_TOKENS` optionally caps the limit while the `OCTOS_DEADLINE_SECS` wrap-up window is active; by default the configured limit is kept.

For catalogued models, the default output limit scales with the effective context window. For example, a 65,536-token window gives a default of at most 16,384 output tokens. A 262,144-token window allows up to 65,536, subject to the model limit. See [DeepSeek V4 recovery](GAAC.md#reasoning-effort-on-deepseek-v4) for an example with an explicit output budget.

## Interactive and scripted use

With a terminal and no prompt, `octos chat` opens an interactive session. Use the same data directory and `--session` ID to continue a saved conversation. `--workspace` selects the working directory for tools. See [command isolation](SANDBOX.md) and [extensions](EXTENSIONS.md).

```bash
octos chat --workspace . --session project
octos chat --session project --message-file request.txt --json
printf '%s\n' 'Summarize the project layout.' | octos chat --json
```

These examples assume a configured route and an available credential. Use either `--prompt` (alias `--message`) or `--message-file`. With piped input and neither option, chat reads stdin. Check the exit status before parsing stdout. A successful single turn with `--json` returns `text`, `model` and `usage`. Keep diagnostics on stderr separate.

## Serving clients

To serve the Web UI and API together on loopback, point Octos at a trusted, built Web distribution and open [the local app](http://127.0.0.1:4173/).

```bash
octos serve --solo --port 4173 --web-dir /path/to/octoscode-web/apps/web/dist
```

The browser uses Octos HTTP endpoints and the `octos-ui/v2` WebSocket at `/api/ui-protocol/ws`. For an OASP model, the [Octos provider](../crates/octos-llm/src/oasp/mod.rs) opens a separate connection to the inference server. The Web panel calls `oasp/status` over the Octos socket. [Octos checks session access](../crates/octos-server/src/oasp_rpc.rs) before reporting the provider's status.

The directory must contain `index.html`. Static files are public, so keep credentials, workspaces and Octos data outside it. Use a separate origin for the public share viewer. To update the Web UI without restarting Octos, prepare a new release directory, retain any versioned assets still needed by open tabs, and atomically replace the symbolic link passed to `--web-dir`. Existing WebSocket connections stay open.

Omit `--web-dir` to serve the API alone. Solo mode is for direct local access. `GET /healthz` checks the Octos server. Use `octos serve --stdio` for newline-delimited JSON-RPC without HTTP.

For a shared deployment, use multi-user mode and protect the external endpoint with TLS. Keep administrator tokens and one-time login URLs private. Supply `OCTOS_ADMIN_TOKEN` or securely capture the first-run token when Octos initializes one.

```bash
octos user create alice@example.com --name Alice --admin
octos user create-login-link alice@example.com --base-url https://octos.example.com
octos serve --host 127.0.0.1 --port 8080
```

Replace the example origin with the public HTTPS origin of the deployment. Configure provider routes for the intended profile. The [server](../crates/octos-server/src/harness_backend/routes.rs) applies its own endpoint and credential checks. CLI environment lookup rules above apply to `chat`.

When a profile has a saved route with a custom URL, configure its credential on that route. The server restricts environment key fallback for saved routes to recognized provider defaults. When there is no saved route, set `OCTOS_PROVIDER` and `OCTOS_MODEL`. The GAAC providers read `GAAC_API_KEY` at their default endpoints. Leave `OCTOS_BASE_URL` and `OPENAI_BASE_URL` unset to use those defaults. For example, start a local server with a fresh data directory and a trusted GAAC endpoint.

```bash
OCTOS_DATA_DIR="$HOME/.octos-gaac-server" OCTOS_PROVIDER=gaac \
  OCTOS_MODEL="${GAAC_MODEL:?}" \
  octos serve --solo --port 8080
```

For container deployments, check the [Compose service definitions](../compose.yml) for forwarded variables and mounted paths. The `octos-chat` service invokes `chat` directly. Pass the dedicated key to the chat container with `-e GAAC_API_KEY` as shown below.

## Docker Compose

Both services mount `OCTOS_WORKSPACE` (default `.`) at `/workspace` and share the `octos-data` volume. Select a trusted checkout. For a single containerized chat turn, run the following from the repository root.

```bash
docker compose --profile chat run --rm -e GAAC_API_KEY octos-chat \
  --provider gaac \
  --model "${GAAC_MODEL:?}" --workspace /workspace --prompt 'Describe this workspace.'
```

The server service publishes port 8080 by default. Review the host port binding and administrator settings before starting `docker compose up -d octos-serve`. Use `docker compose logs octos-serve` for startup diagnostics and treat those logs as sensitive.

### Upgrade an existing data volume

Older images may have written files as root. The current image uses UID and GID 1000. Stop all writers and back up the volume before changing ownership. From the original Compose project, check the mount at `/home/octos/.octos` against the backup. Use the same project name and Compose files for both commands. Check the existing container first, then run the ownership change only after confirming the volume name. If the mount is missing or points to an unexpected volume, resolve that discrepancy first.

```bash
docker inspect --format '{{range .Mounts}}{{println .Destination .Name}}{{end}}' \
  "$(docker compose ps --all --quiet octos-serve)"
docker compose run --rm --no-deps --user 0:0 --entrypoint chown \
  octos-serve -R 1000:1000 /home/octos/.octos
```

Compose normally prefixes the volume name with the project name. Mounting a literal `octos-data` with a separate `docker run` can create an empty volume.

## Reverse proxies

In multi-user mode, configure the trusted proxy to overwrite incoming `X-Forwarded-Host` and `X-Forwarded-Proto` with the external host and scheme. Restrict direct access to the upstream. Octos uses the first forwarded host when present and otherwise uses `Host`. The loopback exception for browser origins requires a loopback request host. Use `OCTOS_CORS_ORIGINS` for explicit exceptions. See [origin handling](../crates/octos-server/src/auth.rs).

## Chat completion limits

For OpenAI Chat streams, Octos waits up to 15 seconds after the finish reason for final usage or `[DONE]`. Set `OCTOS_CHAT_TAIL_TIMEOUT_SECS` in the Octos process to an integer from 1 through 300. Missing, invalid and out-of-range values use 15 seconds. The bundled Compose file forwards `OCTOS_CHAT_TAIL_TIMEOUT_SECS` to both `octos-serve` and `octos-chat`. Set the value in the shell or project `.env` file before creating the container. Recreate existing containers to apply changes.

For context windows below 32,768 tokens, the harness limits requested output to at most half the window, including retries after truncation. System instructions and tool definitions can reduce that limit further. A smaller configured output limit still applies to the initial request.
