# UPCR-2026-N188 — Session browser controlled agent observation and input

- Status: proposed | Target: `octos-ui/v1alpha1` | Feature: `session.browser_agent_input.v1`
- Design: `docs/octoscode-web-vnext/computer-use-eval.md` §3, building on `UPCR-2026-R7BCE8E32` (`session.browser_view.v1`), `UPCR-2026-R4F92D6A1` (`session.browser_handoff.v1`), and `UPCR-2026-R9B3E5C12` (`session.browser_effects.v1`)

Inside a managed session browser (never the host desktop), the model can visually observe the active viewport and perform generation-checked pointer, wheel, and keyboard actions. Every coordinate click and confirmation key passes through DOM side-effect checks so form submissions and file downloads reuse the existing N182 one-time approval flow, password and authentication inputs are refused in favor of N176 private handoff, and every navigation hop is validated against `allowed_origins` and SSRF rules via CDP `Fetch`.

## Server configuration

Controlled agent input is **off by default** (`browser_view.agent_input_enabled: false`) and requires `browser_view.enabled: true` and `browser_view.handoff_enabled: true`.

| Setting | Default | Limit / rule |
| --- | --- | --- |
| `browser_view.agent_input_enabled` | `false` | Enables `observe`, `click_at`, `hover`, `scroll`, and `press_key` tool actions and `session.browser_agent_input.v1`. |
| `browser_view.max_agent_actions_per_turn` | `20` | Positive, ≤ `50`. Reaching the limit automatically pauses the browser into `paused` control mode for owner review. |

## Wire feature and state extension

`session.browser_agent_input.v1` is a strict opt-in feature requiring `session.browser_view.v1`, `session.browser_handoff.v1`, and `workspace.session_refs.v1`, advertised only on authenticated non-stdio/non-ingress/non-external WebSockets when `browser_view.agent_input_enabled` is true. No new RPC methods are added; existing `session/browser/read`, `session/browser/watch`, and `session/browser/control/*` handle state delivery and owner interruption.

- **Additive `BrowserViewState.agent_action`** (included when `session.browser_agent_input.v1` is negotiated; omitted otherwise):
  `{available: bool, sequence: u64, kind?: "observe"|"click_at"|"hover"|"scroll"|"press_key"|"type", x?: number, y?: number, label?: string, status: "idle"|"ok"|"paused"|"blocked", detail?: string, at?: RFC3339, steps_used: u32, max_steps: u32}`.
- Payloads carry sanitized coordinates and non-secret short labels only — never input values, passwords, cookies, tokens, or raw HTML. When control mode is `"private"`, `observe` and agent actions are refused and `agent_action` emits no coordinates or labels.

## Semantics and safety rules

1. **Viewport observation (`observe`)**: Captures a bounded JPEG (≤ `1280×720`, ≤ `192 KiB`, never in `"private"`/`"human"`/`"paused"` mode), attaches it to `ToolResult.model_media`, and returns `browser_generation`, `page_generation`, viewport metrics, and a sanitized interactive element list (`ref_id`, `tag`, `role`, `input_type`, `sensitive`, `effect`, short `label`, center `x`/`y`, `width`/`height`) piercing open Shadow DOM without ever reading input values.
2. **Generation-checked input (`click_at`, `hover`, `scroll`, `press_key`)**: Requires matching `page_generation` and live document loader; any mismatch returns `stale_frame` without dispatching CDP input.
3. **Side-effect and sensitive-field protection**: `click_at` inspects `elementsFromPoint` (including open Shadow DOM) and `press_key("Enter"|"Space")` inspects `activeElement` before dispatching. Submit controls (and `Enter` inside form inputs) and `<a download>` links route into the existing N182 one-time approval flow (`browser_submit` / `browser_download`); password/OTP/payment inputs are refused (`sensitive_input_refused`) with guidance to use N176 private handoff and zero echo of input text in logs, tool output, or artifacts.
4. **Per-hop redirect and popup protection**: CDP `Fetch.enable` validates every HTTP 30x, `<meta refresh>`, JS `location=`, and subresource request against `allowed_origins` and SSRF rules before network connection, and blocks cross-origin non-read-only requests when `effects_enabled` is true. `window.open` / `target="_blank"` are prevented from spawning untracked popups.
5. **Step circuit breaker**: Exceeding `max_agent_actions_per_turn` transitions the session browser to `"paused"` control mode until the owner resumes or takes control.

## Acceptance

Verify with real Core, real Chrome, and real `octoscode-web`:
- Selector-free custom button, below-the-fold form field, and keyboard `Tab` fixture completed via `observe` + `click_at`/`scroll`/`press_key`, visible live in `BrowserTab` with lightweight action indicator and immediate owner takeover interruption.
- `click_at` on submit, `press_key("Enter")` inside a form, and `click_at` on `<a download>` all trigger N182 one-time approval (counter unchanged on deny/page change/revocation/expiry); typing into `input[type="password"]` is refused with zero occurrences of a synthetic password token in logs, context, or artifacts.
- Stale `page_generation` after navigation/reload returns `stale_frame`; HTTP 302 and JS `location=` redirects to disallowed origins or private loopback hosts are blocked by CDP with zero frame leakage.
- Exceeding `max_agent_actions_per_turn` pauses automatically; default-off behavior leaves legacy servers and N176/N182 unchanged.
