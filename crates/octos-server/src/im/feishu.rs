//! Feishu / Lark native IM transport: WebSocket long connection (protobuf2 binary frames,
//! zero public URL required), signed webhook parsing, inbound media download (images, files,
//! voice), Markdown interactive card replies, and outbound image/file uploads.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use eyre::{Result, WrapErr, bail, eyre};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tracing::{debug, info, warn};

use crate::AppState;

use super::bridge::{
    InboundImMessage, OUTBOUND_TIMEOUT, PendingInboundMedia, build_safe_im_client, chunk_text,
    dispatch_inbound_message, is_safe_path_segment, read_json_bounded, url_with_query,
};
use super::media::{
    InboundMediaKind, MAX_IM_MEDIA_BYTES, OutboundFile, build_multipart_body, is_image_filename,
};
use super::store::ImChannelConfig;

const FRAME_TYPE_CONTROL: i32 = 0;
const FRAME_TYPE_DATA: i32 = 1;

const HEADER_TYPE: &str = "type";
const HEADER_MESSAGE_ID: &str = "message_id";
const HEADER_SUM: &str = "sum";
const HEADER_SEQ: &str = "seq";
const HEADER_BIZ_RT: &str = "biz_rt";

const MSG_TYPE_EVENT: &str = "event";
const MSG_TYPE_CARD: &str = "card";
const MSG_TYPE_PING: &str = "ping";
const MSG_TYPE_PONG: &str = "pong";

const DEFAULT_PING_INTERVAL_SECS: u64 = 90;
const FRAGMENT_TTL_SECS: u64 = 30;
const MAX_FRAGMENT_PARTS: usize = 32;
const MAX_FRAGMENT_ENTRIES: usize = 128;
const MAX_FRAGMENT_TOTAL_BYTES: usize = 4 * 1024 * 1024;
const MAX_WS_FRAME_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FrameHeader {
    pub key: String,
    pub value: String,
}

/// Binary protobuf2 frame used by the Feishu WebSocket long-connection protocol:
/// 1: SeqID, 2: LogID, 3: service, 4: method, 5: headers, 6: payload_encoding,
/// 7: payload_type, 8: payload, 9: LogIDNew.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Frame {
    pub seq_id: u64,
    pub log_id: u64,
    pub service: i32,
    pub method: i32,
    pub headers: Vec<FrameHeader>,
    pub payload_encoding: String,
    pub payload_type: String,
    pub payload: Vec<u8>,
    pub log_id_new: String,
}

impl Frame {
    pub(crate) fn get_header(&self, key: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|h| h.key == key)
            .map(|h| h.value.as_str())
    }

    pub(crate) fn get_header_int(&self, key: &str) -> i32 {
        self.get_header(key)
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    }

    pub(crate) fn decode(buf: &[u8]) -> Result<Self> {
        let mut frame = Frame::default();
        let mut pos = 0;
        while pos < buf.len() {
            let tag = decode_varint(buf, &mut pos)?;
            let field_number = (tag >> 3) as u32;
            let wire_type = (tag & 0x7) as u8;
            match (field_number, wire_type) {
                (1, 0) => frame.seq_id = decode_varint(buf, &mut pos)?,
                (2, 0) => frame.log_id = decode_varint(buf, &mut pos)?,
                (3, 0) => frame.service = decode_varint(buf, &mut pos)? as i32,
                (4, 0) => frame.method = decode_varint(buf, &mut pos)? as i32,
                (5, 2) => frame
                    .headers
                    .push(decode_header(decode_bytes(buf, &mut pos)?)?),
                (6, 2) => {
                    frame.payload_encoding =
                        String::from_utf8_lossy(decode_bytes(buf, &mut pos)?).into_owned();
                }
                (7, 2) => {
                    frame.payload_type =
                        String::from_utf8_lossy(decode_bytes(buf, &mut pos)?).into_owned();
                }
                (8, 2) => frame.payload = decode_bytes(buf, &mut pos)?.to_vec(),
                (9, 2) => {
                    frame.log_id_new =
                        String::from_utf8_lossy(decode_bytes(buf, &mut pos)?).into_owned();
                }
                (_, 2) => {
                    decode_bytes(buf, &mut pos)?;
                }
                (_, 0) => {
                    decode_varint(buf, &mut pos)?;
                }
                (_, 1) => {
                    if pos + 8 > buf.len() {
                        bail!("unexpected end of 64-bit field");
                    }
                    pos += 8;
                }
                (_, 5) => {
                    if pos + 4 > buf.len() {
                        bail!("unexpected end of 32-bit field");
                    }
                    pos += 4;
                }
                _ => bail!("unsupported protobuf wire type {wire_type} for field {field_number}"),
            }
        }
        Ok(frame)
    }

    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut buf = Vec::new();
        if self.seq_id != 0 {
            encode_varint_field(&mut buf, 1, self.seq_id);
        }
        if self.log_id != 0 {
            encode_varint_field(&mut buf, 2, self.log_id);
        }
        if self.service != 0 {
            encode_varint_field(&mut buf, 3, self.service as u64);
        }
        encode_varint_field(&mut buf, 4, self.method as u64);
        for h in &self.headers {
            let hb = encode_header(h);
            encode_bytes_field(&mut buf, 5, &hb);
        }
        if !self.payload_encoding.is_empty() {
            encode_bytes_field(&mut buf, 6, self.payload_encoding.as_bytes());
        }
        if !self.payload_type.is_empty() {
            encode_bytes_field(&mut buf, 7, self.payload_type.as_bytes());
        }
        if !self.payload.is_empty() {
            encode_bytes_field(&mut buf, 8, &self.payload);
        }
        if !self.log_id_new.is_empty() {
            encode_bytes_field(&mut buf, 9, self.log_id_new.as_bytes());
        }
        buf
    }

    /// Build a Feishu WS ping control frame.
    pub(crate) fn ping(service_id: i32) -> Self {
        Self {
            method: FRAME_TYPE_CONTROL,
            service: service_id,
            headers: vec![FrameHeader {
                key: HEADER_TYPE.to_string(),
                value: MSG_TYPE_PING.to_string(),
            }],
            ..Default::default()
        }
    }

    /// Build the required `{"code":200}` ACK frame for a received data event so Feishu
    /// marks the delivery succeeded and does not retry it.
    pub(crate) fn ack_for(&self) -> Self {
        self.ack_for_with_data(None)
    }

    /// Build a Feishu WS ACK frame optionally embedding a base64-encoded JSON `data` payload
    /// (used for synchronous `card.action.trigger` toast + updated card responses).
    pub(crate) fn ack_for_with_data(&self, data: Option<&Value>) -> Self {
        let mut headers = self.headers.clone();
        headers.push(FrameHeader {
            key: HEADER_BIZ_RT.to_string(),
            value: "0".to_string(),
        });
        let payload = match data {
            Some(val) => {
                let encoded =
                    base64::engine::general_purpose::STANDARD.encode(val.to_string().as_bytes());
                json!({ "code": 200, "data": encoded })
                    .to_string()
                    .into_bytes()
            }
            None => br#"{"code":200}"#.to_vec(),
        };
        Self {
            seq_id: self.seq_id,
            log_id: self.log_id,
            service: self.service,
            method: FRAME_TYPE_DATA,
            headers,
            payload_encoding: self.payload_encoding.clone(),
            payload_type: self.payload_type.clone(),
            payload,
            log_id_new: self.log_id_new.clone(),
        }
    }
}

fn decode_varint(buf: &[u8], pos: &mut usize) -> Result<u64> {
    let mut result = 0u64;
    let mut shift = 0u32;
    loop {
        if *pos >= buf.len() {
            bail!("unexpected end of varint");
        }
        let b = buf[*pos];
        *pos += 1;
        result |= ((b & 0x7F) as u64) << shift;
        if b & 0x80 == 0 {
            return Ok(result);
        }
        shift += 7;
        if shift >= 64 {
            bail!("varint overflow");
        }
    }
}

fn decode_bytes<'a>(buf: &'a [u8], pos: &mut usize) -> Result<&'a [u8]> {
    let raw_len = decode_varint(buf, pos)?;
    let len = usize::try_from(raw_len).map_err(|_| eyre!("length-delimited field overflow"))?;
    let end = pos
        .checked_add(len)
        .ok_or_else(|| eyre!("length-delimited field overflow"))?;
    if end > buf.len() {
        bail!("unexpected end of length-delimited field");
    }
    let slice = &buf[*pos..end];
    *pos = end;
    Ok(slice)
}

fn decode_header(buf: &[u8]) -> Result<FrameHeader> {
    let mut key = String::new();
    let mut value = String::new();
    let mut pos = 0;
    while pos < buf.len() {
        let tag = decode_varint(buf, &mut pos)?;
        let field_number = (tag >> 3) as u32;
        let wire_type = (tag & 0x7) as u8;
        match (field_number, wire_type) {
            (1, 2) => key = String::from_utf8_lossy(decode_bytes(buf, &mut pos)?).into_owned(),
            (2, 2) => value = String::from_utf8_lossy(decode_bytes(buf, &mut pos)?).into_owned(),
            (_, 2) => {
                decode_bytes(buf, &mut pos)?;
            }
            (_, 0) => {
                decode_varint(buf, &mut pos)?;
            }
            _ => bail!("unsupported header wire type {wire_type}"),
        }
    }
    Ok(FrameHeader { key, value })
}

fn encode_varint(buf: &mut Vec<u8>, mut v: u64) {
    loop {
        let mut byte = (v & 0x7F) as u8;
        v >>= 7;
        if v != 0 {
            byte |= 0x80;
        }
        buf.push(byte);
        if v == 0 {
            break;
        }
    }
}

fn encode_varint_field(buf: &mut Vec<u8>, field: u32, value: u64) {
    encode_varint(buf, (field as u64) << 3);
    encode_varint(buf, value);
}

fn encode_bytes_field(buf: &mut Vec<u8>, field: u32, data: &[u8]) {
    encode_varint(buf, ((field as u64) << 3) | 2);
    encode_varint(buf, data.len() as u64);
    buf.extend_from_slice(data);
}

fn encode_header(h: &FrameHeader) -> Vec<u8> {
    let mut buf = Vec::new();
    if !h.key.is_empty() {
        encode_bytes_field(&mut buf, 1, h.key.as_bytes());
    }
    if !h.value.is_empty() {
        encode_bytes_field(&mut buf, 2, h.value.as_bytes());
    }
    buf
}

struct FragmentBuffer {
    parts: Vec<Option<Vec<u8>>>,
    total_bytes: usize,
    created: Instant,
}

#[derive(Default)]
pub(crate) struct FragmentAssembler {
    entries: HashMap<String, FragmentBuffer>,
}

impl FragmentAssembler {
    pub(crate) fn push(
        &mut self,
        msg_id: &str,
        sum: usize,
        seq: usize,
        data: Vec<u8>,
    ) -> Option<Vec<u8>> {
        let now = Instant::now();
        self.entries
            .retain(|_, v| now.duration_since(v.created).as_secs() < FRAGMENT_TTL_SECS);
        if sum == 0
            || sum > MAX_FRAGMENT_PARTS
            || seq >= sum
            || data.len() > MAX_FRAGMENT_TOTAL_BYTES
        {
            return None;
        }
        if !self.entries.contains_key(msg_id) && self.entries.len() >= MAX_FRAGMENT_ENTRIES {
            return None;
        }
        let entry = self
            .entries
            .entry(msg_id.to_string())
            .or_insert_with(|| FragmentBuffer {
                parts: vec![None; sum],
                total_bytes: 0,
                created: now,
            });
        if entry.parts.len() != sum {
            return None;
        }
        let prev_len = entry.parts[seq].as_ref().map_or(0, Vec::len);
        let next_total = entry
            .total_bytes
            .saturating_sub(prev_len)
            .checked_add(data.len())?;
        if next_total > MAX_FRAGMENT_TOTAL_BYTES {
            self.entries.remove(msg_id);
            return None;
        }
        entry.total_bytes = next_total;
        entry.parts[seq] = Some(data);
        if entry.parts.iter().all(Option::is_some) {
            let finished = self.entries.remove(msg_id)?;
            let mut joined = Vec::with_capacity(finished.total_bytes);
            for p in finished.parts.into_iter().flatten() {
                joined.extend_from_slice(&p);
            }
            Some(joined)
        } else {
            None
        }
    }
}

pub fn feishu_api_base(cfg: &ImChannelConfig) -> String {
    cfg.credentials
        .api_base_url
        .as_deref()
        .map(|s| s.trim_end_matches('/'))
        .filter(|s| !s.is_empty())
        .unwrap_or("https://open.feishu.cn")
        .to_string()
}

async fn get_tenant_access_token(
    client: &reqwest::Client,
    base: &str,
    cfg: &ImChannelConfig,
) -> Result<String> {
    let app_id = cfg
        .credentials
        .app_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| eyre!("Feishu `app_id` is not configured"))?;
    let app_secret = cfg
        .credentials
        .app_secret
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| eyre!("Feishu `app_secret` is not configured"))?;
    let resp = client
        .post(format!(
            "{base}/open-apis/auth/v3/tenant_access_token/internal"
        ))
        .json(&json!({ "app_id": app_id, "app_secret": app_secret }))
        .send()
        .await
        .map_err(|e| eyre!("Feishu auth request failed: {}", e.without_url()))?;
    let status = resp.status();
    if !status.is_success() {
        bail!("Feishu token request failed (HTTP {status})");
    }
    let val = read_json_bounded(resp).await?;
    val.get("tenant_access_token")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .ok_or_else(|| {
            let code = val.get("code").and_then(Value::as_i64);
            eyre!("Feishu auth response missing tenant_access_token (code={code:?})")
        })
}

fn format_ws_endpoint_error(base: &str, code: i64) -> String {
    if code == 1000040351 {
        let hint = if base.contains("larksuite.com") {
            "domain mismatch or invalid App Secret — if this app is on mainland Feishu, switch API base URL to https://open.feishu.cn"
        } else {
            "domain mismatch or invalid App Secret — if this app is on international Lark, switch API base URL to https://open.larksuite.com"
        };
        return format!("Feishu WS endpoint error (code {code}): {hint}");
    }
    format!("Feishu WS endpoint error (code {code})")
}

async fn fetch_ws_endpoint(cfg: &ImChannelConfig, allow_private: bool) -> Result<(String, u64)> {
    let app_id = cfg
        .credentials
        .app_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| eyre!("Feishu `app_id` is not configured"))?;
    let app_secret = cfg
        .credentials
        .app_secret
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| eyre!("Feishu `app_secret` is not configured"))?;
    let raw_base = feishu_api_base(cfg);
    let (client, base) = build_safe_im_client(&raw_base, allow_private, OUTBOUND_TIMEOUT).await?;
    let resp = client
        .post(format!("{base}/callback/ws/endpoint"))
        .json(&json!({ "AppID": app_id, "AppSecret": app_secret }))
        .send()
        .await
        .map_err(|e| eyre!("failed to fetch Feishu WS endpoint: {}", e.without_url()))?;
    let status = resp.status();
    if !status.is_success() {
        bail!("Feishu WS endpoint failed (HTTP {status})");
    }
    let val = read_json_bounded(resp)
        .await
        .wrap_err("Feishu WS endpoint response is not valid JSON")?;
    let code = val.get("code").and_then(Value::as_i64).unwrap_or(0);
    if code != 0 {
        bail!("{}", format_ws_endpoint_error(&base, code));
    }
    let data = val
        .get("data")
        .ok_or_else(|| eyre!("Feishu WS endpoint missing data field"))?;
    let ws_url = data
        .get("URL")
        .or_else(|| data.get("url"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| eyre!("Feishu WS endpoint missing URL"))?
        .to_string();
    validate_feishu_ws_url(&ws_url, allow_private)?;
    let ping_interval = data
        .pointer("/ClientConfig/PingInterval")
        .and_then(Value::as_u64)
        .filter(|&s| (10..=300).contains(&s))
        .unwrap_or(DEFAULT_PING_INTERVAL_SECS);
    Ok((ws_url, ping_interval))
}

fn validate_feishu_ws_url(ws_url: &str, allow_private: bool) -> Result<reqwest::Url> {
    let trimmed = ws_url.trim();
    if trimmed
        .chars()
        .any(|c| c.is_control() || c.is_ascii_whitespace() || c == '\\')
    {
        bail!("Feishu WS URL contains invalid characters");
    }
    let mut parsed =
        reqwest::Url::parse(trimmed).map_err(|e| eyre!("invalid Feishu WS URL: {e}"))?;
    if !matches!(parsed.scheme(), "ws" | "wss") {
        bail!("unsupported Feishu WS URL scheme `{}`", parsed.scheme());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        bail!("Feishu WS URL must not contain embedded credentials");
    }
    octos_harness::net_guard::validate_and_canonicalize_url_host(&mut parsed, allow_private)
        .map_err(|e| eyre!("Feishu WS URL blocked: {e}"))?;
    Ok(parsed)
}

async fn connect_safe_feishu_ws(
    ws_url: &str,
    allow_private: bool,
) -> Result<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
> {
    let parsed = validate_feishu_ws_url(ws_url, allow_private)?;
    let host_str = parsed
        .host_str()
        .ok_or_else(|| eyre!("Feishu WS URL missing host"))?;
    let port = parsed
        .port_or_known_default()
        .ok_or_else(|| eyre!("Feishu WS URL missing port"))?;
    let lookup_host = host_str.trim_start_matches('[').trim_end_matches(']');
    let addrs: Vec<std::net::SocketAddr> = tokio::time::timeout(
        OUTBOUND_TIMEOUT,
        tokio::net::lookup_host((lookup_host, port)),
    )
    .await
    .map_err(|_| eyre!("Feishu WS DNS lookup timed out"))?
    .map_err(|e| eyre!("Feishu WS DNS lookup failed: {e}"))?
    .collect();
    if addrs.is_empty() {
        bail!("Feishu WS host resolved to no addresses");
    }
    if !allow_private {
        let ips: Vec<std::net::IpAddr> = addrs.iter().map(std::net::SocketAddr::ip).collect();
        octos_harness::net_guard::validate_resolved_ips(host_str, &ips)
            .map_err(|e| eyre!("Feishu WS URL blocked: {e}"))?;
    }
    let tcp = tokio::time::timeout(OUTBOUND_TIMEOUT, tokio::net::TcpStream::connect(&addrs[..]))
        .await
        .map_err(|_| eyre!("Feishu WS TCP connect timed out"))?
        .map_err(|_| eyre!("Feishu WS TCP connect failed"))?;
    let mut ws_cfg = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default();
    ws_cfg.max_message_size = Some(MAX_WS_FRAME_BYTES);
    ws_cfg.max_frame_size = Some(MAX_WS_FRAME_BYTES);
    let (stream, _) = tokio::time::timeout(
        OUTBOUND_TIMEOUT,
        tokio_tungstenite::client_async_tls_with_config(parsed.as_str(), tcp, Some(ws_cfg), None),
    )
    .await
    .map_err(|_| eyre!("Feishu WS handshake timed out"))?
    .map_err(|_| eyre!("Feishu WS handshake failed"))?;
    Ok(stream)
}

fn parse_service_id_from_url(ws_url: &str) -> i32 {
    url::Url::parse(ws_url)
        .ok()
        .and_then(|u| {
            u.query_pairs()
                .find(|(k, _)| k == "service_id")
                .and_then(|(_, v)| v.parse::<i32>().ok())
        })
        .unwrap_or(0)
}

/// Extract readable plain text from Feishu `post` (rich text) JSON content.
fn extract_feishu_post_text(parsed: &Value) -> String {
    let body = parsed
        .get("zh_cn")
        .or_else(|| parsed.get("en_us"))
        .unwrap_or(parsed);
    let mut lines = Vec::new();
    if let Some(title) = body
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        lines.push(title.to_string());
    }
    if let Some(paragraphs) = body.get("content").and_then(Value::as_array) {
        for para in paragraphs {
            if let Some(nodes) = para.as_array() {
                let mut line = String::new();
                for node in nodes {
                    if let Some(t) = node.get("text").and_then(Value::as_str) {
                        line.push_str(t);
                    }
                }
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    lines.push(trimmed.to_string());
                }
            }
        }
    }
    lines.join("\n")
}

/// Parse a Feishu `im.message.receive_v1` event envelope (shared by WS and Webhook).
pub fn parse_feishu_event(payload: &Value) -> Option<InboundImMessage> {
    if payload
        .pointer("/header/event_type")
        .and_then(Value::as_str)
        != Some("im.message.receive_v1")
    {
        return None;
    }
    if payload
        .pointer("/event/sender/sender_type")
        .and_then(Value::as_str)
        == Some("app")
    {
        return None;
    }
    let event_id = payload
        .pointer("/header/event_id")
        .or_else(|| payload.pointer("/event/message/message_id"))
        .and_then(Value::as_str)?
        .to_string();
    let msg_obj = payload.pointer("/event/message")?;
    let msg_type = msg_obj
        .get("message_type")
        .and_then(Value::as_str)
        .unwrap_or("");
    let raw_content = msg_obj
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("{}");
    let parsed_content: Value = serde_json::from_str(raw_content).unwrap_or_default();

    let message_id = msg_obj
        .get("message_id")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);

    let mut text = String::new();
    let mut pending_media = Vec::new();

    match msg_type {
        "text" => {
            text = parsed_content
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
        }
        "post" => {
            text = extract_feishu_post_text(&parsed_content);
        }
        "image" => {
            if let (Some(mid), Some(key)) = (
                message_id.as_deref(),
                parsed_content
                    .get("image_key")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty()),
            ) {
                pending_media.push(PendingInboundMedia::FeishuResource {
                    message_id: mid.to_string(),
                    file_key: key.to_string(),
                    resource_type: "image".to_string(),
                    filename: "feishu_image.png".to_string(),
                    kind: InboundMediaKind::Image,
                });
            }
        }
        "audio" => {
            if let (Some(mid), Some(key)) = (
                message_id.as_deref(),
                parsed_content
                    .get("file_key")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty()),
            ) {
                pending_media.push(PendingInboundMedia::FeishuResource {
                    message_id: mid.to_string(),
                    file_key: key.to_string(),
                    resource_type: "file".to_string(),
                    filename: "feishu_voice.ogg".to_string(),
                    kind: InboundMediaKind::Audio,
                });
            }
        }
        "file" | "media" => {
            if let (Some(mid), Some(key)) = (
                message_id.as_deref(),
                parsed_content
                    .get("file_key")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty()),
            ) {
                let fname = parsed_content
                    .get("file_name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(if msg_type == "media" {
                        "feishu_media.mp4"
                    } else {
                        "feishu_file.bin"
                    })
                    .to_string();
                let kind = if is_image_filename(&fname) {
                    InboundMediaKind::Image
                } else {
                    InboundMediaKind::Document
                };
                pending_media.push(PendingInboundMedia::FeishuResource {
                    message_id: mid.to_string(),
                    file_key: key.to_string(),
                    resource_type: "file".to_string(),
                    filename: fname,
                    kind,
                });
            }
        }
        _ => return None,
    }

    // Strip Feishu `@_user_1` placeholders cleanly
    if let Some(mentions) = msg_obj.get("mentions").and_then(Value::as_array) {
        for m in mentions {
            if let Some(key) = m.get("key").and_then(Value::as_str) {
                text = text.replace(key, "").trim().to_string();
            }
        }
    }

    if text.is_empty() && pending_media.is_empty() {
        return None;
    }

    let chat_id = msg_obj.get("chat_id").and_then(Value::as_str)?.to_string();
    let chat_type = msg_obj
        .get("chat_type")
        .and_then(Value::as_str)
        .unwrap_or("p2p");
    let is_group = chat_type != "p2p";
    let mentioned_bot = !is_group
        || msg_obj
            .get("mentions")
            .and_then(Value::as_array)
            .is_some_and(|m| !m.is_empty());
    let sender_id = payload
        .pointer("/event/sender/sender_id/open_id")
        .or_else(|| payload.pointer("/event/sender/sender_id/user_id"))
        .and_then(Value::as_str)
        .unwrap_or("feishu_user")
        .to_string();

    Some(InboundImMessage {
        event_id,
        chat_id,
        chat_title: None,
        sender_id,
        sender_name: None,
        text,
        is_group,
        mentioned_bot,
        reply_to_message_id: message_id,
        thread_ts: None,
        context_token: None,
        pending_media,
    })
}

/// Download a message attachment (image/file/audio) from Feishu.
pub async fn download_feishu_resource(
    cfg: &ImChannelConfig,
    message_id: &str,
    file_key: &str,
    resource_type: &str,
    allow_private: bool,
) -> Result<(Vec<u8>, Option<String>)> {
    if !is_safe_path_segment(message_id) || !is_safe_path_segment(file_key) {
        bail!("Feishu resource identifier contains unsafe path characters");
    }
    let raw_base = feishu_api_base(cfg);
    let (client, base) = build_safe_im_client(&raw_base, allow_private, OUTBOUND_TIMEOUT).await?;
    let token = get_tenant_access_token(&client, &base, cfg).await?;
    let url = url_with_query(
        &format!("{base}/open-apis/im/v1/messages/{message_id}/resources/{file_key}"),
        &[("type", resource_type)],
    )?;
    let resp = client
        .get(&url)
        .bearer_auth(&token)
        .send()
        .await
        .map_err(|e| eyre!("Feishu resource download failed: {}", e.without_url()))?;
    let status = resp.status();
    if !status.is_success() {
        bail!("Feishu resource download failed (HTTP {status})");
    }
    let mime = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.split(';').next().unwrap_or(s).trim().to_string());
    let bytes = crate::mcp::read_bounded_response_bytes(resp, MAX_IM_MEDIA_BYTES).await?;
    Ok((bytes, mime))
}

/// Background Feishu WebSocket long-connection worker (no public callback URL needed).
pub async fn run_feishu_ws(
    state: Arc<AppState>,
    channel_id: String,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let allow_private = crate::mcp::allow_private_urls(state.config.solo_mode);
    let mut backoff_secs = 2u64;
    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        let Some(cfg) = state.im.store.get(&channel_id) else {
            break;
        };
        if !cfg.enabled || !cfg.polling_enabled {
            break;
        }

        state
            .im
            .store
            .set_connection_state(&channel_id, "connecting", false);

        let (ws_url, ping_interval_secs) = match fetch_ws_endpoint(&cfg, allow_private).await {
            Ok(v) => v,
            Err(err) => {
                state
                    .im
                    .store
                    .record_error(&channel_id, format!("Feishu WS endpoint: {err}"));
                state
                    .im
                    .store
                    .set_connection_state(&channel_id, "error", false);
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(backoff_secs)) => {}
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() { break; }
                    }
                }
                backoff_secs = (backoff_secs * 2).min(60);
                continue;
            }
        };

        let service_id = parse_service_id_from_url(&ws_url);
        let ws_stream = match connect_safe_feishu_ws(&ws_url, allow_private).await {
            Ok(stream) => stream,
            Err(err) => {
                warn!(channel_id = %channel_id, error = %err, "Feishu WS connect failed");
                state
                    .im
                    .store
                    .record_error(&channel_id, format!("Feishu WS connect failed: {err}"));
                state
                    .im
                    .store
                    .set_connection_state(&channel_id, "error", false);
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(backoff_secs)) => {}
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() { break; }
                    }
                }
                backoff_secs = (backoff_secs * 2).min(60);
                continue;
            }
        };

        backoff_secs = 2;
        state
            .im
            .store
            .set_connection_state(&channel_id, "connected", true);
        info!(channel_id = %channel_id, service_id, "Feishu WebSocket long connection established");

        let (mut ws_tx, mut ws_rx) = ws_stream.split();
        let mut ping_ticker = tokio::time::interval(Duration::from_secs(ping_interval_secs));
        ping_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Skip immediate tick at t=0.
        ping_ticker.tick().await;
        let mut fragments = FragmentAssembler::default();

        loop {
            tokio::select! {
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        let _ = ws_tx.close().await;
                        state.im.store.set_connection_state(&channel_id, "disconnected", false);
                        return;
                    }
                }
                _ = ping_ticker.tick() => {
                    let ping_bytes = Frame::ping(service_id).encode();
                    if let Err(err) = ws_tx.send(WsMessage::Binary(ping_bytes.into())).await {
                        warn!(channel_id = %channel_id, error = %err, "Feishu WS ping failed");
                        break;
                    }
                }
                msg = ws_rx.next() => {
                    let Some(msg) = msg else {
                        break;
                    };
                    let binary = match msg {
                        Ok(WsMessage::Binary(bin)) => bin,
                        Ok(WsMessage::Ping(p)) => {
                            let _ = ws_tx.send(WsMessage::Pong(p)).await;
                            continue;
                        }
                        Ok(WsMessage::Close(_)) => break,
                        Ok(_) => continue,
                        Err(err) => {
                            state.im.store.record_error(&channel_id, format!("Feishu WS read error: {err}"));
                            break;
                        }
                    };

                    let frame = match Frame::decode(&binary) {
                        Ok(f) => f,
                        Err(err) => {
                            debug!(channel_id = %channel_id, error = %err, "Feishu WS frame decode failed");
                            continue;
                        }
                    };

                    let msg_type = frame.get_header(HEADER_TYPE).unwrap_or("");
                    if frame.method == FRAME_TYPE_CONTROL {
                        if msg_type == MSG_TYPE_PING {
                            let mut pong = frame.clone();
                            for h in &mut pong.headers {
                                if h.key == HEADER_TYPE {
                                    h.value = MSG_TYPE_PONG.to_string();
                                }
                            }
                            let _ = ws_tx.send(WsMessage::Binary(pong.encode().into())).await;
                        }
                        continue;
                    }

                    if frame.method == FRAME_TYPE_DATA {
                        if msg_type != MSG_TYPE_EVENT && msg_type != MSG_TYPE_CARD {
                            let ack_bytes = frame.ack_for().encode();
                            let _ = ws_tx.send(WsMessage::Binary(ack_bytes.into())).await;
                            continue;
                        }

                        let sum = frame.get_header_int(HEADER_SUM).max(1) as usize;
                        let seq = frame.get_header_int(HEADER_SEQ).max(0) as usize;
                        let full_payload = if sum > 1 {
                            let mid = frame.get_header(HEADER_MESSAGE_ID).unwrap_or("").to_string();
                            match fragments.push(&mid, sum, seq, frame.payload.clone()) {
                                Some(joined) => joined,
                                None => {
                                    let ack_bytes = frame.ack_for().encode();
                                    let _ = ws_tx.send(WsMessage::Binary(ack_bytes.into())).await;
                                    continue;
                                }
                            }
                        } else {
                            frame.payload.clone()
                        };

                        if msg_type == MSG_TYPE_CARD {
                            let card_resp = serde_json::from_slice::<Value>(&full_payload)
                                .ok()
                                .and_then(|env| parse_feishu_card_action(&env));
                            let ack_payload = if let Some(action) = card_resp {
                                Some(
                                    crate::approval::handle_feishu_card_action(
                                        &state,
                                        &channel_id,
                                        action,
                                    )
                                    .await,
                                )
                            } else {
                                None
                            };
                            let ack_bytes = frame.ack_for_with_data(ack_payload.as_ref()).encode();
                            if let Err(err) = ws_tx.send(WsMessage::Binary(ack_bytes.into())).await {
                                warn!(channel_id = %channel_id, error = %err, "Feishu WS card ACK send failed");
                            }
                            continue;
                        }

                        // Send immediate ACK so Feishu does not redeliver the event.
                        let ack_bytes = frame.ack_for().encode();
                        if let Err(err) = ws_tx.send(WsMessage::Binary(ack_bytes.into())).await {
                            warn!(channel_id = %channel_id, error = %err, "Feishu WS ACK send failed");
                        }

                        let Ok(envelope) = serde_json::from_slice::<Value>(&full_payload) else {
                            debug!(channel_id = %channel_id, "Feishu WS payload is not JSON");
                            continue;
                        };
                        if let Some(inbound) = parse_feishu_event(&envelope) {
                            let st = state.clone();
                            let cid = channel_id.clone();
                            tokio::spawn(async move {
                                if let Err(err) = dispatch_inbound_message(&st, &cid, inbound, true).await {
                                    warn!(channel_id = %cid, error = %err, "Feishu WS turn failed");
                                }
                            });
                        }
                    }
                }
            }
        }

        state
            .im
            .store
            .set_connection_state(&channel_id, "disconnected", false);
        if *shutdown_rx.borrow() {
            break;
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(backoff_secs)) => {}
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() { break; }
            }
        }
        backoff_secs = (backoff_secs * 2).min(30);
    }

    state
        .im
        .store
        .set_connection_state(&channel_id, "disconnected", false);
}

fn feishu_receive_id_type(chat_id: &str) -> &'static str {
    if chat_id.starts_with("oc_") {
        "chat_id"
    } else if chat_id.starts_with("ou_") {
        "open_id"
    } else {
        "chat_id"
    }
}

#[derive(Debug, Clone)]
pub struct FeishuCardAction {
    pub operator_open_id: String,
    pub chat_id: String,
    pub message_id: Option<String>,
    pub request_id: String,
    pub decision: octos_ui_protocol::ApprovalDecision,
}

/// Parse Feishu Card JSON 2.0 `card.action.trigger` callback payload (WS or HTTP webhook).
pub fn parse_feishu_card_action(payload: &Value) -> Option<FeishuCardAction> {
    let event_type = payload
        .pointer("/header/event_type")
        .and_then(Value::as_str);
    if event_type != Some("card.action.trigger") {
        return None;
    }
    let event = payload.get("event")?;
    let val = event.pointer("/action/value")?;
    if val.get("kind").and_then(Value::as_str) != Some("octos_approval") {
        return None;
    }
    let request_id = val.get("request_id")?.as_str()?.trim().to_string();
    if request_id.is_empty() {
        return None;
    }
    let decision = match val.get("decision").and_then(Value::as_str)? {
        "allow_once" => octos_ui_protocol::ApprovalDecision::AllowOnce,
        "allow_session" => octos_ui_protocol::ApprovalDecision::AllowSession,
        "deny" => octos_ui_protocol::ApprovalDecision::Deny,
        _ => return None,
    };
    let operator_open_id = event
        .pointer("/operator/open_id")
        .or_else(|| event.pointer("/operator/user_id"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let chat_id = event
        .pointer("/context/open_chat_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let message_id = event
        .pointer("/context/open_message_id")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    Some(FeishuCardAction {
        operator_open_id,
        chat_id,
        message_id,
        request_id,
        decision,
    })
}

/// Build a Feishu Card JSON 2.0 approval card (active buttons while pending; frozen status banner when resolved).
pub fn build_feishu_approval_card(
    approval: &octos_ui_protocol::PendingApproval,
    goal_title: Option<&str>,
    resolved_badge: Option<&str>,
) -> Value {
    let header_title = match goal_title {
        Some(t) => format!("后台任务「{t}」请求操作审批"),
        None => "Octos 请求操作审批".to_string(),
    };
    let template = match resolved_badge {
        Some(b) if b.contains('拒') => "red",
        Some(_) => "green",
        None => "orange",
    };
    let preview = crate::approval::format_approval_preview(approval);
    let mut elements = vec![json!({
        "tag": "markdown",
        "content": format!(
            "**工具**：`{}`\n**说明**：{}\n**参数**：\n```text\n{}\n```",
            approval.tool_name, approval.summary, preview
        )
    })];
    if let Some(badge) = resolved_badge {
        elements.push(json!({
            "tag": "markdown",
            "content": format!("**审批结果**：{badge}")
        }));
    } else {
        elements.push(json!({
            "tag": "column_set",
            "flex_mode": "none",
            "horizontal_spacing": "8px",
            "columns": [
                {
                    "tag": "column",
                    "width": "auto",
                    "elements": [{
                        "tag": "button",
                        "type": "primary",
                        "size": "small",
                        "text": { "tag": "plain_text", "content": "✅ 允许一次" },
                        "behaviors": [{
                            "type": "callback",
                            "value": {
                                "kind": "octos_approval",
                                "request_id": approval.request_id,
                                "decision": "allow_once"
                            }
                        }]
                    }]
                },
                {
                    "tag": "column",
                    "width": "auto",
                    "elements": [{
                        "tag": "button",
                        "type": "default",
                        "size": "small",
                        "text": { "tag": "plain_text", "content": "✅ 本会话允许" },
                        "behaviors": [{
                            "type": "callback",
                            "value": {
                                "kind": "octos_approval",
                                "request_id": approval.request_id,
                                "decision": "allow_session"
                            }
                        }]
                    }]
                },
                {
                    "tag": "column",
                    "width": "auto",
                    "elements": [{
                        "tag": "button",
                        "type": "danger",
                        "size": "small",
                        "text": { "tag": "plain_text", "content": "❌ 拒绝" },
                        "behaviors": [{
                            "type": "callback",
                            "value": {
                                "kind": "octos_approval",
                                "request_id": approval.request_id,
                                "decision": "deny"
                            }
                        }]
                    }]
                }
            ]
        }));
    }
    json!({
        "schema": "2.0",
        "config": { "wide_screen_mode": true },
        "header": {
            "template": template,
            "title": { "tag": "plain_text", "content": header_title }
        },
        "body": { "elements": elements }
    })
}

pub async fn send_feishu_approval_card(
    cfg: &ImChannelConfig,
    chat_id: &str,
    approval: &octos_ui_protocol::PendingApproval,
    goal_title: Option<&str>,
    allow_private: bool,
) -> Result<Option<String>> {
    let raw_base = feishu_api_base(cfg);
    let (client, base) = build_safe_im_client(&raw_base, allow_private, OUTBOUND_TIMEOUT).await?;
    let token = get_tenant_access_token(&client, &base, cfg).await?;
    let card = build_feishu_approval_card(approval, goal_title, None);
    post_feishu_message(
        &client,
        &base,
        &token,
        chat_id,
        None,
        "interactive",
        &card.to_string(),
    )
    .await
}

pub async fn patch_feishu_card(
    cfg: &ImChannelConfig,
    message_id: &str,
    card: &Value,
    allow_private: bool,
) -> Result<()> {
    if !is_safe_path_segment(message_id) {
        bail!("invalid Feishu message_id");
    }
    let raw_base = feishu_api_base(cfg);
    let (client, base) = build_safe_im_client(&raw_base, allow_private, OUTBOUND_TIMEOUT).await?;
    let token = get_tenant_access_token(&client, &base, cfg).await?;
    let resp = client
        .patch(format!("{base}/open-apis/im/v1/messages/{message_id}"))
        .bearer_auth(&token)
        .json(&json!({ "content": card.to_string() }))
        .send()
        .await
        .map_err(|e| eyre!("Feishu card PATCH failed: {}", e.without_url()))?;
    let status = resp.status();
    let val = read_json_bounded(resp).await.unwrap_or_default();
    let code = val.get("code").and_then(Value::as_i64);
    if !status.is_success() || code != Some(0) {
        bail!("Feishu card PATCH failed (HTTP {status}, code={code:?})");
    }
    Ok(())
}

async fn post_feishu_message(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    chat_id: &str,
    reply_to_message_id: Option<&str>,
    msg_type: &str,
    content_json: &str,
) -> Result<Option<String>> {
    let resp = if let Some(mid) = reply_to_message_id.filter(|m| is_safe_path_segment(m)) {
        client
            .post(format!("{base}/open-apis/im/v1/messages/{mid}/reply"))
            .bearer_auth(token)
            .json(&json!({ "msg_type": msg_type, "content": content_json }))
            .send()
            .await
            .map_err(|e| eyre!("Feishu {msg_type} send failed: {}", e.without_url()))?
    } else {
        let id_type = feishu_receive_id_type(chat_id);
        let url = url_with_query(
            &format!("{base}/open-apis/im/v1/messages"),
            &[("receive_id_type", id_type)],
        )?;
        client
            .post(&url)
            .bearer_auth(token)
            .json(&json!({
                "receive_id": chat_id,
                "msg_type": msg_type,
                "content": content_json,
            }))
            .send()
            .await
            .map_err(|e| eyre!("Feishu {msg_type} send failed: {}", e.without_url()))?
    };
    let status = resp.status();
    let val = read_json_bounded(resp).await.unwrap_or_default();
    let code = val.get("code").and_then(Value::as_i64);
    if !status.is_success() || code != Some(0) {
        bail!("Feishu {msg_type} send failed (HTTP {status}, code={code:?})");
    }
    Ok(val
        .pointer("/data/message_id")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned))
}

async fn upload_feishu_image(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    file: &OutboundFile,
) -> Result<String> {
    let (ct, body) = build_multipart_body(
        &[("image_type", "message")],
        ("image", &file.filename, &file.mime_type, &file.bytes),
    );
    let resp = client
        .post(format!("{base}/open-apis/im/v1/images"))
        .bearer_auth(token)
        .header(reqwest::header::CONTENT_TYPE, ct)
        .body(body)
        .send()
        .await
        .map_err(|e| eyre!("Feishu image upload failed: {}", e.without_url()))?;
    let status = resp.status();
    let val = read_json_bounded(resp).await.unwrap_or_default();
    let code = val.get("code").and_then(Value::as_i64);
    if !status.is_success() || code != Some(0) {
        bail!("Feishu image upload failed (HTTP {status}, code={code:?})");
    }
    val.pointer("/data/image_key")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .ok_or_else(|| eyre!("Feishu image upload missing image_key"))
}

async fn upload_feishu_file(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    file: &OutboundFile,
) -> Result<String> {
    let (ct, body) = build_multipart_body(
        &[("file_type", "stream"), ("file_name", &file.filename)],
        ("file", &file.filename, &file.mime_type, &file.bytes),
    );
    let resp = client
        .post(format!("{base}/open-apis/im/v1/files"))
        .bearer_auth(token)
        .header(reqwest::header::CONTENT_TYPE, ct)
        .body(body)
        .send()
        .await
        .map_err(|e| eyre!("Feishu file upload failed: {}", e.without_url()))?;
    let status = resp.status();
    let val = read_json_bounded(resp).await.unwrap_or_default();
    let code = val.get("code").and_then(Value::as_i64);
    if !status.is_success() || code != Some(0) {
        bail!("Feishu file upload failed (HTTP {status}, code={code:?})");
    }
    val.pointer("/data/file_key")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .ok_or_else(|| eyre!("Feishu file upload missing file_key"))
}

/// Deliver reply text (Markdown interactive card, falling back to plain text on format
/// error) and any outbound deliverable images/files to Feishu.
pub async fn send_feishu_reply(
    cfg: &ImChannelConfig,
    chat_id: &str,
    reply_to_message_id: Option<&str>,
    reply: &str,
    files: &[OutboundFile],
    allow_private: bool,
) -> Result<()> {
    let raw_base = feishu_api_base(cfg);
    let (client, base) = build_safe_im_client(&raw_base, allow_private, OUTBOUND_TIMEOUT).await?;
    let token = get_tenant_access_token(&client, &base, cfg).await?;

    if !reply.trim().is_empty() {
        for (idx, part) in chunk_text(reply, 3600).into_iter().enumerate() {
            let parent = if idx == 0 { reply_to_message_id } else { None };
            let card_json = serde_json::to_string(&json!({
                "elements": [
                    {
                        "tag": "markdown",
                        "content": part,
                    }
                ]
            }))?;
            if let Err(card_err) = post_feishu_message(
                &client,
                &base,
                &token,
                chat_id,
                parent,
                "interactive",
                &card_json,
            )
            .await
            {
                let text_json = serde_json::to_string(&json!({ "text": part }))?;
                post_feishu_message(&client, &base, &token, chat_id, parent, "text", &text_json)
                    .await
                    .map_err(|text_err| {
                        eyre!("Feishu card failed ({card_err}); text fallback failed ({text_err})")
                    })?;
            }
        }
    }

    for file in files {
        if is_image_filename(&file.filename) {
            let image_key = upload_feishu_image(&client, &base, &token, file).await?;
            let content_json = serde_json::to_string(&json!({ "image_key": image_key }))?;
            post_feishu_message(
                &client,
                &base,
                &token,
                chat_id,
                None,
                "image",
                &content_json,
            )
            .await?;
        } else {
            let file_key = upload_feishu_file(&client, &base, &token, file).await?;
            let content_json = serde_json::to_string(&json!({ "file_key": file_key }))?;
            post_feishu_message(&client, &base, &token, chat_id, None, "file", &content_json)
                .await?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, routing::post};
    use tokio::net::TcpListener;

    #[test]
    fn ws_endpoint_error_1000040351_explains_feishu_vs_lark_domain_switch() {
        let cn_err = format_ws_endpoint_error("https://open.feishu.cn", 1000040351);
        assert!(cn_err.contains("open.larksuite.com"));
        let intl_err = format_ws_endpoint_error("https://open.larksuite.com", 1000040351);
        assert!(intl_err.contains("open.feishu.cn"));
        let other = format_ws_endpoint_error("https://open.feishu.cn", 99991663);
        assert_eq!(other, "Feishu WS endpoint error (code 99991663)");
    }

    #[test]
    fn protobuf_frame_roundtrip_and_ack() {
        let orig = Frame {
            seq_id: 42,
            log_id: 9001,
            service: 7,
            method: FRAME_TYPE_DATA,
            headers: vec![
                FrameHeader {
                    key: HEADER_TYPE.into(),
                    value: MSG_TYPE_EVENT.into(),
                },
                FrameHeader {
                    key: HEADER_MESSAGE_ID.into(),
                    value: "m_123".into(),
                },
            ],
            payload: br#"{"ok":true}"#.to_vec(),
            log_id_new: "log-new-1".into(),
            ..Default::default()
        };
        let encoded = orig.encode();
        let decoded = Frame::decode(&encoded).expect("decode frame");
        assert_eq!(decoded, orig);

        let ack = decoded.ack_for();
        let ack_decoded = Frame::decode(&ack.encode()).expect("decode ack");
        assert_eq!(ack_decoded.seq_id, 42);
        assert_eq!(ack_decoded.payload, br#"{"code":200}"#);
        assert_eq!(ack_decoded.get_header(HEADER_BIZ_RT), Some("0"));
    }

    #[test]
    fn fragment_assembler_reassembles_out_of_order_chunks() {
        let mut asm = FragmentAssembler::default();
        assert!(asm.push("m1", 2, 1, b"world".to_vec()).is_none());
        let joined = asm.push("m1", 2, 0, b"hello ".to_vec()).expect("complete");
        assert_eq!(joined, b"hello world");
    }

    #[test]
    fn parse_feishu_event_handles_text_post_audio_and_file() {
        let audio_evt = json!({
            "header": { "event_id": "ev_audio", "event_type": "im.message.receive_v1" },
            "event": {
                "sender": { "sender_type": "user", "sender_id": { "open_id": "ou_123" } },
                "message": {
                    "message_id": "om_1",
                    "chat_id": "oc_chat1",
                    "chat_type": "p2p",
                    "message_type": "audio",
                    "content": "{\"file_key\":\"file_v3_audio\"}"
                }
            }
        });
        let parsed = parse_feishu_event(&audio_evt).expect("audio event");
        assert_eq!(parsed.chat_id, "oc_chat1");
        assert_eq!(parsed.pending_media.len(), 1);

        let post_evt = json!({
            "header": { "event_id": "ev_post", "event_type": "im.message.receive_v1" },
            "event": {
                "sender": { "sender_type": "user", "sender_id": { "open_id": "ou_123" } },
                "message": {
                    "message_id": "om_2",
                    "chat_id": "oc_grp",
                    "chat_type": "group",
                    "message_type": "post",
                    "mentions": [{ "key": "@_user_1" }],
                    "content": "{\"zh_cn\":{\"title\":\"周报\",\"content\":[[{\"tag\":\"text\",\"text\":\"@_user_1 帮我汇总\"}]]}}"
                }
            }
        });
        let parsed_post = parse_feishu_event(&post_evt).expect("post event");
        assert!(parsed_post.is_group);
        assert!(parsed_post.mentioned_bot);
        assert!(parsed_post.text.contains("周报"));
        assert!(parsed_post.text.contains("帮我汇总"));
        assert!(!parsed_post.text.contains("@_user_1"));
    }

    #[tokio::test]
    async fn loopback_feishu_ws_receives_event_sends_ack_and_delivers_reply() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(octos_store::Store::open(dir.path()).unwrap());
        let backend = Arc::new(crate::backend::StubTurnBackend::new());
        let cfg = crate::ServerConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            true,
            dir.path().to_path_buf(),
        );
        let state = crate::AppState::new(cfg, store, backend);

        // Spin up a local WS server to emulate Feishu's gateway.
        let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_addr = ws_listener.local_addr().unwrap();
        let ack_received = Arc::new(tokio::sync::Notify::new());
        let ack_notify = ack_received.clone();

        let ws_task = tokio::spawn(async move {
            let (tcp, _) = ws_listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let event_json = json!({
                "header": { "event_id": "ev_ws_1", "event_type": "im.message.receive_v1" },
                "event": {
                    "sender": { "sender_type": "user", "sender_id": { "open_id": "ou_alice" } },
                    "message": {
                        "message_id": "om_ws_1",
                        "chat_id": "oc_room_1",
                        "chat_type": "p2p",
                        "message_type": "text",
                        "content": "{\"text\":\"hello over feishu ws\"}"
                    }
                }
            });
            let frame = Frame {
                seq_id: 9,
                service: 3,
                method: FRAME_TYPE_DATA,
                headers: vec![FrameHeader {
                    key: HEADER_TYPE.into(),
                    value: MSG_TYPE_EVENT.into(),
                }],
                payload: serde_json::to_vec(&event_json).unwrap(),
                ..Default::default()
            };
            ws.send(WsMessage::Binary(frame.encode().into()))
                .await
                .unwrap();
            if let Some(Ok(WsMessage::Binary(reply_bin))) = ws.next().await {
                let ack = Frame::decode(&reply_bin).unwrap();
                assert_eq!(ack.seq_id, 9);
                assert_eq!(ack.payload, br#"{"code":200}"#);
                ack_notify.notify_one();
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        });

        // Spin up local HTTP mock for /callback/ws/endpoint, tenant_access_token, and reply.
        let reply_seen = Arc::new(tokio::sync::Mutex::new(Vec::<Value>::new()));
        let reply_seen_clone = reply_seen.clone();
        let ws_url = format!("ws://{ws_addr}/ws?service_id=3");
        let http_app = Router::new()
            .route(
                "/callback/ws/endpoint",
                post(move || {
                    let u = ws_url.clone();
                    async move {
                        Json(json!({
                            "code": 0,
                            "data": { "URL": u, "ClientConfig": { "PingInterval": 60 } }
                        }))
                    }
                }),
            )
            .route(
                "/open-apis/auth/v3/tenant_access_token/internal",
                post(|| async { Json(json!({ "code": 0, "tenant_access_token": "tok_test" })) }),
            )
            .route(
                "/open-apis/im/v1/messages/{mid}/reply",
                post(move |Json(body): Json<Value>| {
                    let seen = reply_seen_clone.clone();
                    async move {
                        seen.lock().await.push(body);
                        Json(json!({ "code": 0, "data": { "message_id": "om_reply_1" } }))
                    }
                }),
            );
        let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_addr = http_listener.local_addr().unwrap();
        let http_task = tokio::spawn(async move {
            let _ = axum::serve(http_listener, http_app).await;
        });

        let ch = state
            .im
            .store
            .insert(super::super::store::ImChannelConfig {
                id: "im_feishu_ws_test".into(),
                owner_user_id: "solo".into(),
                profile_id: "solo".into(),
                provider: super::super::store::ImProvider::Feishu,
                name: "Feishu WS".into(),
                enabled: true,
                workspace_root: dir.path().to_string_lossy().to_string(),
                permission_profile: octos_ui_protocol::PermissionProfile::Sandbox,
                require_mention_in_groups: true,
                polling_enabled: true,
                allowed_senders: vec![],
                credentials: super::super::store::ImCredentials {
                    app_id: Some("cli_test".into()),
                    app_secret: Some("sec_test".into()),
                    api_base_url: Some(format!("http://{http_addr}")),
                    ..Default::default()
                },
                recent_chats: vec![],
                generation: 1,
                webhook_secret_path: "secret".into(),
                created_at: 0,
                updated_at: 0,
            })
            .unwrap();

        let (sd_tx, sd_rx) = watch::channel(false);
        let runner = tokio::spawn(run_feishu_ws(state.clone(), ch.id.clone(), sd_rx));

        tokio::time::timeout(Duration::from_secs(5), ack_received.notified())
            .await
            .expect("Feishu WS ACK received");

        // Wait briefly for the stub turn reply to post back to Feishu.
        for _ in 0..30 {
            if !reply_seen.lock().await.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let replies = reply_seen.lock().await.clone();
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0]["msg_type"], "interactive");
        assert!(
            replies[0]["content"]
                .as_str()
                .unwrap()
                .contains("hello over feishu ws")
        );

        let _ = sd_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(3), runner).await;
        ws_task.abort();
        http_task.abort();
    }

    #[tokio::test]
    async fn feishu_ws_ssrf_and_protobuf_fragment_hardening() {
        for bad in [
            "ws://127.0.0.1:9000/ws",
            "ws://169.254.169.254/latest",
            "ws://2852039166../ws",
            "ws://localhost:8080/ws",
            "wss://user:pass@open.feishu.cn/ws",
            "http://open.feishu.cn/ws",
        ] {
            assert!(
                connect_safe_feishu_ws(bad, false).await.is_err(),
                "expected connect_safe_feishu_ws to reject `{bad}`"
            );
        }

        // Protobuf varint length overflow (u64::MAX) must return Err, never panic.
        let mut crafted = vec![0xFF; 9];
        crafted.push(0x01); // 10-byte varint encoding u64::MAX
        let mut pos = 0;
        assert!(decode_bytes(&crafted, &mut pos).is_err());

        // FragmentAssembler bounds entry count and total bytes.
        let mut asm = FragmentAssembler::default();
        for i in 0..MAX_FRAGMENT_ENTRIES {
            assert!(asm.push(&format!("m{i}"), 2, 0, vec![1u8; 4]).is_none());
        }
        assert!(asm.push("overflow_msg", 2, 0, vec![1u8; 4]).is_none());
        let mut asm2 = FragmentAssembler::default();
        assert!(
            asm2.push("big", 2, 0, vec![0u8; MAX_FRAGMENT_TOTAL_BYTES])
                .is_none()
        );
        assert!(asm2.push("big", 2, 1, vec![0u8; 1]).is_none());

        // Error formatter returns static code/hint without echoing remote message strings.
        let err_str = format_ws_endpoint_error("https://open.feishu.cn", 42);
        assert_eq!(err_str, "Feishu WS endpoint error (code 42)");
    }
}
