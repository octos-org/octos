//! Single canonical SSRF / outbound HTTP guard shared by `octos-harness` and `octos-server`.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

/// Check whether outbound requests may reach loopback, private, or link-local IP addresses.
pub fn allow_private_urls(solo_mode: bool) -> bool {
    if solo_mode {
        return true;
    }
    std::env::var("OCTOS_ALLOW_PRIVATE_URLS")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

/// Return `true` when `ip` is loopback, private, link-local, CGNAT, multicast, unspecified,
/// documentation, benchmark, NAT64-embedded private, or reserved.
pub fn is_disallowed_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, _, _] = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.is_documentation()
                || a == 0
                || (a == 100 && (b & 0xc0) == 64) // 100.64.0.0/10 CGNAT
                || (a == 198 && (b == 18 || b == 19)) // 198.18.0.0/15 benchmark
                || a >= 240 // 240.0.0.0/4 reserved
        }
        IpAddr::V6(v6) => {
            if v6.is_loopback() || v6.is_unspecified() || v6.is_multicast() {
                return true;
            }
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_disallowed_ip(IpAddr::V4(v4));
            }
            if let Some(v4) = v6.to_ipv4() {
                return is_disallowed_ip(IpAddr::V4(v4));
            }
            let seg = v6.segments();
            // NAT64 well-known prefix 64:ff9b::/96
            if seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2..6] == [0, 0, 0, 0] {
                let embedded = Ipv4Addr::new(
                    (seg[6] >> 8) as u8,
                    seg[6] as u8,
                    (seg[7] >> 8) as u8,
                    seg[7] as u8,
                );
                return is_disallowed_ip(IpAddr::V4(embedded));
            }
            let seg0 = seg[0];
            (seg0 & 0xfe00) == 0xfc00 // fc00::/7 ULA
                || (seg0 & 0xffc0) == 0xfe80 // fe80::/10 link-local
                || (seg0 & 0xffc0) == 0xfec0 // fec0::/10 site-local
        }
    }
}

/// Return `true` when `host` names localhost, mDNS `.local`, `.internal`, or cloud metadata.
pub fn is_disallowed_hostname(host: &str) -> bool {
    let lower = host.trim().trim_end_matches('.').to_ascii_lowercase();
    lower.is_empty()
        || lower == "localhost"
        || lower.ends_with(".localhost")
        || lower.ends_with(".local")
        || lower.ends_with(".internal")
        || lower == "metadata"
        || lower == "metadata.google.internal"
        || lower == "metadata.goog"
}

/// Synchronously validate an outbound URL host (for `http`/`https`/`ws`/`wss`) against private
/// literal IPs and local/metadata hostnames, stripping any trailing DNS root dot on domains so
/// downstream `resolve_to_addrs` keys always match the canonical URL authority.
pub fn validate_and_canonicalize_url_host(
    parsed: &mut reqwest::Url,
    allow_private: bool,
) -> Result<(), String> {
    if parsed.port() == Some(0) {
        return Err("URL port must be non-zero".into());
    }
    let Some(host_str) = parsed.host_str().map(ToOwned::to_owned) else {
        return Err("URL must include a host".into());
    };
    if host_str.is_empty()
        || host_str.contains('%')
        || host_str.starts_with('.')
        || host_str.contains("..")
    {
        return Err("URL has an invalid host".into());
    }
    if allow_private {
        return Ok(());
    }
    let normalized = host_str.trim_end_matches('.').to_ascii_lowercase();
    if host_str != normalized {
        parsed
            .set_host(Some(&normalized))
            .map_err(|e| format!("failed to canonicalize host `{host_str}`: {e}"))?;
    }
    // Re-validate the canonicalized host AFTER `set_host` so WHATWG IPv4 normalizations
    // (e.g. decimal/hex/octal/shorthand forms or trailing-dot variants) can never slip past
    // literal IP or hostname checks.
    let Some(final_host) = parsed.host_str().map(str::to_ascii_lowercase) else {
        return Err("URL must include a host".into());
    };
    if is_disallowed_hostname(&final_host) {
        return Err(
            "outbound requests to localhost or internal hostnames are not allowed (set OCTOS_ALLOW_PRIVATE_URLS=1 to allow)"
                .into(),
        );
    }
    let ip_candidate = final_host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = ip_candidate.parse::<IpAddr>()
        && is_disallowed_ip(ip)
    {
        return Err(format!(
            "outbound requests to disallowed IP address {ip} (loopback, private, or link-local) are not allowed (set OCTOS_ALLOW_PRIVATE_URLS=1 to allow)"
        ));
    }
    Ok(())
}

/// Synchronously validate a parsed URL's host against private literal IPs and local hostnames.
pub fn validate_url_host_static(parsed: &reqwest::Url, allow_private: bool) -> Result<(), String> {
    let mut copy = parsed.clone();
    validate_and_canonicalize_url_host(&mut copy, allow_private)
}

/// Synchronously validate an outbound HTTP(S) URL against non-HTTP schemes, control characters,
/// private literal IPs, and local/metadata hostnames.
pub fn validate_http_url_static(
    raw_url: &str,
    allow_private: bool,
) -> Result<reqwest::Url, String> {
    let trimmed = raw_url.trim();
    if trimmed
        .chars()
        .any(|c| c.is_control() || c.is_ascii_whitespace() || c == '\\')
    {
        return Err("URL contains invalid characters".into());
    }
    let mut parsed = reqwest::Url::parse(trimmed).map_err(|e| format!("invalid URL: {e}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("only http:// and https:// URLs are allowed".into());
    }
    validate_and_canonicalize_url_host(&mut parsed, allow_private)?;
    Ok(parsed)
}

/// Validate that a resolved IP slice is non-empty and contains zero disallowed addresses.
pub fn validate_resolved_ips(host: &str, ips: &[IpAddr]) -> Result<(), String> {
    if ips.is_empty() {
        return Err(format!("host `{host}` resolved to no addresses"));
    }
    for &ip in ips {
        if is_disallowed_ip(ip) {
            return Err(format!(
                "host `{host}` resolves to disallowed IP address {ip} (loopback, private, or link-local; set OCTOS_ALLOW_PRIVATE_URLS=1 to allow)"
            ));
        }
    }
    Ok(())
}

/// Validate an outbound HTTP(S) URL (including DNS resolution when `!allow_private`) and return a
/// redirect-disabled, DNS-pinned `reqwest::Client` together with the canonicalized URL string.
pub async fn build_pinned_http_client(
    raw_url: &str,
    allow_private: bool,
    connect_timeout: Duration,
    read_timeout: Option<Duration>,
    total_timeout: Option<Duration>,
) -> Result<(reqwest::Client, String), String> {
    let raw_host = reqwest::Url::parse(raw_url.trim())
        .ok()
        .and_then(|u| u.host_str().map(ToOwned::to_owned));
    let parsed = validate_http_url_static(raw_url, allow_private)?;
    let mut pinned_hosts: Vec<(String, Vec<SocketAddr>)> = Vec::new();
    if !allow_private && let Some(host_str) = parsed.host_str() {
        let ip_candidate = host_str.trim_start_matches('[').trim_end_matches(']');
        if ip_candidate.parse::<IpAddr>().is_err() {
            let port = parsed.port_or_known_default().unwrap_or(80);
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host_str, port))
                .await
                .map_err(|e| format!("failed to resolve host `{host_str}`: {e}"))?
                .collect();
            let ips: Vec<IpAddr> = addrs.iter().map(SocketAddr::ip).collect();
            validate_resolved_ips(host_str, &ips)?;
            pinned_hosts.push((host_str.to_owned(), addrs.clone()));
            if let Some(orig) = raw_host.as_deref()
                && !orig.eq_ignore_ascii_case(host_str)
            {
                pinned_hosts.push((orig.to_owned(), addrs));
            }
        }
    }

    let client = octos_llm::build_http_client(|mut builder| {
        builder = builder
            .connect_timeout(connect_timeout)
            .redirect(reqwest::redirect::Policy::none());
        if let Some(rt) = read_timeout {
            builder = builder.read_timeout(rt);
        }
        if let Some(tt) = total_timeout {
            builder = builder.timeout(tt);
        }
        for (host, addrs) in &pinned_hosts {
            builder = builder.resolve_to_addrs(host, addrs);
        }
        builder
    })
    .map_err(|e| format!("failed to build HTTP client: {e}"))?;
    Ok((client, parsed.into()))
}

/// Return `true` when `name` is a hop-by-hop, transport-framing, or MCP protocol-reserved HTTP
/// header that user-supplied connector configs must never override.
pub fn is_reserved_mcp_http_header(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "accept"
            | "host"
            | "content-length"
            | "content-type"
            | "transfer-encoding"
            | "connection"
            | "upgrade"
            | "te"
            | "trailer"
            | "keep-alive"
            | "proxy-connection"
            | "mcp-session-id"
            | "last-event-id"
            | "x-bearer-token-env"
    )
}

/// Stream at most `max_bytes` from a `reqwest::Response`, rejecting oversized bodies before OOM.
pub async fn read_bounded_response_bytes(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> eyre::Result<Vec<u8>> {
    if let Some(len) = resp.content_length()
        && len > max_bytes as u64
    {
        eyre::bail!("remote HTTP response exceeds size limit ({len} > {max_bytes} bytes)");
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            eyre::bail!("remote HTTP response exceeds size limit ({max_bytes} bytes)");
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn build_pinned_http_client_enforces_private_guard_and_disables_redirects() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            if let Ok((mut tcp, _)) = listener.accept().await {
                let mut buf = [0u8; 512];
                let _ = tcp.read(&mut buf).await;
                let _ = tcp
                    .write_all(
                        b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await;
                let _ = tcp.shutdown().await;
            }
        });

        let url = format!("http://{addr}/ping");
        // Disallowed when allow_private = false.
        let denied = build_pinned_http_client(
            &url,
            false,
            Duration::from_secs(5),
            Some(Duration::from_secs(5)),
            None,
        )
        .await
        .unwrap_err();
        assert!(
            denied.contains("loopback") || denied.contains("disallowed"),
            "{denied}"
        );

        // Allowed when allow_private = true, and redirects must not be followed.
        let (client, canonical) = build_pinned_http_client(
            &url,
            true,
            Duration::from_secs(5),
            Some(Duration::from_secs(5)),
            None,
        )
        .await
        .unwrap();
        let resp = client.get(&canonical).send().await.unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::FOUND);
        srv.await.unwrap();
    }

    #[test]
    fn validate_http_url_static_blocks_multi_dot_and_obfuscated_private_ips() {
        for bad in [
            "http://127.1../",
            "http://2852039166../",
            "http://169.254.43518../",
            "http://0x7f000001../",
            "http://0177.0.0.1../",
            "http://127.0.0.1./",
            "http://2852039166/",
            "http://[::ffff:127.0.0.1]/",
            "http://.localhost/",
            "http://localhost../",
        ] {
            assert!(
                validate_http_url_static(bad, false).is_err(),
                "expected SSRF guard to reject `{bad}`"
            );
        }
        assert!(validate_http_url_static("https://open.feishu.cn/api", false).is_ok());
    }
}
