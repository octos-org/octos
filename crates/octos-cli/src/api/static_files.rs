//! Embedded static file serving for the built-in Web UI.

use std::sync::Arc;

use axum::extract::State;
use axum::http::{StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use rust_embed::Embed;

use super::AppState;

#[derive(Embed)]
#[folder = "static/"]
struct Assets;

/// Abstraction over the embedded asset store so the route logic can be
/// exercised in tests without rebuilding the binary with a different
/// `static/` tree. Production uses the `rust-embed`-generated [`Assets`].
trait AssetStore {
    fn get(&self, path: &str) -> Option<Vec<u8>>;
}

struct EmbeddedAssets;

impl AssetStore for EmbeddedAssets {
    fn get(&self, path: &str) -> Option<Vec<u8>> {
        Assets::get(path).map(|f| f.data.to_vec())
    }
}

/// The SPA entry file, shared by the serve-time branches below and the
/// doctor introspection so the two surfaces cannot drift apart.
const ADMIN_INDEX: &str = "admin/index.html";

/// Doctor introspection (#2384): one web UI bundle's availability to this
/// binary, with the script that produces it — the same remediation the 503
/// responses below hand out at serve time.
pub(crate) struct UiBundleStatus {
    /// Human-readable bundle name with its serve route, e.g. `admin (/admin)`.
    pub(crate) label: &'static str,
    /// Build script that produces the bundle, relative to the repo root.
    pub(crate) build_script: &'static str,
    /// Whether the bundle is available to this binary. Compile-time embed in
    /// release; debug builds fall back to reading the folder on disk at
    /// runtime (rust-embed's default), so there the flag reflects the
    /// checkout's current `static/` contents.
    pub(crate) embedded: bool,
}

/// Which web UI bundles this binary can serve. The SPAs live in gitignored
/// `static/admin/` and only exists when its build script ran
/// before the cargo build, so a fresh-clone build has no UI
/// bundle and every UI route serves the 503 JSONs below — doctor surfaces
/// that before the first `octos serve` instead of at it (#2384).
pub(crate) fn embedded_ui_bundles() -> [UiBundleStatus; 1] {
    ui_bundles_from_store(&EmbeddedAssets)
}

fn ui_bundles_from_store(assets: &dyn AssetStore) -> [UiBundleStatus; 1] {
    let mut admin = bundle_status(
        assets,
        "admin (/admin)",
        "./scripts/build-dashboard.sh",
        ADMIN_INDEX,
    );
    // Serve-time parity with the Bug-3 guard (#958): an index.html that
    // references hashed assets missing from the bundle 503s at every /admin
    // path, so present-but-inconsistent must not count as available here
    // either.
    if admin.embedded
        && let Some(index) = assets.get(ADMIN_INDEX)
    {
        admin.embedded = admin_index_missing_assets(assets, &index).is_none();
    }
    [admin]
}

fn bundle_status(
    assets: &dyn AssetStore,
    label: &'static str,
    build_script: &'static str,
    index: &str,
) -> UiBundleStatus {
    UiBundleStatus {
        label,
        build_script,
        embedded: assets.get(index).is_some(),
    }
}

/// Fallback handler: serves embedded static files, falls back to admin/index.html for SPA routing.
/// The admin dashboard SPA handles all UI routes (login, profiles, users, etc.).
///
/// The React SPA uses `basename="/admin"`, so all UI paths must start with `/admin/`.
/// Non-matching paths are redirected to `/admin/` so that React Router can
/// handle them.
pub async fn static_handler(State(state): State<Arc<AppState>>, uri: Uri) -> Response {
    serve_with(&EmbeddedAssets, &state, uri.path()).await
}

async fn serve_with<A: AssetStore>(assets: &A, state: &AppState, request_path: &str) -> Response {
    let path = request_path.trim_start_matches('/');

    // API / infrastructure paths must NEVER fall through to the SPA
    // redirect. If a request reached this handler with such a prefix the
    // route simply isn't registered — return `404 Not Found` as JSON so
    // API clients see a clean error instead of a `307 -> /admin/` that
    // (a) breaks Playwright's `apiRequestContext` max-redirect cap and
    // (b) hands an HTML body to a caller that asked for `text/event-stream`
    // or JSON. Documented surfaces like `/api/events/harness` hit this
    // branch when the route was planned but never wired.
    if is_api_or_infra_path(path) {
        let body = serde_json::json!({
            "error": "not_found",
            "path": format!("/{path}"),
        });
        return (
            StatusCode::NOT_FOUND,
            [(header::CONTENT_TYPE, "application/json")],
            body.to_string(),
        )
            .into_response();
    }

    // Root "/" → serve landing page only in cloud mode, otherwise
    // redirect to /admin/ (or 503 when no bundle is present — see Bug 2
    // below).
    if path.is_empty() {
        if matches!(state.deployment_mode, crate::config::DeploymentMode::Cloud) {
            if let Some(data) = assets.get("landing.html") {
                return serve_file("landing.html", &data);
            }
        }
        return redirect_to_admin_or_503(assets);
    }

    // Serve exact embedded asset (e.g. admin/assets/index-xxx.js).
    if let Some(data) = assets.get(path) {
        return serve_file(path, &data);
    }

    // Try under admin/ prefix (e.g. /assets/foo.js → admin/assets/foo.js)
    let admin_path = format!("admin/{path}");
    if let Some(data) = assets.get(&admin_path) {
        return serve_file(&admin_path, &data);
    }

    // Admin SPA fallback. Segment-match rather than `starts_with("admin")`
    // so sibling paths like `/administrator` are not hijacked. When the bundle is present, serve `admin/index.html`
    // so React Router can handle client-side routing. When the bundle
    // is missing — Bug 2 against release/coding-blue: binaries shipped
    // without running `scripts/build-dashboard.sh` leave `static/admin/`
    // populated with hashed asset files but no `index.html` — the
    // handler used to fall through to `307 Location: /admin/`, which
    // itself 307'd back here, and the browser hit
    // `ERR_TOO_MANY_REDIRECTS`. Short-circuit to 503 so the failure is
    // diagnosable instead of an infinite loop.
    //
    // Bug 3 (regression #958 → mini5 deploy 2026-05-13): a binary built
    // from a checkout where the committed `admin/index.html` references
    // hash-named JS/CSS that were never produced by a local
    // `build-dashboard.sh` (the tracked `index.html` survives the
    // ephemeral-bundle gitignore) embeds an `index.html` whose `<script
    // src="/admin/assets/index-XXX.js">` resolves to a 200 SPA-fallback
    // body (i.e. itself), so the browser's module loader silently fails
    // and the user sees a blank page. Detect that case at serve time
    // and return 503 with a structured `bundle_inconsistent` body so
    // the operator gets a diagnostic instead of a silent blank UI.
    if path == "admin" || path.starts_with("admin/") {
        if let Some(data) = assets.get(ADMIN_INDEX) {
            if let Some(missing) = admin_index_missing_assets(assets, &data) {
                return admin_bundle_inconsistent_response(missing);
            }
            return serve_file("admin/index.html", &data);
        }
        return admin_bundle_missing_response();
    }

    // Catch-all: redirect stray non-API UI paths to /admin/. Must guard on
    // the target bundle's index.html — otherwise the redirect target
    // itself 307s and the browser loops.
    redirect_to_admin_or_503(assets)
}

/// Scan an embedded `admin/index.html` body for `/admin/assets/index-*.{js,css}`
/// references and return the list of asset paths that are NOT present in the
/// embedded asset store. Returns `None` when every reference resolves
/// (or when there are no asset references, e.g. a stub HTML used in tests).
///
/// Defensive guard against Bug 3 — when the deploy binary's `index.html`
/// references hash-named bundles that were never produced (a tracked
/// `index.html` survives the ephemeral-bundle gitignore even after the
/// matching `assets/*` are untracked), the SPA falls back to itself at
/// 200, the browser's `<script type="module">` errors silently, and the
/// user sees a blank `<div id="root">`. Surfacing the mismatch as 503
/// gives the operator a clear `bundle_inconsistent` diagnostic.
fn admin_index_missing_assets(assets: &dyn AssetStore, html: &[u8]) -> Option<Vec<String>> {
    let html = std::str::from_utf8(html).ok()?;
    let mut missing = Vec::new();
    // We don't pull in `regex` here — the structure of a Vite-emitted
    // `index.html` is stable enough that scan-and-extract on the literal
    // prefix `/admin/assets/` is both sufficient and zero-dep.
    let needle = "/admin/assets/";
    let mut cursor = 0;
    while let Some(rel) = html[cursor..].find(needle) {
        let start = cursor + rel + 1; // strip the leading '/'
        let tail = &html[start..];
        // Scan to the first character that can't appear in an asset path
        // — quote, angle-bracket, whitespace, or end-of-string. The
        // hash-named filenames are `index-<base64ish>.{js,css}`.
        let end = tail
            .find(|c: char| c == '"' || c == '\'' || c == '<' || c == '>' || c.is_whitespace())
            .unwrap_or(tail.len());
        let asset_path = &tail[..end];
        if !asset_path.is_empty() && assets.get(asset_path).is_none() {
            missing.push(asset_path.to_string());
        }
        cursor = start + end;
    }
    if missing.is_empty() {
        None
    } else {
        Some(missing)
    }
}

fn admin_bundle_inconsistent_response(missing: Vec<String>) -> Response {
    let body = serde_json::json!({
        "error": "admin_bundle_inconsistent",
        "message":
            "The embedded admin/index.html references asset files that are not in the bundle. \
             Run ./scripts/build-dashboard.sh + rebuild octos-cli (do NOT pass --skip-dashboard) \
             so index.html and assets/ are produced together.",
        "missing": missing,
    });
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [(header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}

/// Redirect to `/admin/` when the admin bundle is present; otherwise
/// return a 503 so the caller sees a diagnosable "admin bundle missing"
/// JSON body instead of being fed into an infinite redirect loop.
fn redirect_to_admin_or_503<A: AssetStore>(assets: &A) -> Response {
    if assets.get("admin/index.html").is_some() {
        return (
            StatusCode::TEMPORARY_REDIRECT,
            [(header::LOCATION, "/admin/")],
            "",
        )
            .into_response();
    }
    admin_bundle_missing_response()
}

fn admin_bundle_missing_response() -> Response {
    let body = serde_json::json!({
        "error": "admin_bundle_missing",
        "message":
            "Run ./scripts/build-dashboard.sh + rebuild octos-cli to include the admin dashboard.",
    });
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [(header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}

/// Returns true when `path` (already stripped of the leading `/`) targets
/// an API, webhook, or internal surface. Segment-match so sibling names
/// like `apibackup` fall through to the admin redirect rather than being
/// hijacked by the 404 branch.
fn is_api_or_infra_path(path: &str) -> bool {
    for prefix in ["api", "webhook", "internal"] {
        if path == prefix || path.starts_with(&format!("{prefix}/")) {
            return true;
        }
    }
    false
}

fn serve_file(path: &str, data: &[u8]) -> Response {
    let mime = match path.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js") => "application/javascript; charset=utf-8",
        Some("json") => "application/json",
        Some("png") => "image/png",
        Some("svg") => "image/svg+xml",
        Some("ico") => "image/x-icon",
        _ => "application/octet-stream",
    };

    // HTML files: no-cache so the browser always fetches the latest index.html
    // Asset files (with content hash in name): cache for 1 year
    let cache_control = if path.ends_with(".html") {
        "no-cache, no-store, must-revalidate"
    } else if path.contains("/assets/") {
        "public, max-age=31536000, immutable"
    } else {
        "public, max-age=3600"
    };

    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, mime),
            (header::CACHE_CONTROL, cache_control),
        ],
        data.to_vec(),
    )
        .into_response()
}
