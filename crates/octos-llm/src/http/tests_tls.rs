use super::tests::{sample_request, spawn_mock_http_server};
use super::*;
use crate::StopReason;
use futures::StreamExt;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn read_full_http_request(socket: &mut tokio::net::TcpStream) -> String {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        let n = socket.read(&mut tmp).await.unwrap_or(0);
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let header_end = pos + 4;
            let headers = String::from_utf8_lossy(&buf[..header_end]);
            let content_len = headers
                .lines()
                .find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    k.eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            if buf.len() >= header_end + content_len {
                break;
            }
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

async fn spawn_mock_oauth_server(token: &'static str) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let _ = read_full_http_request(&mut socket).await;
        let body =
            format!(r#"{{"access_token":"{token}","expires_in":3600,"token_type":"Bearer"}}"#);
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = socket.write_all(resp.as_bytes()).await;
        let _ = socket.shutdown().await;
    });
    (format!("http://{addr}/token"), server)
}

#[tokio::test]
async fn vertex_gemini_and_anthropic_end_to_end_streaming_and_redaction() {
    // Missing credential produces clear error.
    let missing = HttpProvider::new(
        Protocol::VertexGemini,
        "https://aiplatform.googleapis.com",
        None,
        "gemini-2.5-pro",
    )
    .err()
    .expect("VertexGemini without SA JSON must fail");
    assert!(missing.to_string().contains("VERTEX_SA_JSON"), "{missing}");

    // Security: production `HttpProvider::new` MUST refuse filesystem paths and
    // attacker-controlled `token_uri` values (SSRF / arbitrary host file read prevention).
    let dir = tempfile::tempdir().unwrap();
    let sa_path = dir.path().join("host-sa.json");
    let sa_official = crate::vertex::test_support::test_service_account_json(
        "https://oauth2.googleapis.com/token",
    );
    std::fs::write(&sa_path, &sa_official).unwrap();
    assert!(
        HttpProvider::new(
            Protocol::VertexGemini,
            "https://aiplatform.googleapis.com",
            Some(sa_path.to_string_lossy().into_owned()),
            "gemini-2.5-pro",
        )
        .is_err(),
        "HttpProvider::new must never read local SA file paths"
    );
    let bad_token_uri_sa = crate::vertex::test_support::test_service_account_json(
        "http://169.254.169.254/computeMetadata/v1/",
    );
    assert!(
        HttpProvider::new(
            Protocol::VertexGemini,
            "https://aiplatform.googleapis.com",
            Some(bad_token_uri_sa),
            "gemini-2.5-pro",
        )
        .is_err(),
        "HttpProvider::new must reject non-Google token_uri"
    );

    // Official flag is true on global and regional Vertex hosts.
    let official_provider = HttpProvider::new(
        Protocol::VertexAnthropic,
        "https://us-east5-aiplatform.googleapis.com",
        Some(sa_official),
        "claude-opus-4-6",
    )
    .unwrap();
    assert!(official_provider.official);

    // 1. End-to-end VertexGemini mock OAuth -> Bearer token -> Vertex SSE stream.
    let (oauth_url_g, oauth_srv_g) = spawn_mock_oauth_server("ya29.vertex-gemini-tok").await;
    let vertex_listener_g = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let vertex_addr_g = vertex_listener_g.local_addr().unwrap();
    let captured_g = Arc::new(std::sync::Mutex::new(String::new()));
    let captured_g_srv = captured_g.clone();
    let vertex_srv_g = tokio::spawn(async move {
        let (mut socket, _) = vertex_listener_g.accept().await.unwrap();
        let req = read_full_http_request(&mut socket).await;
        *captured_g_srv.lock().unwrap() = req;
        let sse = concat!(
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"from vertex gemini\"}]}}]}\n\n",
            "data: {\"candidates\":[{\"content\":{\"parts\":[]},\"finishReason\":\"STOP\"}]}\n\n"
        );
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            sse.len(),
            sse
        );
        let _ = socket.write_all(resp.as_bytes()).await;
        let _ = socket.shutdown().await;
    });

    let sa_g = crate::vertex::test_support::test_service_account_json(&oauth_url_g);
    let provider_g = HttpProvider::new_vertex_for_test(
        Protocol::VertexGemini,
        &format!("http://{vertex_addr_g}"),
        &sa_g,
        "models/gemini-2.5-pro",
    )
    .unwrap();
    assert!(!provider_g.official);
    let events_g: Vec<_> = provider_g.stream(sample_request()).collect().await;
    oauth_srv_g.await.unwrap();
    vertex_srv_g.await.unwrap();

    assert!(
        events_g
            .iter()
            .any(|e| matches!(e, Ok(Event::TextDelta(t)) if t == "from vertex gemini")),
        "{events_g:?}"
    );
    assert!(
        events_g.iter().any(|e| matches!(
            e,
            Ok(Event::Done {
                reason: StopReason::EndTurn,
                ..
            })
        )),
        "{events_g:?}"
    );
    let req_g = captured_g.lock().unwrap().clone();
    let (headers_g, _) = req_g.split_once("\r\n\r\n").unwrap();
    let first_line_g = headers_g.lines().next().unwrap();
    assert!(
        first_line_g.starts_with(
            "POST /v1/projects/test-gcp-project/locations/global/publishers/google/models/gemini-2.5-pro:streamGenerateContent?alt=sse "
        ),
        "unexpected VertexGemini request line: {first_line_g}"
    );
    let lower_headers_g = headers_g.to_ascii_lowercase();
    assert!(
        lower_headers_g.contains("authorization: bearer ya29.vertex-gemini-tok"),
        "{headers_g}"
    );
    assert!(!lower_headers_g.contains("x-goog-api-key"), "{headers_g}");
    assert!(!first_line_g.contains("key="), "{first_line_g}");

    // 2. End-to-end VertexAnthropic mock OAuth -> Bearer token -> Vertex SSE stream.
    let (oauth_url_a, oauth_srv_a) = spawn_mock_oauth_server("ya29.vertex-claude-tok").await;
    let vertex_listener_a = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let vertex_addr_a = vertex_listener_a.local_addr().unwrap();
    let captured_a = Arc::new(std::sync::Mutex::new(String::new()));
    let captured_a_srv = captured_a.clone();
    let vertex_srv_a = tokio::spawn(async move {
        let (mut socket, _) = vertex_listener_a.accept().await.unwrap();
        let req = read_full_http_request(&mut socket).await;
        *captured_a_srv.lock().unwrap() = req;
        let sse = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":5}}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"from vertex claude\"}}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":4}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
        );
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            sse.len(),
            sse
        );
        let _ = socket.write_all(resp.as_bytes()).await;
        let _ = socket.shutdown().await;
    });

    let sa_a = crate::vertex::test_support::test_service_account_json(&oauth_url_a);
    let provider_a = HttpProvider::new_vertex_for_test(
        Protocol::VertexAnthropic,
        &format!("http://{vertex_addr_a}/v1/locations/us-east5"),
        &sa_a,
        "claude-sonnet-4-5@20250929",
    )
    .unwrap();
    let events_a: Vec<_> = provider_a.stream(sample_request()).collect().await;
    oauth_srv_a.await.unwrap();
    vertex_srv_a.await.unwrap();

    assert!(
        events_a
            .iter()
            .any(|e| matches!(e, Ok(Event::TextDelta(t)) if t == "from vertex claude")),
        "{events_a:?}"
    );
    assert!(
        events_a.iter().any(|e| matches!(
            e,
            Ok(Event::Done {
                reason: StopReason::EndTurn,
                ..
            })
        )),
        "{events_a:?}"
    );
    let req_a = captured_a.lock().unwrap().clone();
    let (headers_a, body_a) = req_a.split_once("\r\n\r\n").unwrap();
    let first_line_a = headers_a.lines().next().unwrap();
    assert!(
        first_line_a.starts_with(
            "POST /v1/projects/test-gcp-project/locations/us-east5/publishers/anthropic/models/claude-sonnet-4-5@20250929:streamRawPredict "
        ),
        "unexpected VertexAnthropic request line: {first_line_a}"
    );
    let lower_headers_a = headers_a.to_ascii_lowercase();
    assert!(
        lower_headers_a.contains("authorization: bearer ya29.vertex-claude-tok"),
        "{headers_a}"
    );
    assert!(!lower_headers_a.contains("x-api-key"), "{headers_a}");
    assert!(
        !lower_headers_a.contains("anthropic-version"),
        "{headers_a}"
    );
    let parsed_body_a: Value = serde_json::from_str(body_a).unwrap();
    assert_eq!(parsed_body_a["anthropic_version"], "vertex-2023-10-16");
    assert!(parsed_body_a.get("model").is_none());

    // 3. Vertex error body echoing Bearer token must be redacted.
    let (oauth_url_e, oauth_srv_e) = spawn_mock_oauth_server("ya29.secret-leak-check").await;
    let err_body = "denied for token ya29.secret-leak-check";
    let err_resp = format!(
        "HTTP/1.1 403 Forbidden\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        err_body.len(),
        err_body
    );
    let (err_base_url, _hits, err_srv) = spawn_mock_http_server(vec![err_resp]).await;
    let sa_e = crate::vertex::test_support::test_service_account_json(&oauth_url_e);
    let provider_e = HttpProvider::new_vertex_for_test(
        Protocol::VertexGemini,
        &err_base_url,
        &sa_e,
        "gemini-2.5-pro",
    )
    .unwrap();
    let events_e: Vec<_> = provider_e.stream(sample_request()).collect().await;
    oauth_srv_e.await.unwrap();
    err_srv.await.unwrap();
    let err_msg = events_e.last().unwrap().as_ref().unwrap_err().to_string();
    assert!(
        !err_msg.contains("ya29.secret-leak-check"),
        "bearer token leaked: {err_msg}"
    );
    assert!(err_msg.contains("[redacted]"), "{err_msg}");

    // 4. Cached Vertex token hitting HTTP 401 automatically invalidates, refreshes,
    //    and retries once seamlessly on the same turn.
    let oauth_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let oauth_addr = oauth_listener.local_addr().unwrap();
    let oauth_url = format!("http://{oauth_addr}/token");
    let oauth_srv = tokio::spawn(async move {
        for tok in ["ya29.cached-old", "ya29.fresh-new"] {
            let (mut socket, _) = oauth_listener.accept().await.unwrap();
            let _ = read_full_http_request(&mut socket).await;
            let body =
                format!(r#"{{"access_token":"{tok}","expires_in":3600,"token_type":"Bearer"}}"#);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = socket.write_all(resp.as_bytes()).await;
            let _ = socket.shutdown().await;
        }
    });
    let ok_sse = concat!(
        "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"ok-after-refresh\"}]}}]}\n\n",
        "data: {\"candidates\":[{\"content\":{\"parts\":[]},\"finishReason\":\"STOP\"}]}\n\n"
    );
    let ok_resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        ok_sse.len(),
        ok_sse
    );
    let unauth_resp =
        "HTTP/1.1 401 Unauthorized\r\nContent-Length: 7\r\nConnection: close\r\n\r\nrevoked"
            .to_string();
    let (refresh_url, refresh_hits, refresh_srv) =
        spawn_mock_http_server(vec![ok_resp.clone(), unauth_resp, ok_resp]).await;
    let sa_r = crate::vertex::test_support::test_service_account_json(&oauth_url);
    let provider_r = HttpProvider::new_vertex_for_test(
        Protocol::VertexGemini,
        &refresh_url,
        &sa_r,
        "gemini-2.5-pro",
    )
    .unwrap();
    // Turn 1 populates the cache with `ya29.cached-old`.
    let ev1: Vec<_> = provider_r.stream(sample_request()).collect().await;
    assert!(
        ev1.iter()
            .any(|e| matches!(e, Ok(Event::TextDelta(t)) if t == "ok-after-refresh")),
        "{ev1:?}"
    );
    // Turn 2 sends cached token -> 401 -> auto-refreshes to `ya29.fresh-new` -> retries once -> 200 OK.
    let ev2: Vec<_> = provider_r.stream(sample_request()).collect().await;
    oauth_srv.await.unwrap();
    refresh_srv.await.unwrap();
    assert_eq!(refresh_hits.load(Ordering::SeqCst), 3);
    assert!(
        ev2.iter()
            .any(|e| matches!(e, Ok(Event::TextDelta(t)) if t == "ok-after-refresh")),
        "{ev2:?}"
    );
}

// ---- Pure-Rust ephemeral X.509 v3 DER cert helpers (aws-lc-rs, zero committed keys) ----

fn der_tag(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    let len = content.len();
    if len < 0x80 {
        out.push(len as u8);
    } else if len <= 0xff {
        out.push(0x81);
        out.push(len as u8);
    } else {
        out.push(0x82);
        out.push((len >> 8) as u8);
        out.push((len & 0xff) as u8);
    }
    out.extend_from_slice(content);
    out
}

fn der_seq(parts: &[Vec<u8>]) -> Vec<u8> {
    let body: Vec<u8> = parts.iter().flat_map(|p| p.iter().copied()).collect();
    der_tag(0x30, &body)
}

fn der_set(parts: &[Vec<u8>]) -> Vec<u8> {
    let body: Vec<u8> = parts.iter().flat_map(|p| p.iter().copied()).collect();
    der_tag(0x31, &body)
}

fn der_bit_string(bytes: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(bytes.len() + 1);
    body.push(0);
    body.extend_from_slice(bytes);
    der_tag(0x03, &body)
}

fn der_oid(encoded: &[u8]) -> Vec<u8> {
    der_tag(0x06, encoded)
}

fn der_int(bytes: &[u8]) -> Vec<u8> {
    der_tag(0x02, bytes)
}

fn der_name_cn(cn: &str) -> Vec<u8> {
    // OID 2.5.4.3 (commonName) = 55 04 03
    der_seq(&[der_set(&[der_seq(&[
        der_oid(&[0x55, 0x04, 0x03]),
        der_tag(0x0c, cn.as_bytes()),
    ])])])
}

fn der_p256_spki(pub_bytes: &[u8]) -> Vec<u8> {
    // id-ecPublicKey (1.2.840.10045.2.1) + prime256v1 (1.2.840.10045.3.1.7)
    der_seq(&[
        der_seq(&[
            der_oid(&[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01]),
            der_oid(&[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07]),
        ]),
        der_bit_string(pub_bytes),
    ])
}

fn der_ecdsa_sha256_alg() -> Vec<u8> {
    // ecdsa-with-SHA256 (1.2.840.10045.4.3.2)
    der_seq(&[der_oid(&[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02])])
}

fn der_validity() -> Vec<u8> {
    // 2020-01-01 .. 2099-01-01 (GeneralizedTime)
    der_seq(&[
        der_tag(0x18, b"20200101000000Z"),
        der_tag(0x18, b"20990101000000Z"),
    ])
}

fn sign_x509_cert(
    serial: u8,
    issuer_cn: &str,
    subject_cn: &str,
    subject_pub: &[u8],
    signer: &aws_lc_rs::signature::EcdsaKeyPair,
    is_ca: bool,
) -> Vec<u8> {
    let mut exts = Vec::new();
    // basicConstraints (2.5.29.19)
    let bc_val = if is_ca {
        der_seq(&[der_tag(0x01, &[0xff])])
    } else {
        der_seq(&[])
    };
    exts.push(der_seq(&[
        der_oid(&[0x55, 0x1d, 0x13]),
        der_tag(0x01, &[0xff]),
        der_tag(0x04, &bc_val),
    ]));
    if is_ca {
        // keyUsage (2.5.29.15): keyCertSign (bit 5 -> 0x04, 2 unused bits)
        let ku = der_tag(0x03, &[0x02, 0x04]);
        exts.push(der_seq(&[
            der_oid(&[0x55, 0x1d, 0x0f]),
            der_tag(0x01, &[0xff]),
            der_tag(0x04, &ku),
        ]));
    } else {
        // subjectAltName (2.5.29.17): DNS:localhost + IP:127.0.0.1
        let san = der_seq(&[der_tag(0x82, b"localhost"), der_tag(0x87, &[127, 0, 0, 1])]);
        exts.push(der_seq(&[
            der_oid(&[0x55, 0x1d, 0x11]),
            der_tag(0x04, &san),
        ]));
        // extendedKeyUsage (2.5.29.37): serverAuth (1.3.6.1.5.5.7.3.1)
        let eku = der_seq(&[der_oid(&[0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01])]);
        exts.push(der_seq(&[
            der_oid(&[0x55, 0x1d, 0x25]),
            der_tag(0x04, &eku),
        ]));
    }
    let tbs = der_seq(&[
        der_tag(0xa0, &der_int(&[0x02])), // v3
        der_int(&[serial]),
        der_ecdsa_sha256_alg(),
        der_name_cn(issuer_cn),
        der_validity(),
        der_name_cn(subject_cn),
        der_p256_spki(subject_pub),
        der_tag(0xa3, &der_seq(&exts)),
    ]);
    let rng = aws_lc_rs::rand::SystemRandom::new();
    let sig = signer.sign(&rng, &tbs).unwrap();
    der_seq(&[tbs, der_ecdsa_sha256_alg(), der_bit_string(sig.as_ref())])
}

fn pem_wrap(label: &str, der: &[u8]) -> String {
    use base64::Engine;
    let b64 = base64::engine::general_purpose::STANDARD.encode(der);
    let mut out = format!("-----BEGIN {label}-----\n");
    for chunk in b64.as_bytes().chunks(64) {
        out.push_str(std::str::from_utf8(chunk).unwrap());
        out.push('\n');
    }
    out.push_str(&format!("-----END {label}-----\n"));
    out
}

struct EphemeralPki {
    ca_pem: String,
    leaf_der: Vec<u8>,
    leaf_key_pkcs8_der: Vec<u8>,
}

fn generate_ephemeral_pki(ca_cn: &str) -> EphemeralPki {
    use aws_lc_rs::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair};
    let rng = aws_lc_rs::rand::SystemRandom::new();
    let ca_pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
    let ca_pair =
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, ca_pkcs8.as_ref()).unwrap();
    let ca_der = sign_x509_cert(
        1,
        ca_cn,
        ca_cn,
        ca_pair.public_key().as_ref(),
        &ca_pair,
        true,
    );

    let leaf_pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
    let leaf_pair =
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, leaf_pkcs8.as_ref()).unwrap();
    let leaf_der = sign_x509_cert(
        2,
        ca_cn,
        "localhost",
        leaf_pair.public_key().as_ref(),
        &ca_pair,
        false,
    );
    EphemeralPki {
        ca_pem: pem_wrap("CERTIFICATE", &ca_der),
        leaf_der,
        leaf_key_pkcs8_der: leaf_pkcs8.as_ref().to_vec(),
    }
}

async fn spawn_https_ok_server(
    leaf_der: Vec<u8>,
    key_pkcs8_der: Vec<u8>,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    use rustls_pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let server_cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(leaf_der)],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_pkcs8_der)),
        )
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_cfg));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        if let Ok((tcp, _)) = listener.accept().await
            && let Ok(mut tls) = acceptor.accept(tcp).await
        {
            let mut buf = [0u8; 1024];
            let _ = tls.read(&mut buf).await;
            let _ = tls
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .await;
            let _ = tls.shutdown().await;
        }
    });
    (addr, task)
}

#[tokio::test]
async fn tls_rootless_fallback_enterprise_ca_bad_cert_and_oasp_no_http_client() {
    // Subprocess runner avoids `unsafe { std::env::set_var }` while exercising real
    // process-level `SSL_CERT_FILE` / `SSL_CERT_DIR` loading in `rustls-platform-verifier`.
    if let Ok(mode) = std::env::var("OCTOS_TLS_CHILD_MODE") {
        match mode.as_str() {
            "rootless_fallback" => {
                // Explicit `SSL_CERT_FILE` points nowhere so platform verifier returns
                // "No CA certificates were loaded from the system", simulating a bare
                // Linux container without `ca-certificates`. Enabling fallback must recover
                // using `webpki-root-certs`, serve plain HTTP, and still reject untrusted HTTPS.
                let client =
                    build_http_client_inner(|b| b.redirect(redirect::Policy::none()), true)
                        .expect("webpki-root-certs fallback must build client without system CAs");

                let (http_url, _hits, http_srv) = spawn_mock_http_server(vec![
                    "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".into(),
                ])
                .await;
                let resp = client.get(&http_url).send().await.unwrap();
                assert_eq!(resp.status(), reqwest::StatusCode::OK);
                http_srv.await.unwrap();

                let untrusted = generate_ephemeral_pki("Untrusted Root");
                let (https_addr, https_srv) =
                    spawn_https_ok_server(untrusted.leaf_der, untrusted.leaf_key_pkcs8_der).await;
                let err = client
                    .get(format!("https://127.0.0.1:{}/", https_addr.port()))
                    .send()
                    .await
                    .expect_err("fallback roots must still reject untrusted TLS certs");
                assert!(
                    !err.is_builder(),
                    "expected TLS handshake rejection, got: {err}"
                );
                https_srv.abort();
            }
            "explicit_broken_env_fails_closed" => {
                // When the operator explicitly configures a broken SSL_CERT_FILE,
                // `build_http_client` must fail closed instead of silently swapping in
                // public Mozilla roots, and `http_error` must include the root cause.
                let err = build_http_client(|b| b)
                    .expect_err("explicit broken SSL_CERT_FILE must fail closed");
                assert!(is_missing_system_roots_error(&err), "{err:?}");
                let formatted = http_error(err).to_string();
                assert!(
                    formatted.contains("No CA certificates were loaded from the system"),
                    "diagnostic source missing: {formatted}"
                );
            }
            "oasp_skips_http_client" => {
                // Even with broken SSL_CERT_FILE, OASP UDS and WS must not build an HTTP client.
                let uds = HttpProvider::new(
                    Protocol::Oasp,
                    "unix:///tmp/octos-oasp-test.sock",
                    None,
                    "qwen4",
                )
                .expect("OASP UDS must not require an HTTP client or CA bundle");
                assert!(uds.client.is_none());
                let ws = HttpProvider::new(Protocol::Oasp, "ws://127.0.0.1:9999", None, "qwen4")
                    .expect("OASP WS must not require an HTTP client or CA bundle");
                assert!(ws.client.is_none());
            }
            "enterprise_ca" => {
                let leaf_der =
                    std::fs::read(std::env::var("OCTOS_TLS_GOOD_LEAF").unwrap()).unwrap();
                let leaf_key = std::fs::read(std::env::var("OCTOS_TLS_GOOD_KEY").unwrap()).unwrap();
                let other_leaf =
                    std::fs::read(std::env::var("OCTOS_TLS_BAD_LEAF").unwrap()).unwrap();
                let other_key = std::fs::read(std::env::var("OCTOS_TLS_BAD_KEY").unwrap()).unwrap();

                let client = build_http_client(|b| b.redirect(redirect::Policy::none()))
                    .expect("enterprise CA SSL_CERT_FILE must build client");

                let (good_addr, good_srv) = spawn_https_ok_server(leaf_der, leaf_key).await;
                let resp = client
                    .get(format!("https://127.0.0.1:{}/", good_addr.port()))
                    .send()
                    .await
                    .expect("client must trust leaf signed by enterprise CA");
                assert_eq!(resp.status(), reqwest::StatusCode::OK);
                good_srv.await.unwrap();

                let (bad_addr, bad_srv) = spawn_https_ok_server(other_leaf, other_key).await;
                let err = client
                    .get(format!("https://127.0.0.1:{}/", bad_addr.port()))
                    .send()
                    .await
                    .expect_err("client must reject leaf signed by a different CA");
                assert!(!err.is_builder(), "expected TLS handshake failure: {err}");
                bad_srv.abort();
            }
            other => panic!("unexpected OCTOS_TLS_CHILD_MODE: {other}"),
        }
        return;
    }

    // Compile the platform verifier cases everywhere. Only run them on
    // platforms that honor SSL_CERT_FILE instead of the system keychain.
    if cfg!(all(
        unix,
        not(target_os = "macos"),
        not(target_os = "android")
    )) {
        let exe = std::env::current_exe().unwrap();
        let test_name =
            "http::tests::tls_rootless_fallback_enterprise_ca_bad_cert_and_oasp_no_http_client";
        let dir = tempfile::tempdir().unwrap();
        let missing_file = dir.path().join("does-not-exist.pem");
        let missing_dir = dir.path().join("does-not-exist-dir");

        // 1-3: Linux-only platform-verifier env behavior (macOS/Windows use Keychain/CertStore).
        for mode in [
            "rootless_fallback",
            "explicit_broken_env_fails_closed",
            "oasp_skips_http_client",
        ] {
            let output = std::process::Command::new(&exe)
                .args(["--exact", test_name, "--nocapture"])
                .env("OCTOS_TLS_CHILD_MODE", mode)
                .env("SSL_CERT_FILE", &missing_file)
                .env("SSL_CERT_DIR", &missing_dir)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "child mode `{mode}` failed:\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }

        // 4: Enterprise CA trust & untrusted CA rejection (Unix platforms honoring SSL_CERT_FILE).
        let corp = generate_ephemeral_pki("Octos Enterprise Test CA");
        let other = generate_ephemeral_pki("Octos Untrusted Other CA");
        let ca_path = dir.path().join("corp-ca.pem");
        let good_leaf = dir.path().join("good-leaf.der");
        let good_key = dir.path().join("good-key.der");
        let bad_leaf = dir.path().join("bad-leaf.der");
        let bad_key = dir.path().join("bad-key.der");
        std::fs::write(&ca_path, &corp.ca_pem).unwrap();
        std::fs::write(&good_leaf, &corp.leaf_der).unwrap();
        std::fs::write(&good_key, &corp.leaf_key_pkcs8_der).unwrap();
        std::fs::write(&bad_leaf, &other.leaf_der).unwrap();
        std::fs::write(&bad_key, &other.leaf_key_pkcs8_der).unwrap();

        let output = std::process::Command::new(&exe)
            .args(["--exact", test_name, "--nocapture"])
            .env("OCTOS_TLS_CHILD_MODE", "enterprise_ca")
            .env("SSL_CERT_FILE", &ca_path)
            .env("SSL_CERT_DIR", &missing_dir)
            .env("OCTOS_TLS_GOOD_LEAF", &good_leaf)
            .env("OCTOS_TLS_GOOD_KEY", &good_key)
            .env("OCTOS_TLS_BAD_LEAF", &bad_leaf)
            .env("OCTOS_TLS_BAD_KEY", &bad_key)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "child mode `enterprise_ca` failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // 5: Prebuilt single-client constructor works directly without rebuilding a default client.
    let (url, hits, srv) = spawn_mock_http_server(vec![
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 91\r\nConnection: close\r\n\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
            .into(),
    ])
    .await;
    let prebuilt = build_http_client(|b| b.redirect(redirect::Policy::none())).unwrap();
    let provider = HttpProvider::new_with_client(
        Protocol::OpenAi,
        &url,
        Some("test-key".into()),
        "gpt-test",
        prebuilt,
    )
    .unwrap();
    let events: Vec<_> = provider.stream(sample_request()).collect().await;
    srv.await.unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Ok(Event::TextDelta(t)) if t == "hi")),
        "{events:?}"
    );
}

#[tokio::test]
async fn semantic_sse_idle_times_out_empty_json_allows_tool_args_and_finishes_chat_tail() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // 1. Continuous empty non-ping JSON frames MUST NOT keep the idle timer alive forever.
    let listener1 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr1 = listener1.local_addr().unwrap();
    let srv1 = tokio::spawn(async move {
        let (mut sock, _) = listener1.accept().await.unwrap();
        let mut buf = [0u8; 4096];
        let _ = sock.read(&mut buf).await;
        let _ = sock
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n")
            .await;
        for _ in 0..20 {
            if sock
                .write_all(b"data: {\"choices\":[{\"delta\":{}}]}\n\n")
                .await
                .is_err()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    });
    let p1 = HttpProvider::new(Protocol::OpenAi, &format!("http://{addr1}"), None, "m")
        .unwrap()
        .with_retry_base_delay(Duration::from_millis(1))
        .with_stream_idle_timeout(Duration::from_millis(80))
        .with_overload_retries(0);
    // Run a single attempt directly to avoid 3x transient retries slowing the test.
    let (tx1, mut rx1) = mpsc::channel(32);
    let body1 = wire::request(Protocol::OpenAi, "m", &sample_request(), false);
    let res1 = p1.attempt(&body1, 10, 1, &tx1).await;
    assert!(
        matches!(res1, Err(AttemptError { error: Error::Interrupted(ref msg), .. }) if msg.contains("no semantic progress")),
        "expected semantic idle timeout, got {res1:?}"
    );
    let mut saw_attempt_start = false;
    let mut saw_headers = false;
    while let Ok(ev) = rx1.try_recv() {
        if let Ok(Event::Telemetry(t)) = ev {
            if t["phase"] == "attempt_start" {
                assert!(t.get("request_bytes").is_none());
                saw_attempt_start = true;
            }
            if t["phase"] == "response_headers" && t["request_bytes"] == 10 {
                saw_headers = true;
            }
        }
    }
    assert!(saw_attempt_start && saw_headers);
    srv1.abort();

    // 2. Streaming tool-call arguments refresh semantic idle across >stream_idle_timeout and emit progress heartbeat.
    let listener2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr2 = listener2.local_addr().unwrap();
    let srv2 = tokio::spawn(async move {
        let (mut sock, _) = listener2.accept().await.unwrap();
        let mut buf = [0u8; 4096];
        let _ = sock.read(&mut buf).await;
        let _ = sock
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n")
            .await;
        let chunks = [
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"read_file\",\"arguments\":\"\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"path\\\"\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\":\\\"a.txt\\\"\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"}\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        ];
        for c in chunks {
            let _ = sock.write_all(c.as_bytes()).await;
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    });
    let p2 = HttpProvider::new(Protocol::OpenAi, &format!("http://{addr2}"), None, "m")
        .unwrap()
        .with_stream_idle_timeout(Duration::from_millis(100))
        .with_progress_report_interval(Duration::from_millis(45));
    let events2: Vec<_> = p2.stream(sample_request()).collect().await;
    srv2.await.unwrap();
    assert!(
        events2.iter().any(
            |e| matches!(e, Ok(Event::ToolCall(tc)) if tc.name == "read_file" && tc.arguments["path"] == "a.txt")
        ),
        "{events2:?}"
    );
    assert!(
        events2
            .iter()
            .any(|e| matches!(e, Ok(Event::Telemetry(t)) if t["phase"] == "stream_progress" && t["semantic_frames"].as_u64().unwrap_or(0) >= 1)),
        "expected stream_progress heartbeat: {events2:?}"
    );

    // 3. OpenAI Chat `finish_reason` followed by stalled partial usage fragment (no [DONE], no EOF)
    // finishes cleanly in 1 request after short tail timeout instead of failing or retrying.
    let listener3 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr3 = listener3.local_addr().unwrap();
    let hits3 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let hits3_srv = hits3.clone();
    let srv3 = tokio::spawn(async move {
        let (mut sock, _) = listener3.accept().await.unwrap();
        hits3_srv.fetch_add(1, Ordering::SeqCst);
        let mut buf = [0u8; 4096];
        let _ = sock.read(&mut buf).await;
        let _ = sock
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"done-without-eof\"},\"finish_reason\":\"stop\"}]}\n\ndata: {\"usage\":",
            )
            .await;
        // Hold socket open far longer than chat_finish_tail_timeout with half-written trailing usage.
        tokio::time::sleep(Duration::from_secs(5)).await;
    });
    let p3 = HttpProvider::new(Protocol::OpenAi, &format!("http://{addr3}"), None, "m")
        .unwrap()
        .with_stream_idle_timeout(Duration::from_secs(10))
        .with_chat_finish_tail_timeout(Duration::from_millis(60));
    let started = tokio::time::Instant::now();
    let events3: Vec<_> = p3.stream(sample_request()).collect().await;
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(
        hits3.load(Ordering::SeqCst),
        1,
        "must not retry after finish_reason"
    );
    assert!(
        events3.iter().any(|e| matches!(
            e,
            Ok(Event::Done {
                reason: StopReason::EndTurn,
                ..
            })
        )),
        "expected clean EndTurn after chat finish tail timeout: {events3:?}"
    );
    srv3.abort();

    // 4. OpenAI Chat empty `finish_reason: ""` on deltas MUST NOT lock the short tail window.
    let listener4 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr4 = listener4.local_addr().unwrap();
    let srv4 = tokio::spawn(async move {
        let (mut sock, _) = listener4.accept().await.unwrap();
        let mut buf = [0u8; 4096];
        let _ = sock.read(&mut buf).await;
        let _ = sock
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"part1-\"},\"finish_reason\":\"\"}]}\n\n",
            )
            .await;
        // Pause longer than chat_finish_tail_timeout (40ms) but shorter than stream_idle_timeout (500ms).
        tokio::time::sleep(Duration::from_millis(90)).await;
        let _ = sock
            .write_all(
                b"data: {\"choices\":[{\"delta\":{\"content\":\"part2\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
            )
            .await;
    });
    let p4 = HttpProvider::new(Protocol::OpenAi, &format!("http://{addr4}"), None, "m")
        .unwrap()
        .with_stream_idle_timeout(Duration::from_millis(500))
        .with_chat_finish_tail_timeout(Duration::from_millis(40));
    let events4: Vec<_> = p4.stream(sample_request()).collect().await;
    srv4.await.unwrap();
    let text4: String = events4
        .iter()
        .filter_map(|e| match e {
            Ok(Event::TextDelta(t)) => Some(t.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        text4, "part1-part2",
        "empty finish_reason truncated stream: {events4:?}"
    );

    // 5. Post-`finish_reason` transport disconnect (incomplete Content-Length) finishes cleanly in 1 request.
    let listener5 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr5 = listener5.local_addr().unwrap();
    let hits5 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let hits5_srv = hits5.clone();
    let srv5 = tokio::spawn(async move {
        let (mut sock, _) = listener5.accept().await.unwrap();
        hits5_srv.fetch_add(1, Ordering::SeqCst);
        let mut buf = [0u8; 4096];
        let _ = sock.read(&mut buf).await;
        let _ = sock
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 500\r\nConnection: close\r\n\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n",
            )
            .await;
        let _ = sock.shutdown().await;
    });
    let p5 = HttpProvider::new(Protocol::OpenAi, &format!("http://{addr5}"), None, "m")
        .unwrap()
        .with_stream_idle_timeout(Duration::from_secs(5));
    let events5: Vec<_> = p5.stream(sample_request()).collect().await;
    srv5.await.unwrap();
    assert_eq!(hits5.load(Ordering::SeqCst), 1);
    assert!(events5.iter().any(|e| matches!(
        e,
        Ok(Event::Done {
            reason: StopReason::EndTurn,
            ..
        })
    )));

    // 6. Complete silence after HTTP 2xx STILL emits stream_progress heartbeats before idle timeout,
    // and no-op frames across protocols (same tool id + empty args, empty refusal.delta, repeated block_stop)
    // never refresh idle timeout.
    let listener6 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr6 = listener6.local_addr().unwrap();
    let srv6 = tokio::spawn(async move {
        let (mut sock, _) = listener6.accept().await.unwrap();
        let mut buf = [0u8; 4096];
        let _ = sock.read(&mut buf).await;
        let _ = sock
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n")
            .await;
        tokio::time::sleep(Duration::from_secs(5)).await;
    });
    let p6 = HttpProvider::new(Protocol::OpenAi, &format!("http://{addr6}"), None, "m")
        .unwrap()
        .with_stream_idle_timeout(Duration::from_millis(120))
        .with_progress_report_interval(Duration::from_millis(35));
    let (tx6, mut rx6) = mpsc::channel(32);
    let body6 = wire::request(Protocol::OpenAi, "m", &sample_request(), false);
    let res6 = p6.attempt(&body6, 10, 1, &tx6).await;
    assert!(matches!(
        res6,
        Err(AttemptError {
            error: Error::Interrupted(_),
            ..
        })
    ));
    let mut silent_heartbeats = 0usize;
    while let Ok(ev) = rx6.try_recv() {
        if let Ok(Event::Telemetry(t)) = ev
            && t["phase"] == "stream_progress"
            && t["semantic_frames"] == 0
            && t["sse_bytes"] == 0
        {
            silent_heartbeats += 1;
        }
    }
    assert!(
        silent_heartbeats >= 1,
        "expected silent stream_progress heartbeat"
    );
    srv6.abort();

    // 7. Post-`finish_reason` EOF truncated mid-UTF-8 finishes cleanly in 1 request.
    let listener7 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr7 = listener7.local_addr().unwrap();
    let hits7 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let hits7_srv = hits7.clone();
    let srv7 = tokio::spawn(async move {
        let (mut sock, _) = listener7.accept().await.unwrap();
        hits7_srv.fetch_add(1, Ordering::SeqCst);
        let mut buf = [0u8; 4096];
        let _ = sock.read(&mut buf).await;
        let _ = sock
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: \xf0\x9f",
            )
            .await;
        let _ = sock.shutdown().await;
    });
    let p7 = HttpProvider::new(Protocol::OpenAi, &format!("http://{addr7}"), None, "m")
        .unwrap()
        .with_stream_idle_timeout(Duration::from_secs(5));
    let events7: Vec<_> = p7.stream(sample_request()).collect().await;
    srv7.await.unwrap();
    assert_eq!(hits7.load(Ordering::SeqCst), 1);
    assert!(events7.iter().any(|e| matches!(
        e,
        Ok(Event::Done {
            reason: StopReason::EndTurn,
            ..
        })
    )));

    // No-op frame invariance across OpenAI Chat, Responses, Anthropic, and Gemini decoders.
    let mut d_oai = wire::Decoder::default();
    d_oai
        .push(
            Protocol::OpenAi,
            &serde_json::json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"f","arguments":""}}]}}]}),
        )
        .unwrap();
    let p_before = d_oai.progress_units();
    d_oai
        .push(
            Protocol::OpenAi,
            &serde_json::json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"arguments":""}}]}}]}),
        )
        .unwrap();
    assert_eq!(
        d_oai.progress_units(),
        p_before,
        "repeated same id + empty args must not advance progress"
    );

    let mut d_resp = wire::Decoder::default();
    let p_resp = d_resp.progress_units();
    d_resp
        .push(
            Protocol::OpenAiResponses,
            &serde_json::json!({"type":"response.refusal.delta","delta":""}),
        )
        .unwrap();
    assert_eq!(
        d_resp.progress_units(),
        p_resp,
        "empty refusal.delta must not advance progress"
    );
    d_resp
        .push(
            Protocol::OpenAiResponses,
            &serde_json::json!({"type":"response.refusal.done","refusal":"no"}),
        )
        .unwrap();
    let p_refusal_done = d_resp.progress_units();
    d_resp
        .push(
            Protocol::OpenAiResponses,
            &serde_json::json!({"type":"response.refusal.done","refusal":"no"}),
        )
        .unwrap();
    assert_eq!(
        d_resp.progress_units(),
        p_refusal_done,
        "duplicate non-empty refusal.done must not advance progress"
    );

    let mut d_anth = wire::Decoder::default();
    d_anth
        .push(
            Protocol::Anthropic,
            &serde_json::json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        )
        .unwrap();
    let p_anth_start = d_anth.progress_units();
    d_anth
        .push(
            Protocol::Anthropic,
            &serde_json::json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        )
        .unwrap();
    assert_eq!(
        d_anth.progress_units(),
        p_anth_start,
        "duplicate empty text content_block_start must not advance progress"
    );
    d_anth
        .push(
            Protocol::Anthropic,
            &serde_json::json!({"type":"content_block_stop","index":0}),
        )
        .unwrap();
    let p_anth = d_anth.progress_units();
    d_anth
        .push(
            Protocol::Anthropic,
            &serde_json::json!({"type":"content_block_stop","index":0}),
        )
        .unwrap();
    assert_eq!(
        d_anth.progress_units(),
        p_anth,
        "duplicate content_block_stop must not advance progress"
    );

    let mut d_gem = wire::Decoder::default();
    d_gem
        .push(
            Protocol::Gemini,
            &serde_json::json!({"candidates":[{"content":{"parts":[{"thoughtSignature":"sig1"}]}}]}),
        )
        .unwrap();
    let p_gem = d_gem.progress_units();
    let b_gem = d_gem.block_count();
    d_gem
        .push(
            Protocol::Gemini,
            &serde_json::json!({"candidates":[{"content":{"parts":[{"thoughtSignature":"sig1"}]}}]}),
        )
        .unwrap();
    assert_eq!(
        d_gem.progress_units(),
        p_gem,
        "consecutive identical pure thoughtSignature must not advance progress"
    );
    assert_eq!(
        d_gem.block_count(),
        b_gem,
        "consecutive identical pure thoughtSignature must not append duplicate empty Reasoning block"
    );
}

#[test]
fn chat_finish_tail_timeout_bounds() {
    assert_eq!(
        parse_chat_finish_tail_timeout(None),
        Duration::from_secs(15)
    );
    assert_eq!(
        parse_chat_finish_tail_timeout(Some("")),
        Duration::from_secs(15)
    );
    assert_eq!(
        parse_chat_finish_tail_timeout(Some("0")),
        Duration::from_secs(15)
    );
    assert_eq!(
        parse_chat_finish_tail_timeout(Some("1")),
        Duration::from_secs(1)
    );
    assert_eq!(
        parse_chat_finish_tail_timeout(Some(" 30 ")),
        Duration::from_secs(30)
    );
    assert_eq!(
        parse_chat_finish_tail_timeout(Some("300")),
        Duration::from_secs(300)
    );
    assert_eq!(
        parse_chat_finish_tail_timeout(Some("301")),
        Duration::from_secs(15)
    );
    assert_eq!(
        parse_chat_finish_tail_timeout(Some("18446744073709551615")),
        Duration::from_secs(15)
    );
    assert_eq!(
        parse_chat_finish_tail_timeout(Some("abc")),
        Duration::from_secs(15)
    );
}
