//! Minimal pure-Rust Docker Engine API v1.41+ client over Unix domain sockets.
//!
//! Works identically against Kiri (`~/.kiri/run/docker.sock`, `/run/kiri/docker.sock`),
//! Docker Engine (`/var/run/docker.sock`), Podman, and containerd/Kata/gVisor shims
//! exposing the Docker Engine API without external CLI dependencies.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use eyre::{Result, bail, eyre};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio_util::sync::CancellationToken;

const CONTROL_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_JSON_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const MAX_HEADER_LINES: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineVersion {
    pub version: String,
    pub api_version: String,
    pub os: String,
    pub arch: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecInspect {
    pub running: bool,
    pub exit_code: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedContainer {
    pub id: String,
    pub names: Vec<String>,
    pub state: String,
    pub labels: HashMap<String, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamStopReason {
    Eof,
    Cancelled,
    TimedOut,
}

#[derive(Debug, Clone)]
pub struct DockerClient {
    socket_path: PathBuf,
    control_timeout: Duration,
}

impl DockerClient {
    pub fn new(socket_path: impl Into<PathBuf>) -> Self {
        Self {
            socket_path: socket_path.into(),
            control_timeout: CONTROL_TIMEOUT,
        }
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub async fn ping(&self) -> Result<()> {
        let (status, raw) = self.request_raw("GET", "/_ping", None).await?;
        if status != 200 {
            bail!(
                "container daemon ping failed (HTTP {status}): {}",
                String::from_utf8_lossy(&raw).trim()
            );
        }
        Ok(())
    }

    pub async fn version(&self) -> Result<EngineVersion> {
        let (status, body) = self.request_json("GET", "/version", None).await?;
        if status != 200 {
            bail!("container daemon /version failed (HTTP {status}): {body}");
        }
        Ok(EngineVersion {
            version: body["Version"].as_str().unwrap_or_default().to_string(),
            api_version: body["ApiVersion"].as_str().unwrap_or_default().to_string(),
            os: body["Os"].as_str().unwrap_or_default().to_string(),
            arch: body["Arch"].as_str().unwrap_or_default().to_string(),
        })
    }

    pub async fn create_container(&self, name: &str, body: &Value) -> Result<String> {
        let path = format!("/containers/create?name={}", percent_encode(name));
        let (status, resp) = self.request_json("POST", &path, Some(body)).await?;
        if status != 201 && status != 200 {
            bail!(
                "container create failed (HTTP {status}): {}",
                error_message(&resp)
            );
        }
        let id = resp["Id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| eyre!("container create response missing Id"))?;
        Ok(id.to_string())
    }

    pub async fn start_container(&self, container_id: &str) -> Result<()> {
        let path = format!("/containers/{}/start", percent_encode(container_id));
        let (status, resp) = self.request_json("POST", &path, None).await?;
        if status != 204 && status != 304 && status != 200 {
            bail!(
                "container start failed (HTTP {status}): {}",
                error_message(&resp)
            );
        }
        Ok(())
    }

    pub async fn inspect_container_running(&self, container_id: &str) -> Result<bool> {
        let path = format!("/containers/{}/json", percent_encode(container_id));
        let (status, resp) = self.request_json("GET", &path, None).await?;
        if status == 404 {
            return Ok(false);
        }
        if status != 200 {
            bail!(
                "container inspect failed (HTTP {status}): {}",
                error_message(&resp)
            );
        }
        Ok(resp["State"]["Running"].as_bool().unwrap_or(false))
    }

    pub async fn create_exec(&self, container_id: &str, body: &Value) -> Result<String> {
        let path = format!("/containers/{}/exec", percent_encode(container_id));
        let (status, resp) = self.request_json("POST", &path, Some(body)).await?;
        if status != 201 && status != 200 {
            bail!(
                "container exec create failed (HTTP {status}): {}",
                error_message(&resp)
            );
        }
        let id = resp["Id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| eyre!("container exec response missing Id"))?;
        Ok(id.to_string())
    }

    pub async fn inspect_exec(&self, exec_id: &str) -> Result<ExecInspect> {
        let path = format!("/exec/{}/json", percent_encode(exec_id));
        let (status, resp) = self.request_json("GET", &path, None).await?;
        if status != 200 {
            bail!(
                "container exec inspect failed (HTTP {status}): {}",
                error_message(&resp)
            );
        }
        Ok(ExecInspect {
            running: resp["Running"].as_bool().unwrap_or(false),
            exit_code: resp["ExitCode"].as_i64().unwrap_or(-1),
        })
    }

    pub async fn kill_container(&self, container_id: &str) -> Result<()> {
        let path = format!(
            "/containers/{}/kill?signal=SIGKILL",
            percent_encode(container_id)
        );
        let (status, resp) = self.request_json("POST", &path, None).await?;
        if status != 204 && status != 404 && status != 409 && status != 200 {
            bail!(
                "container kill failed (HTTP {status}): {}",
                error_message(&resp)
            );
        }
        Ok(())
    }

    pub async fn remove_container_force(&self, container_id: &str) -> Result<()> {
        let path = format!(
            "/containers/{}?force=true&v=true",
            percent_encode(container_id)
        );
        let (status, resp) = self.request_json("DELETE", &path, None).await?;
        if status != 204 && status != 404 && status != 200 {
            bail!(
                "container remove failed (HTTP {status}): {}",
                error_message(&resp)
            );
        }
        Ok(())
    }

    pub async fn list_managed_containers(
        &self,
        tenant_filter: Option<&str>,
    ) -> Result<Vec<ManagedContainer>> {
        let mut label_filters = vec!["octos.managed=true".to_string()];
        if let Some(tenant) = tenant_filter {
            label_filters.push(format!("octos.tenant={tenant}"));
        }
        let filters = serde_json::json!({ "label": label_filters }).to_string();
        let path = format!(
            "/containers/json?all=true&filters={}",
            percent_encode(&filters)
        );
        let (status, resp) = self.request_json("GET", &path, None).await?;
        if status != 200 {
            bail!(
                "container list failed (HTTP {status}): {}",
                error_message(&resp)
            );
        }
        let Some(rows) = resp.as_array() else {
            return Ok(Vec::new());
        };
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let id = row["Id"].as_str().unwrap_or_default().to_string();
            if id.is_empty() {
                continue;
            }
            let names = row["Names"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let state = row["State"].as_str().unwrap_or_default().to_string();
            let labels = row["Labels"]
                .as_object()
                .map(|obj| {
                    obj.iter()
                        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                        .collect()
                })
                .unwrap_or_default();
            out.push(ManagedContainer {
                id,
                names,
                state,
                labels,
            });
        }
        Ok(out)
    }

    /// Start an attached Docker exec instance (`Tty: false`) and demultiplex its stdout/stderr
    /// 8-byte binary frames into callbacks until EOF, cancellation, or deadline.
    pub async fn start_exec_streaming<FOut, FErr>(
        &self,
        exec_id: &str,
        mut on_stdout: FOut,
        mut on_stderr: FErr,
        cancel: CancellationToken,
        deadline: Duration,
    ) -> Result<StreamStopReason>
    where
        FOut: FnMut(&[u8]),
        FErr: FnMut(&[u8]),
    {
        #[cfg(not(unix))]
        {
            let _ = (exec_id, &mut on_stdout, &mut on_stderr, cancel, deadline);
            bail!("container sandbox over Unix socket is only supported on Unix hosts");
        }

        #[cfg(unix)]
        {
            let payload = serde_json::json!({ "Detach": false, "Tty": false }).to_string();
            let path = format!("/exec/{}/start", percent_encode(exec_id));
            let mut stream = tokio::time::timeout(
                self.control_timeout,
                tokio::net::UnixStream::connect(&self.socket_path),
            )
            .await
            .map_err(|_| {
                eyre!(
                    "timed out connecting to container socket {}",
                    self.socket_path.display()
                )
            })??;

            let req = format!(
                "POST {path} HTTP/1.1\r\n\
                 Host: localhost\r\n\
                 Content-Type: application/json\r\n\
                 Content-Length: {}\r\n\
                 Connection: Upgrade\r\n\
                 Upgrade: tcp\r\n\r\n\
                 {payload}",
                payload.len()
            );
            stream.write_all(req.as_bytes()).await?;
            stream.flush().await?;

            let mut reader = BufReader::new(stream);
            let head = tokio::time::timeout(self.control_timeout, read_http_head(&mut reader))
                .await
                .map_err(|_| eyre!("timed out waiting for exec/start response headers"))??;

            if head.status != 200 && head.status != 101 {
                let err_body = read_http_body(&mut reader, &head).await.unwrap_or_default();
                bail!(
                    "container exec start failed (HTTP {}): {}",
                    head.status,
                    String::from_utf8_lossy(&err_body).trim()
                );
            }

            let mut demux = DockerMultiplexDemuxer::default();
            let sleep = tokio::time::sleep(deadline);
            tokio::pin!(sleep);

            if head.chunked {
                loop {
                    let mut size_line = String::new();
                    let read_line = tokio::select! {
                        _ = cancel.cancelled() => return Ok(StreamStopReason::Cancelled),
                        _ = &mut sleep => return Ok(StreamStopReason::TimedOut),
                        res = reader.read_line(&mut size_line) => res?,
                    };
                    if read_line == 0 {
                        return Ok(StreamStopReason::Eof);
                    }
                    let size_hex = size_line.split(';').next().unwrap_or("").trim();
                    let chunk_len = usize::from_str_radix(size_hex, 16)
                        .map_err(|_| eyre!("invalid HTTP chunk size `{size_hex}`"))?;
                    if chunk_len == 0 {
                        return Ok(StreamStopReason::Eof);
                    }
                    let mut remaining = chunk_len;
                    let mut buf = [0u8; 8192];
                    while remaining > 0 {
                        let to_read = remaining.min(buf.len());
                        let n = tokio::select! {
                            _ = cancel.cancelled() => return Ok(StreamStopReason::Cancelled),
                            _ = &mut sleep => return Ok(StreamStopReason::TimedOut),
                            res = reader.read(&mut buf[..to_read]) => res?,
                        };
                        if n == 0 {
                            return Ok(StreamStopReason::Eof);
                        }
                        demux.push(&buf[..n], &mut on_stdout, &mut on_stderr);
                        remaining -= n;
                    }
                    let mut crlf = [0u8; 2];
                    let _ = tokio::select! {
                        _ = cancel.cancelled() => return Ok(StreamStopReason::Cancelled),
                        _ = &mut sleep => return Ok(StreamStopReason::TimedOut),
                        res = reader.read_exact(&mut crlf) => res,
                    };
                }
            } else {
                let mut buf = [0u8; 8192];
                loop {
                    let n = tokio::select! {
                        _ = cancel.cancelled() => return Ok(StreamStopReason::Cancelled),
                        _ = &mut sleep => return Ok(StreamStopReason::TimedOut),
                        res = reader.read(&mut buf) => res?,
                    };
                    if n == 0 {
                        return Ok(StreamStopReason::Eof);
                    }
                    demux.push(&buf[..n], &mut on_stdout, &mut on_stderr);
                }
            }
        }
    }

    async fn request_json(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<(u16, Value)> {
        let bytes = body.map(serde_json::to_vec).transpose()?;
        let (status, raw) = self.request_raw(method, path, bytes.as_deref()).await?;
        if raw.is_empty() {
            return Ok((status, Value::Null));
        }
        let parsed = serde_json::from_slice(&raw)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&raw).into_owned()));
        Ok((status, parsed))
    }

    async fn request_raw(
        &self,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
    ) -> Result<(u16, Vec<u8>)> {
        #[cfg(not(unix))]
        {
            let _ = (method, path, body);
            bail!("container sandbox over Unix socket is only supported on Unix hosts");
        }

        #[cfg(unix)]
        {
            let payload = body.unwrap_or(&[]);
            let fut = async {
                let mut stream = tokio::net::UnixStream::connect(&self.socket_path)
                    .await
                    .map_err(|err| {
                        eyre!(
                            "failed to connect to container socket {}: {err}",
                            self.socket_path.display()
                        )
                    })?;
                let mut req =
                    format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
                if body.is_some() {
                    req.push_str("Content-Type: application/json\r\n");
                }
                req.push_str(&format!("Content-Length: {}\r\n\r\n", payload.len()));
                stream.write_all(req.as_bytes()).await?;
                if !payload.is_empty() {
                    stream.write_all(payload).await?;
                }
                stream.flush().await?;

                let mut reader = BufReader::new(stream);
                let head = read_http_head(&mut reader).await?;
                let resp_body = read_http_body(&mut reader, &head).await?;
                Ok::<(u16, Vec<u8>), eyre::Report>((head.status, resp_body))
            };
            tokio::time::timeout(self.control_timeout, fut)
                .await
                .map_err(|_| eyre!("container daemon request {method} {path} timed out"))?
        }
    }
}

struct HttpHead {
    status: u16,
    content_length: Option<usize>,
    chunked: bool,
}

async fn read_http_head<R: AsyncBufReadExt + Unpin>(reader: &mut R) -> Result<HttpHead> {
    let mut status_line = String::new();
    let n = reader.read_line(&mut status_line).await?;
    if n == 0 {
        bail!("container daemon closed connection before HTTP status line");
    }
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| eyre!("invalid HTTP status line from container daemon: {status_line}"))?;

    let mut content_length = None;
    let mut chunked = false;
    let mut count = 0usize;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).await?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        count += 1;
        if count > MAX_HEADER_LINES {
            bail!("container daemon returned too many HTTP headers");
        }
        if let Some((name, val)) = line.split_once(':') {
            let name_lower = name.trim().to_ascii_lowercase();
            let val_trimmed = val.trim();
            if name_lower == "content-length" {
                content_length = val_trimmed.parse::<usize>().ok();
            } else if name_lower == "transfer-encoding"
                && val_trimmed.to_ascii_lowercase().contains("chunked")
            {
                chunked = true;
            }
        }
    }
    Ok(HttpHead {
        status,
        content_length,
        chunked,
    })
}

async fn read_http_body<R: AsyncBufReadExt + AsyncRead + Unpin>(
    reader: &mut R,
    head: &HttpHead,
) -> Result<Vec<u8>> {
    if head.status == 204 || head.status == 304 {
        return Ok(Vec::new());
    }
    if head.chunked {
        let mut out = Vec::new();
        loop {
            let mut size_line = String::new();
            let n = reader.read_line(&mut size_line).await?;
            if n == 0 {
                break;
            }
            let hex = size_line.split(';').next().unwrap_or("").trim();
            let chunk_len = usize::from_str_radix(hex, 16)
                .map_err(|_| eyre!("invalid HTTP chunk size `{hex}`"))?;
            if chunk_len == 0 {
                break;
            }
            if out.len().saturating_add(chunk_len) > MAX_JSON_RESPONSE_BYTES {
                bail!("container daemon response exceeded {MAX_JSON_RESPONSE_BYTES} bytes");
            }
            let start = out.len();
            out.resize(start + chunk_len, 0);
            reader.read_exact(&mut out[start..]).await?;
            let mut crlf = [0u8; 2];
            let _ = reader.read_exact(&mut crlf).await;
        }
        return Ok(out);
    }
    if let Some(len) = head.content_length {
        if len > MAX_JSON_RESPONSE_BYTES {
            bail!("container daemon response exceeded {MAX_JSON_RESPONSE_BYTES} bytes");
        }
        let mut out = vec![0u8; len];
        reader.read_exact(&mut out).await?;
        return Ok(out);
    }
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        if out.len().saturating_add(n) > MAX_JSON_RESPONSE_BYTES {
            bail!("container daemon response exceeded {MAX_JSON_RESPONSE_BYTES} bytes");
        }
        out.extend_from_slice(&buf[..n]);
    }
    Ok(out)
}

fn error_message(resp: &Value) -> String {
    resp.get("message")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| resp.to_string())
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        let safe = byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~');
        if safe {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Incremental parser for Docker's 8-byte multiplexed stream frames
/// (`[stream_type: 1=stdout | 2=stderr][0, 0, 0][len: u32 big-endian][payload]`).
#[derive(Default)]
pub(crate) struct DockerMultiplexDemuxer {
    header: [u8; 8],
    header_filled: usize,
    stream_type: u8,
    remaining: usize,
    raw_fallback: bool,
}

impl DockerMultiplexDemuxer {
    pub(crate) fn push<FOut, FErr>(
        &mut self,
        mut data: &[u8],
        on_stdout: &mut FOut,
        on_stderr: &mut FErr,
    ) where
        FOut: FnMut(&[u8]),
        FErr: FnMut(&[u8]),
    {
        if self.raw_fallback {
            if !data.is_empty() {
                on_stdout(data);
            }
            return;
        }
        while !data.is_empty() {
            if self.remaining > 0 {
                let take = self.remaining.min(data.len());
                let slice = &data[..take];
                match self.stream_type {
                    2 => on_stderr(slice),
                    _ => on_stdout(slice),
                }
                data = &data[take..];
                self.remaining -= take;
                continue;
            }
            let need = 8 - self.header_filled;
            let take = need.min(data.len());
            self.header[self.header_filled..self.header_filled + take]
                .copy_from_slice(&data[..take]);
            self.header_filled += take;
            data = &data[take..];
            if self.header_filled < 8 {
                break;
            }
            let valid = self.header[0] <= 3
                && self.header[1] == 0
                && self.header[2] == 0
                && self.header[3] == 0;
            if !valid {
                // Un-multiplexed raw stream fallback (e.g. engine ignored Tty:false).
                self.raw_fallback = true;
                on_stdout(&self.header);
                if !data.is_empty() {
                    on_stdout(data);
                }
                self.header_filled = 0;
                return;
            }
            self.stream_type = self.header[0];
            self.remaining = u32::from_be_bytes([
                self.header[4],
                self.header[5],
                self.header[6],
                self.header[7],
            ]) as usize;
            self.header_filled = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(stream_type: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + payload.len());
        out.push(stream_type);
        out.extend_from_slice(&[0, 0, 0]);
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn demuxer_splits_stdout_and_stderr_across_arbitrary_chunk_boundaries() {
        let mut stream = Vec::new();
        stream.extend_from_slice(&frame(1, b"hello "));
        stream.extend_from_slice(&frame(2, b"warn!"));
        stream.extend_from_slice(&frame(1, "世界\n".as_bytes()));

        let mut demux = DockerMultiplexDemuxer::default();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        // Feed 3 bytes at a time to force header and payload splits.
        for chunk in stream.chunks(3) {
            demux.push(chunk, &mut |b| stdout.extend_from_slice(b), &mut |b| {
                stderr.extend_from_slice(b)
            });
        }
        assert_eq!(String::from_utf8(stdout).unwrap(), "hello 世界\n");
        assert_eq!(String::from_utf8(stderr).unwrap(), "warn!");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_socket_client_handles_chunked_json_and_multiplexed_exec() {
        use tokio::net::UnixListener;

        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("mock-docker.sock");
        let listener = UnixListener::bind(&sock).unwrap();

        let server = tokio::spawn(async move {
            for _ in 0..4 {
                let (mut conn, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(&mut conn);
                let mut req_line = String::new();
                reader.read_line(&mut req_line).await.unwrap();
                let mut content_len = 0usize;
                loop {
                    let mut h = String::new();
                    reader.read_line(&mut h).await.unwrap();
                    if h == "\r\n" || h == "\n" || h.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = h.split_once(':')
                        && k.trim().eq_ignore_ascii_case("content-length")
                    {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
                if content_len > 0 {
                    let mut body = vec![0u8; content_len];
                    reader.read_exact(&mut body).await.unwrap();
                }

                if req_line.starts_with("GET /_ping ") {
                    conn.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK",
                    )
                    .await
                    .unwrap();
                } else if req_line.starts_with("POST /containers/create") {
                    let body = r#"{"Id":"ctr_001","Warnings":[]}"#;
                    let chunked = format!(
                        "HTTP/1.1 201 Created\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{body}\r\n0\r\n\r\n",
                        body.len()
                    );
                    conn.write_all(chunked.as_bytes()).await.unwrap();
                } else if req_line.starts_with("POST /exec/exec_1/start") {
                    let mut payload = frame(1, b"out-line\n");
                    payload.extend_from_slice(&frame(2, b"err-line\n"));
                    conn.write_all(
                        b"HTTP/1.1 101 UPGRADED\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n\r\n",
                    )
                    .await
                    .unwrap();
                    conn.write_all(&payload).await.unwrap();
                } else if req_line.starts_with("GET /exec/exec_1/json") {
                    let body = r#"{"Running":false,"ExitCode":0}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    );
                    conn.write_all(resp.as_bytes()).await.unwrap();
                }
            }
        });

        let client = DockerClient::new(&sock);
        client.ping().await.unwrap();
        let id = client
            .create_container("octos-test", &serde_json::json!({"Image":"alpine"}))
            .await
            .unwrap();
        assert_eq!(id, "ctr_001");

        let mut out = Vec::new();
        let mut err = Vec::new();
        let stop = client
            .start_exec_streaming(
                "exec_1",
                |b| out.extend_from_slice(b),
                |b| err.extend_from_slice(b),
                CancellationToken::new(),
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        assert_eq!(stop, StreamStopReason::Eof);
        assert_eq!(String::from_utf8(out).unwrap(), "out-line\n");
        assert_eq!(String::from_utf8(err).unwrap(), "err-line\n");

        let inspected = client.inspect_exec("exec_1").await.unwrap();
        assert!(!inspected.running);
        assert_eq!(inspected.exit_code, 0);

        server.await.unwrap();
    }
}
