//! Local loopback HTTP/CONNECT proxy enforcing a domain allowlist and `net_guard` SSRF checks
//! for network-enabled sandboxed commands (`AgentConfig::sandbox_network_allowlist`).

use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use eyre::{Result, bail, eyre};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::net_guard::{is_disallowed_hostname, validate_resolved_ips};

const MAX_CONCURRENT_CONNS: usize = 32;
const IO_TIMEOUT: Duration = Duration::from_secs(15);

/// Running local proxy scoped to a single sandboxed command execution.
pub(crate) struct SandboxNetProxy {
    port: u16,
    cancel: CancellationToken,
}

impl Drop for SandboxNetProxy {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl SandboxNetProxy {
    pub(crate) fn port(&self) -> u16 {
        self.port
    }

    /// Spawn a loopback-only domain-allowlisting proxy on `127.0.0.1:0`.
    pub(crate) async fn start(allowlist: Vec<String>) -> Result<Self> {
        Self::start_with_options(allowlist, "127.0.0.1", None).await
    }

    /// Spawn an authenticated domain-allowlisting proxy reachable from a sandbox container.
    ///
    /// Returns the running proxy handle and the `HTTP_PROXY` URL containing an ephemeral
    /// per-execution Basic auth token so no other container on the host can use this proxy.
    pub(crate) async fn start_for_container(
        allowlist: Vec<String>,
        bind_addr: &str,
        proxy_host: &str,
    ) -> Result<(Self, String)> {
        let token = generate_proxy_token();
        let expected_header = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("octos:{token}"))
        );
        let proxy = Self::start_with_options(allowlist, bind_addr, Some(expected_header)).await?;
        let url = format!("http://octos:{token}@{proxy_host}:{}", proxy.port());
        Ok((proxy, url))
    }

    async fn start_with_options(
        allowlist: Vec<String>,
        bind_addr: &str,
        expected_auth: Option<String>,
    ) -> Result<Self> {
        let normalized: Vec<String> = allowlist
            .into_iter()
            .filter_map(|d| normalize_allow_entry(&d))
            .collect();
        if normalized.is_empty() {
            bail!("sandbox_network_allowlist contains no valid domain entries");
        }
        let listener = TcpListener::bind((bind_addr, 0)).await?;
        let port = listener.local_addr()?.port();
        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        let domains = Arc::new(normalized);
        let auth = expected_auth.map(Arc::<str>::from);
        let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNS));

        tokio::spawn(async move {
            loop {
                let accept = tokio::select! {
                    _ = task_cancel.cancelled() => break,
                    res = listener.accept() => res,
                };
                let Ok((stream, _)) = accept else {
                    break;
                };
                let Ok(permit) = sem.clone().try_acquire_owned() else {
                    continue;
                };
                let domains = domains.clone();
                let auth = auth.clone();
                let conn_cancel = task_cancel.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    let _ = handle_proxy_connection(stream, &domains, auth.as_deref(), conn_cancel)
                        .await;
                });
            }
        });

        Ok(Self { port, cancel })
    }
}

fn generate_proxy_token() -> String {
    #[cfg(unix)]
    {
        use std::io::Read;
        if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
            let mut bytes = [0u8; 16];
            if f.read_exact(&mut bytes).is_ok() {
                let mut out = String::with_capacity(32);
                for b in bytes {
                    out.push_str(&format!("{b:02x}"));
                }
                return out;
            }
        }
    }
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    let a = RandomState::new().build_hasher().finish();
    let b = RandomState::new().build_hasher().finish();
    format!("{a:016x}{b:016x}")
}

/// Configure a sandboxed `tokio::process::Command` to route outbound HTTP/HTTPS exclusively
/// through the local domain-allowlisting proxy at `127.0.0.1:<port>`.
pub(crate) fn attach_sandbox_net_proxy(command: &mut tokio::process::Command, proxy_port: u16) {
    let proxy_url = format!("http://127.0.0.1:{proxy_port}");
    let std_cmd = command.as_std();
    let program = std_cmd.get_program().to_os_string();
    let cwd = std_cmd.get_current_dir().map(std::path::Path::to_path_buf);
    let mut args: Vec<std::ffi::OsString> = std_cmd
        .get_args()
        .map(std::ffi::OsStr::to_os_string)
        .collect();
    let envs: Vec<(std::ffi::OsString, Option<std::ffi::OsString>)> = std_cmd
        .get_envs()
        .map(|(k, v)| (k.to_os_string(), v.map(std::ffi::OsStr::to_os_string)))
        .collect();

    // macOS Seatbelt: allow outbound TCP strictly to `localhost:<proxy_port>` while keeping
    // all other network destinations denied.
    if program == std::ffi::OsStr::new("/usr/bin/sandbox-exec")
        && args.len() >= 2
        && args[0] == std::ffi::OsStr::new("-p")
        && let Some(profile) = args[1].to_str()
    {
        let patched = profile.replace(
            "(deny network*)\n",
            &format!(
                "(deny network*)\n(allow network-outbound (remote tcp \"localhost:{proxy_port}\"))\n"
            ),
        );
        args[1] = std::ffi::OsString::from(patched);
    } else if program == std::ffi::OsStr::new("bwrap") {
        // Linux bwrap: unshare namespaces except network so loopback proxy is reachable,
        // and inject proxy env vars into the bwrap container.
        let mut new_args = Vec::with_capacity(args.len() + 12);
        for arg in args {
            if arg == std::ffi::OsStr::new("--unshare-all") {
                for flag in [
                    "--unshare-user-try",
                    "--unshare-ipc",
                    "--unshare-pid",
                    "--unshare-uts",
                    "--unshare-cgroup-try",
                ] {
                    new_args.push(std::ffi::OsString::from(flag));
                }
            } else {
                new_args.push(arg);
            }
        }
        if let Some(pos) = new_args
            .iter()
            .position(|a| a == std::ffi::OsStr::new("--"))
        {
            let mut env_flags = Vec::new();
            for key in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
                env_flags.push(std::ffi::OsString::from("--setenv"));
                env_flags.push(std::ffi::OsString::from(key));
                env_flags.push(std::ffi::OsString::from(&proxy_url));
            }
            new_args.splice(pos..pos, env_flags);
        }
        args = new_args;
    } else if args
        .first()
        .is_some_and(|a| a == std::ffi::OsStr::new(crate::sandbox::SANDBOX_HELPER_ARG))
    {
        // Linux Landlock / Windows AppContainer self-reexec helper already accepts `--allow-network`.
        if let Some(pos) = args.iter().position(|a| a == std::ffi::OsStr::new("--")) {
            args.insert(pos, std::ffi::OsString::from("--allow-network"));
        }
    }

    let mut rebuilt = tokio::process::Command::new(&program);
    rebuilt.args(args);
    if let Some(dir) = cwd {
        rebuilt.current_dir(dir);
    }
    if program == std::ffi::OsStr::new("bwrap") {
        rebuilt.env_clear();
    }
    for (k, v) in envs {
        match v {
            Some(val) => {
                rebuilt.env(k, val);
            }
            None => {
                rebuilt.env_remove(k);
            }
        }
    }
    rebuilt
        .env("HTTP_PROXY", &proxy_url)
        .env("HTTPS_PROXY", &proxy_url)
        .env("http_proxy", &proxy_url)
        .env("https_proxy", &proxy_url)
        .env("NO_PROXY", "")
        .env("no_proxy", "");
    *command = rebuilt;
}

/// Parse comma-separated allowed domains from `OCTOS_SANDBOX_NET_ALLOW`.
pub fn allowlist_from_env() -> Vec<String> {
    std::env::var("OCTOS_SANDBOX_NET_ALLOW")
        .ok()
        .map(|raw| {
            raw.split(',')
                .filter_map(normalize_allow_entry)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
}

pub(crate) fn normalize_allow_entry(raw: &str) -> Option<String> {
    let trimmed = raw
        .trim()
        .trim_start_matches("*.")
        .trim_start_matches('.')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if trimmed.is_empty()
        || trimmed == "*"
        || trimmed.contains('/')
        || trimmed.contains(':')
        || trimmed.chars().any(char::is_whitespace)
        || is_disallowed_hostname(&trimmed)
        || trimmed.parse::<IpAddr>().is_ok()
    {
        return None;
    }
    Some(trimmed)
}

pub(crate) fn host_is_allowlisted(host: &str, allowlist: &[String]) -> bool {
    let normalized = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if normalized.is_empty() || is_disallowed_hostname(&normalized) {
        return false;
    }
    allowlist.iter().any(|entry| {
        normalized == *entry
            || (normalized.len() > entry.len()
                && normalized.ends_with(entry.as_str())
                && normalized.as_bytes()[normalized.len() - entry.len() - 1] == b'.')
    })
}

async fn resolve_safe_target(
    host: &str,
    port: u16,
    allowlist: &[String],
) -> Result<Vec<std::net::SocketAddr>> {
    if port == 0 {
        bail!("invalid target port 0");
    }
    if !host_is_allowlisted(host, allowlist) {
        bail!("host `{host}` is not in sandbox_network_allowlist");
    }
    let addrs: Vec<std::net::SocketAddr> =
        tokio::time::timeout(IO_TIMEOUT, tokio::net::lookup_host((host, port)))
            .await
            .map_err(|_| eyre!("DNS lookup timed out for `{host}`"))??
            .collect();
    let ips: Vec<IpAddr> = addrs.iter().map(std::net::SocketAddr::ip).collect();
    validate_resolved_ips(host, &ips).map_err(|msg| eyre!("{msg}"))?;
    Ok(addrs)
}

async fn handle_proxy_connection(
    stream: TcpStream,
    allowlist: &[String],
    expected_auth: Option<&str>,
    cancel: CancellationToken,
) -> Result<()> {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    let read_n = tokio::time::timeout(IO_TIMEOUT, reader.read_line(&mut request_line)).await??;
    if read_n == 0 {
        return Ok(());
    }
    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() < 3 {
        let _ = write_http_error(reader.get_mut(), 400, "Bad Request").await;
        return Ok(());
    }
    let (method, target, version) = (parts[0], parts[1], parts[2]);

    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        let n = tokio::time::timeout(IO_TIMEOUT, reader.read_line(&mut line)).await??;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        headers.push(line);
        if headers.len() > 128 {
            let _ = write_http_error(reader.get_mut(), 431, "Headers Too Large").await;
            return Ok(());
        }
    }

    if let Some(required) = expected_auth {
        let authorized = headers.iter().any(|h| {
            h.split_once(':').is_some_and(|(name, val)| {
                name.trim().eq_ignore_ascii_case("proxy-authorization") && val.trim() == required
            })
        });
        if !authorized {
            let _ = write_http_error(reader.get_mut(), 407, "Proxy Authentication Required").await;
            return Ok(());
        }
    }

    if method.eq_ignore_ascii_case("CONNECT") {
        let Some((host, port_str)) = target.rsplit_once(':') else {
            let _ = write_http_error(reader.get_mut(), 400, "Invalid CONNECT target").await;
            return Ok(());
        };
        let Ok(port) = port_str.parse::<u16>() else {
            let _ = write_http_error(reader.get_mut(), 400, "Invalid CONNECT port").await;
            return Ok(());
        };
        let addrs = match resolve_safe_target(host, port, allowlist).await {
            Ok(a) => a,
            Err(err) => {
                let _ = write_http_error(reader.get_mut(), 403, &err.to_string()).await;
                return Ok(());
            }
        };
        let Ok(Ok(mut upstream)) =
            tokio::time::timeout(IO_TIMEOUT, TcpStream::connect(addrs.as_slice())).await
        else {
            let _ = write_http_error(reader.get_mut(), 502, "Upstream connect failed").await;
            return Ok(());
        };
        let mut client = reader.into_inner();
        client
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await?;
        tokio::select! {
            _ = cancel.cancelled() => {}
            _ = tokio::io::copy_bidirectional(&mut client, &mut upstream) => {}
        }
        return Ok(());
    }

    // Plain HTTP proxy request (`GET http://host/path HTTP/1.1`).
    let parsed = match reqwest::Url::parse(target) {
        Ok(u) if matches!(u.scheme(), "http" | "https") => u,
        _ => {
            let _ = write_http_error(reader.get_mut(), 400, "Unsupported proxy URL").await;
            return Ok(());
        }
    };
    let host = parsed.host_str().unwrap_or("");
    let port = parsed.port_or_known_default().unwrap_or(80);
    let addrs = match resolve_safe_target(host, port, allowlist).await {
        Ok(a) => a,
        Err(err) => {
            let _ = write_http_error(reader.get_mut(), 403, &err.to_string()).await;
            return Ok(());
        }
    };
    let Ok(Ok(mut upstream)) =
        tokio::time::timeout(IO_TIMEOUT, TcpStream::connect(addrs.as_slice())).await
    else {
        let _ = write_http_error(reader.get_mut(), 502, "Upstream connect failed").await;
        return Ok(());
    };
    let path_and_query = match parsed.query() {
        Some(q) => format!("{}?{q}", parsed.path()),
        None => parsed.path().to_string(),
    };
    let mut forward = format!("{method} {path_and_query} {version}\r\n");
    for h in &headers {
        let lower = h.to_ascii_lowercase();
        if !lower.starts_with("proxy-connection:") && !lower.starts_with("proxy-authorization:") {
            forward.push_str(h);
        }
    }
    forward.push_str("\r\n");
    upstream.write_all(forward.as_bytes()).await?;
    let mut client = reader.into_inner();
    tokio::select! {
        _ = cancel.cancelled() => {}
        _ = tokio::io::copy_bidirectional(&mut client, &mut upstream) => {}
    }
    Ok(())
}

async fn write_http_error(stream: &mut TcpStream, status: u16, reason: &str) -> Result<()> {
    let body = format!("{reason}\n");
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(resp.as_bytes()).await?;
    stream.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    #[test]
    fn allowlist_normalization_and_subdomain_matching_are_strict() {
        assert_eq!(
            normalize_allow_entry("*.crates.io"),
            Some("crates.io".into())
        );
        assert_eq!(normalize_allow_entry("*"), None);
        assert_eq!(normalize_allow_entry("localhost"), None);
        assert_eq!(normalize_allow_entry("127.0.0.1"), None);

        let list = vec!["crates.io".to_string(), "github.com".to_string()];
        assert!(host_is_allowlisted("crates.io", &list));
        assert!(host_is_allowlisted("static.crates.io", &list));
        assert!(!host_is_allowlisted("evilcrates.io", &list));
        assert!(!host_is_allowlisted("localhost", &list));
    }

    #[tokio::test]
    async fn sandbox_net_proxy_rejects_disallowed_domains_with_403() {
        let proxy = SandboxNetProxy::start(vec!["crates.io".into()])
            .await
            .unwrap();
        let mut client = TcpStream::connect(("127.0.0.1", proxy.port()))
            .await
            .unwrap();
        client
            .write_all(b"CONNECT evil.example:443 HTTP/1.1\r\nHost: evil.example:443\r\n\r\n")
            .await
            .unwrap();
        let mut buf = [0u8; 512];
        let n = client.read(&mut buf).await.unwrap();
        let reply = String::from_utf8_lossy(&buf[..n]);
        assert!(
            reply.starts_with("HTTP/1.1 403"),
            "expected 403, got: {reply}"
        );
    }

    #[tokio::test]
    async fn container_proxy_requires_ephemeral_token_and_enforces_allowlist() {
        let (proxy, url) = SandboxNetProxy::start_for_container(
            vec!["crates.io".into()],
            "127.0.0.1",
            "127.0.0.1",
        )
        .await
        .unwrap();
        // 1. Missing Proxy-Authorization must be rejected with 407.
        let mut unauth = TcpStream::connect(("127.0.0.1", proxy.port()))
            .await
            .unwrap();
        unauth
            .write_all(b"CONNECT crates.io:443 HTTP/1.1\r\nHost: crates.io:443\r\n\r\n")
            .await
            .unwrap();
        let mut buf = [0u8; 512];
        let n = unauth.read(&mut buf).await.unwrap();
        let reply = String::from_utf8_lossy(&buf[..n]);
        assert!(
            reply.starts_with("HTTP/1.1 407"),
            "expected 407 without proxy token, got: {reply}"
        );

        // 2. Valid Proxy-Authorization passes auth and hits domain allowlist (403 on evil.example).
        let parsed = reqwest::Url::parse(&url).unwrap();
        let auth_val = base64::engine::general_purpose::STANDARD.encode(format!(
            "{}:{}",
            parsed.username(),
            parsed.password().unwrap_or("")
        ));
        let mut authed = TcpStream::connect(("127.0.0.1", proxy.port()))
            .await
            .unwrap();
        let req = format!(
            "CONNECT evil.example:443 HTTP/1.1\r\nHost: evil.example:443\r\nProxy-Authorization: Basic {auth_val}\r\n\r\n"
        );
        authed.write_all(req.as_bytes()).await.unwrap();
        let n2 = authed.read(&mut buf).await.unwrap();
        let reply2 = String::from_utf8_lossy(&buf[..n2]);
        assert!(
            reply2.starts_with("HTTP/1.1 403"),
            "expected 403 after valid proxy auth on disallowed host, got: {reply2}"
        );
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn macos_seatbelt_allows_only_configured_proxy_port_and_blocks_other_ports() {
        if !std::path::Path::new("/usr/bin/sandbox-exec").is_file() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let proxy = SandboxNetProxy::start(vec!["crates.io".into()])
            .await
            .unwrap();
        let blocked_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let blocked_port = blocked_listener.local_addr().unwrap().port();

        // 1. Connecting to our proxy port works and receives the proxy's 403 for disallowed host.
        let script = format!(
            "python3 -c 'import socket; s=socket.create_connection((\"127.0.0.1\", {}), 3); \
             s.sendall(b\"CONNECT evil.example:443 HTTP/1.1\\r\\nHost: evil.example:443\\r\\n\\r\\n\"); \
             print(s.recv(64).decode(\"utf-8\", \"ignore\"))'",
            proxy.port()
        );
        let (mut cmd, _guard) =
            crate::sandbox::build_command_with_policy(&script, &root, &root, true, false).unwrap();
        attach_sandbox_net_proxy(&mut cmd, proxy.port());
        let out = cmd.output().await.unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains("403"),
            "expected proxy port reachable with 403, status={} stdout={stdout} stderr={}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );

        // 2. Connecting to any OTHER local port is still strictly blocked by Seatbelt.
        let script2 = format!(
            "python3 -c 'import socket; socket.create_connection((\"127.0.0.1\", {}), 2)'",
            blocked_port
        );
        let (mut cmd2, _guard2) =
            crate::sandbox::build_command_with_policy(&script2, &root, &root, true, false).unwrap();
        attach_sandbox_net_proxy(&mut cmd2, proxy.port());
        let out2 = cmd2.output().await.unwrap();
        assert!(
            !out2.status.success(),
            "Seatbelt must still deny non-proxy port {blocked_port}"
        );
    }
}
