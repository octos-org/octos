//! Native static Web UI hosting with SPA routing and zero-restart atomic asset swaps.
//!
//! Resolves `web_dir` freshly per request so replacing the directory or flipping a
//! symlink (rename a staged link over the current one) serves the new frontend without
//! restarting `octos serve` or disconnecting active WebSocket sessions.

use std::io;
use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::http::header::{
    ACCEPT, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE, REFERRER_POLICY, UPGRADE,
    X_CONTENT_TYPE_OPTIONS,
};
use axum::response::Response;
use percent_encoding::percent_decode_str;
use tokio::fs::{self, File};
use tokio_util::io::ReaderStream;

/// Only explicit Octos handlers may upgrade WebSockets. A typo in an API or
/// OASP endpoint must never look like a successful request for the Web UI.
pub(crate) async fn serve_web_asset(
    State(web_dir): State<PathBuf>,
    request: Request,
) -> Result<Response, StatusCode> {
    if request.headers().contains_key(UPGRADE) {
        return Err(StatusCode::NOT_FOUND);
    }
    let decoded = percent_decode_str(request.uri().path())
        .decode_utf8()
        .map_err(|_| StatusCode::NOT_FOUND)?;
    let rel = decoded.trim_matches('/');
    if rel.contains(['\0', '\\', ':']) || rel.split('/').any(|p| p.starts_with('.')) {
        return Err(StatusCode::NOT_FOUND);
    }

    // Public snapshot viewers belong on a separate origin.
    let top = rel.split('/').next().unwrap_or_default();
    if ["api", "healthz", "pair", "v1", "oasp", "share"]
        .iter()
        .any(|reserved| top.eq_ignore_ascii_case(reserved))
    {
        return Err(StatusCode::NOT_FOUND);
    }

    let immutable = top == "assets";
    let navigation = request
        .headers()
        .get(ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value.split(',').any(|part| {
                part.split(';')
                    .next()
                    .is_some_and(|media| media.trim().eq_ignore_ascii_case("text/html"))
            })
        });
    let path =
        if rel.is_empty() || (navigation && !immutable && Path::new(rel).extension().is_none()) {
            "index.html"
        } else {
            rel
        };
    let (file, len) = open_asset(&web_dir, path)
        .await
        .map_err(|err| match err.kind() {
            io::ErrorKind::NotFound
            | io::ErrorKind::NotADirectory
            | io::ErrorKind::PermissionDenied => StatusCode::NOT_FOUND,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        })?;
    let cache = if immutable {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    Response::builder()
        .header(CONTENT_TYPE, static_mime(Path::new(path)))
        .header(CONTENT_LENGTH, len)
        .header(CACHE_CONTROL, cache)
        .header(X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(REFERRER_POLICY, "no-referrer")
        .body(Body::from_stream(ReaderStream::new(file)))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

pub(crate) async fn open_asset(dir: &Path, rel: &str) -> io::Result<(File, u64)> {
    // Resolve the release link once per request. An in-flight read retains its
    // file descriptor while the next request can pick up the new release.
    let root = fs::canonicalize(dir).await?;
    let path = fs::canonicalize(root.join(rel)).await?;
    if !path.starts_with(&root) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let file = File::open(path).await?;
    let meta = file.metadata().await?;
    if !meta.is_file() {
        return Err(io::ErrorKind::NotFound.into());
    }
    Ok((file, meta.len()))
}

fn static_mime(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    match ext.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json; charset=utf-8",
        "webmanifest" => "application/manifest+json",
        "wasm" => "application/wasm",
        "gz" => "application/gzip",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "txt" | "md" => "text/plain; charset=utf-8",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::sync::Arc;

    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode, header};
    use octos_store::Store;
    use tower::ServiceExt as _;

    use crate::{AppState, HarnessTurnBackend, ServerConfig, build_router};

    fn test_router(web_dir: std::path::PathBuf) -> (tempfile::TempDir, axum::Router) {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let backend = Arc::new(HarnessTurnBackend::new());
        let mut cfg = ServerConfig::new(
            SocketAddr::from(([127, 0, 0, 1], 0)),
            false,
            dir.path().to_path_buf(),
        );
        cfg.web_dir = Some(web_dir);
        let state = AppState::new(cfg, store, backend);
        (dir, build_router(state))
    }

    #[tokio::test]
    async fn serves_spa_immutable_assets_and_404s_missing_files_or_api() {
        let web = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(web.path().join("assets")).unwrap();
        std::fs::create_dir_all(web.path().join("share")).unwrap();
        std::fs::write(
            web.path().join("index.html"),
            "<!doctype html><title>v1</title>",
        )
        .unwrap();
        std::fs::write(
            web.path().join("share/index.html"),
            "<!doctype html><title>share</title>",
        )
        .unwrap();
        std::fs::write(web.path().join("assets/app-123.js"), "console.log('ok');").unwrap();

        let (_store_dir, app) = test_router(web.path().to_path_buf());

        // Root serves index.html with no-cache.
        let res = app
            .clone()
            .oneshot(Request::get("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers()[header::CACHE_CONTROL], "no-cache");
        assert_eq!(
            res.headers()[header::CONTENT_TYPE],
            "text/html; charset=utf-8"
        );
        let body = to_bytes(res.into_body(), 1024).await.unwrap();
        assert!(String::from_utf8_lossy(&body).contains("<title>v1</title>"));

        // Hashed asset serves immutable cache header and JS mime.
        let res = app
            .clone()
            .oneshot(
                Request::get("/assets/app-123.js")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            res.headers()[header::CACHE_CONTROL],
            "public, max-age=31536000, immutable"
        );
        assert_eq!(
            res.headers()[header::CONTENT_TYPE],
            "text/javascript; charset=utf-8"
        );

        // Client-side SPA route without extension falls back to index.html.
        let res = app
            .clone()
            .oneshot(
                Request::get("/notebook/session-1")
                    .header(header::ACCEPT, "text/html,application/xhtml+xml")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = to_bytes(res.into_body(), 1024).await.unwrap();
        assert!(String::from_utf8_lossy(&body).contains("<title>v1</title>"));

        for path in [
            "/api/does-not-exist",
            "/%61pi/ui-protocol/ws",
            "/pair/info",
            "/v1/oasp/ws",
            "/oasp/status",
            "/share/",
            "/share/index.html",
            "/Share/index.html",
            "/assets/missing.js",
            "/assets/unknown",
            "/%2e%2e/etc/passwd",
        ] {
            let res = app
                .clone()
                .oneshot(
                    Request::get(path)
                        .header(header::ACCEPT, "text/html")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::NOT_FOUND, "{path}");
        }
    }

    #[tokio::test]
    async fn public_web_files_do_not_make_octos_apis_public() {
        let web = tempfile::tempdir().unwrap();
        std::fs::write(web.path().join("index.html"), "hello").unwrap();
        let (_store_dir, app) = test_router(web.path().to_path_buf());

        let res = app
            .clone()
            .oneshot(Request::head("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers()[header::CONTENT_LENGTH], "5");
        assert!(to_bytes(res.into_body(), 0).await.unwrap().is_empty());

        for url in [
            "/api/auth/me",
            "/api/ui-protocol/ws",
            "/api/audio/voice/ws",
            "/api/sessions/example/oasp/anchors",
        ] {
            let res = app
                .clone()
                .oneshot(Request::get(url).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "{url}");
        }
    }

    #[tokio::test]
    async fn unknown_websocket_and_json_routes_never_return_spa_html() {
        let web = tempfile::tempdir().unwrap();
        std::fs::write(web.path().join("index.html"), "<title>App</title>").unwrap();
        let (_store_dir, app) = test_router(web.path().to_path_buf());

        for req in [
            Request::get("/unknown").header(header::ACCEPT, "application/json"),
            Request::get("/").header(header::UPGRADE, "websocket"),
            Request::get("/unknown/ws")
                .header(header::ACCEPT, "text/html")
                .header(header::UPGRADE, "websocket"),
        ] {
            let res = app
                .clone()
                .oneshot(req.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::NOT_FOUND);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn atomic_symlink_swap_updates_served_frontend_without_restart() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let v1 = root.path().join("v1");
        let v2 = root.path().join("v2");
        std::fs::create_dir_all(&v1).unwrap();
        std::fs::create_dir_all(&v2).unwrap();
        std::fs::write(v1.join("index.html"), "<title>release-1</title>").unwrap();
        std::fs::write(v2.join("index.html"), "<title>release-2</title>").unwrap();

        let current = root.path().join("current");
        symlink(&v1, &current).unwrap();

        let (_store_dir, app) = test_router(current.clone());

        symlink(v2.join("index.html"), v1.join("external.html")).unwrap();
        let outside = app
            .clone()
            .oneshot(Request::get("/external.html").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(outside.status(), StatusCode::NOT_FOUND);

        let r1 = app
            .clone()
            .oneshot(Request::get("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        // Atomic symlink flip via temp link + rename.
        let staging = root.path().join("current.next");
        symlink(&v2, &staging).unwrap();
        std::fs::rename(&staging, &current).unwrap();

        let r2 = app
            .oneshot(Request::get("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        // The response already opened on release 1 finishes on that version.
        let b1 = to_bytes(r1.into_body(), 1024).await.unwrap();
        assert_eq!(b1, "<title>release-1</title>");
        let b2 = to_bytes(r2.into_body(), 1024).await.unwrap();
        assert_eq!(b2, "<title>release-2</title>");
    }
}
