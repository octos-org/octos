# UPCR-2026-R86FDE405 — Discover installed models on the Octos machine

Status: accepted in [#3422](https://github.com/octos-org/octos/pull/3422) on 2026-12-01.

## Decision record

An authenticated local-solo operator can request a read-only inventory of installed chat models on the machine running Core, including before the first profile exists. A client on another machine receives that same server-side inventory. The request neither runs inference nor changes the provider configuration.

The existing [LLM discovery client](../crates/octos-llm/src/discovery.rs) lists IDs at a caller-supplied provider URL. Its OpenAI-compatible model list does not distinguish cloud aliases, downloaded chat models and embeddings, and its HTTP client permits redirects. The [local engine defaults](../crates/octos-llm/src/local_discovery.rs) also include engines outside this feature.

## Wire contract

An authorized local solo operator may call `onboarding/local_models` with empty object parameters. The name must appear in `supported_methods` on the authenticated connection. The server enforces the same restriction at dispatch before opening any socket, including for direct requests from profile-bound, ingress and host-managed connections. Other transports can omit the method. Unknown parameters are invalid. The response is a point-in-time observation of the connected Core instance. A client must check method availability on each new connection.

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

There is one independently evaluated row per service. The service identifier is the key and row order has no protocol meaning. An available service with zero eligible models returns an empty list. A failed service returns `unreachable`, `authentication_required` or `invalid_response` and an empty list. A failure from one service preserves the other result. Model IDs are opaque. Capability fields are nullable booleans from explicit provider declarations for that model. Missing declarations are unknown.

## Locality and authorization

- Core probes the fixed numeric loopback addresses `127.0.0.1:11434` (Ollama) and `127.0.0.1:1234` (LM Studio). It skips proxies and refuses redirects. Neither the browser nor the request supplies hosts, ports, paths or credentials. There is no discovery at startup, network enumeration, model download or inference during the list call.
- Read Ollama's local inventory via `/api/tags`; exclude cloud/remote entries. If additional metadata is necessary, use a bounded local `/api/show` request. For LM Studio, read `/api/v1/models`, include locally installed chat models and exclude embedding and remote entries. Never substitute a catalog default for an empty or unavailable service. Bound response bytes, model count and request duration; malformed or oversized responses produce an explicit outcome. Return no paths, tokens, raw bodies or configuration.
- Discovery returns service and model facts only. It grants neither permission to configure a profile nor authority to probe a different endpoint. Existing profile-scoped operations (`profile/llm/test` and `profile/llm/upsert`) retain their own authorization and semantics. A probe advertised as loopback-only must keep that transport restriction throughout. Route naming, model selection, setup guidance and the choice to test or save belong to the caller.

## Verification and rollout

After acceptance, update method advertisement, dispatch and the protocol reference together. Verify that a pre-profile local-solo connection and an authorized existing operator can request the same inventory. Check that a refused direct call makes zero outbound requests. With isolated listeners, verify both fixed destinations, refusal of redirects, empty and partial results, and unknown capability declarations. Verify that discovery leaves the profile configuration unchanged after both success and failure.

[Ollama model list](https://docs.ollama.com/api/tags) · [Ollama cloud models](https://docs.ollama.com/cloud) · [LM Studio local inventory](https://lmstudio.ai/docs/developer/rest/list)
