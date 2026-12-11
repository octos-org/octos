# Octos `v3-slim` Extensions & Migration Guide

> **Note for maintainers:** `v3-slim` keeps core `octos` minimal (~14K LOC, 6 crates). All peripheral capabilities now live in standalone repos that install on demand and attach over standard **MCP** or **OUP WebSocket**. The full pre-split history and legacy code remain untouched on the **`main`** branch for reference.

## Where Legacy Modules Moved

| Legacy Module (`main` branch) | New Home / Replacement | Integration |
|---|---|---|
| `crates/octos-bus` (Telegram, Discord, Feishu, WeCom, Matrix) | [`octos-org/octos-channels`](https://github.com/octos-org/octos-channels) | Standalone bridge connecting to `octos serve` over `/api/ui-protocol/ws` (OUP) |
| `tools/browser`, `octos-research`, `deep-search`, `deep-crawl` | [`octos-org/octos-web-tools`](https://github.com/octos-org/octos-web-tools) | Stdio / HTTP MCP (`web_fetch`, `web_search`, `browser_open`, `browser_snapshot`, `browser_act`) |
| `app-skills/office`, `crates/pptx-runtime` | [`octos-org/octos-office`](https://github.com/octos-org/octos-office) | CLI + Stdio / HTTP MCP (`office_create_docx/xlsx/pptx`, `office_extract/unpack/pack`); discovers system fonts at runtime |
| `crates/octos-ext-voice`, `platform-skills/voice` | [`octos-org/octos-voice`](https://github.com/octos-org/octos-voice) | Stdio / HTTP MCP (`voice_synthesize`, `voice_transcribe`, `voice_status`) for OpenAI-compatible & local endpoints |
| Legacy LLM providers (`oasp`, custom vendor wrappers) | `crates/octos-llm` | Configure via `openai_compatible`, `openai`, `anthropic`, or `gemini` with `--base-url` |

## One-Line Extension Management (`octos ext`)

```bash
# Inspect available extensions and current installation state
octos ext list

# Install one or more extensions into ~/.octos/bin (auto-registers MCP + installs SKILL.md)
octos ext install web-tools office voice

# Install the standalone IM bridge (writes starter ~/.octos/channels.toml)
octos ext install channels
~/.octos/bin/octos-channels --config ~/.octos/channels.toml --octos-url http://127.0.0.1:8080

# Remove binary, unregister MCP connector, and delete SKILL.md cleanly
octos ext remove voice
```

## Skill Packages (`octos skill`)

Skills are plain `SKILL.md` guides stored in `~/.octos/skills/<name>/SKILL.md` (also available via `skill/list`, `skill/read`, `skill/install`, and `skill/remove` OUP RPCs):

```bash
octos skill list
octos skill install https://github.com/octos-org/octos-office --name office
octos skill install ./my-local-skill
octos skill remove office
```

## Attaching Any Third-Party MCP Server

```bash
# Stdio MCP server
octos mcp add my-tool -- /path/to/my-mcp-binary --flag

# Streamable HTTP MCP server
octos mcp add remote-tool --url http://127.0.0.1:9000/mcp
octos mcp list
```
