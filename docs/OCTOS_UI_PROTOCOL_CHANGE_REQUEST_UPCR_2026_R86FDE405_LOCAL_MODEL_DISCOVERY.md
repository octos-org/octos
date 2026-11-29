# UPCR-2026-R86FDE405 — Discover installed models on the Octos machine

Status: proposed

## Decision record

A person setting up a local solo instance can ask Octos which models Ollama and LM Studio have installed. The setup wizard and Model settings use the same operation. A phone connected to Octos asks about the computer running Octos. Discovery runs only after a user requests it and can precede creation of the first Profile.

The existing [LLM discovery client](../crates/octos-llm/src/discovery.rs) lists IDs at a caller-supplied provider URL. Its OpenAI-compatible model list does not distinguish cloud aliases, downloaded chat models and embeddings, and its HTTP client permits redirects. The [local engine defaults](../crates/octos-llm/src/local_discovery.rs) also include engines outside this feature.

## Wire contract

An authorized local solo operator may call `onboarding/local_models` with empty object parameters. The name must appear in `supported_methods` on the authenticated connection. The server enforces the same restriction at dispatch before opening any socket, including for direct requests from profile-bound, ingress and host-managed connections. Other transports can omit the method. Unknown parameters are invalid. Reconnecting invalidates earlier discovery results in the UI.

Example response with an available and a stopped service:

```json
{
  "services": [
    {
      "service": "ollama",
      "status": "available",
      "models": [{"id": "example:latest", "vision": null, "tools": null}]
    },
    {"service": "lm_studio", "status": "unreachable", "models": []}
  ]
}
```

There is one independently evaluated row per service in the order above. An available service with zero eligible models returns an empty list. A failed service returns `unreachable`, `authentication_required` or `invalid_response` and an empty list. A failure from one service preserves the other result. Model IDs are opaque. Capability fields are nullable booleans from explicit provider declarations for that model. Missing declarations are unknown.

## Locality and authorization

- Core probes the fixed numeric loopback addresses `127.0.0.1:11434` (Ollama) and `127.0.0.1:1234` (LM Studio). It skips proxies and refuses redirects. Neither the browser nor the request supplies hosts, ports, paths or credentials. There is no discovery at startup, network enumeration, model download or inference during the list call.
- Read Ollama's local inventory via `/api/tags`; exclude cloud/remote entries. If additional metadata is necessary, use a bounded local `/api/show` request. For LM Studio, read `/api/v1/models`, include locally installed chat models and exclude embedding and remote entries. Never substitute a catalog default for an empty or unavailable service. Bound response bytes, model count and request duration; malformed or oversized responses produce an explicit outcome. Return no paths, tokens, raw bodies or configuration.
- Selecting a row identifies its fixed family and OpenAI-compatible endpoint: `ollama` and `http://127.0.0.1:11434/v1`, or `local` and `http://127.0.0.1:1234/v1`. The route IDs are respectively `ollama` and `lm-studio`. Explicit user action tests the exact selected ID using `profile/llm/test`, then and only then saves the identical selection using `profile/llm/upsert`. No secret or key environment is required. Core must keep the shortcut's connection test on the fixed loopback endpoint (including redirects and proxy settings). A failed test leaves the saved provider chain intact. Existing profile scoping, primary/fallback rules and runtime disposition apply.
- A supported web client offers install/start and model download guidance when appropriate. Without the method, older servers retain their existing manual setup. Clients must not attempt browser-side localhost requests or substitute generic provider discovery for this method.

## Verification and rollout

Land capability advertisement, dispatch, authorization and the protocol reference together after acceptance. Verify the wire inventory, caller restrictions, the two fixed destinations and partial failures with isolated listeners. Exercise setup before profile creation, existing-profile save, an empty inventory, unknown capabilities, and a failed test followed by a successful retry. Verify a remote browser contacts only Octos and a manual-only deployment remains usable.

[Ollama model list](https://docs.ollama.com/api/tags) · [Ollama cloud models](https://docs.ollama.com/cloud) · [LM Studio local inventory](https://lmstudio.ai/docs/developer/rest/list)
