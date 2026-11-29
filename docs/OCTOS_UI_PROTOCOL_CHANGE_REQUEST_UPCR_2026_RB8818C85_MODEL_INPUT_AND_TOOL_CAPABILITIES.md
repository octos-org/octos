# UPCR-2026-RB8818C85 — Model image input and function calling

Status: proposed

## Decision record

`profile/llm/catalog` exposes independent, optional `supports_vision` and `supports_tools` booleans on each known family/model's official route. Include a value only when supported or unsupported status has been established for that provider and exact model ID. Older catalogs and undeclared attributes omit the field. The family’s `default_base_url` identifies an explicitly configured official endpoint. Custom routes need their own evidence. A configured `lacks_vision` flag still prevents image input.

The initial OpenRouter rows use exact model IDs, `architecture.input_modalities` for image input and `supported_parameters` for function calling from the [OpenRouter model catalog](https://openrouter.ai/api/v1/models). Direct provider declarations cover [Kimi K3](https://platform.kimi.ai/docs/guide/kimi-k3-quickstart), [Gemini 2.5 Flash](https://ai.google.dev/gemini-api/docs/models/gemini-2.5-flash) and [Gemini 2.5 Pro](https://ai.google.dev/gemini-api/docs/models/gemini-2.5-pro). All declarations were checked on 2026-11-29.

Clients can show unknown values while continuing the normal attachment flow. The method, provisioning routes and permission checks retain their existing contracts.
