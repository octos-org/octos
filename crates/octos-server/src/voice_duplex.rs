//! Full-duplex real-time voice WebSocket (`GET /api/audio/voice/ws`).
//!
//! Bridges browser pure-Rust WASM AEC3 (`sonora_wasm.wasm`) microphone streams directly
//! to OASP WebSocket `qwen3-asr` -> live Octos Agent turn (with tools & session history)
//! -> sentence-by-sentence streaming OASP WebSocket `qwen3-tts` (including cloned voices),
//! with a serial input queue and the same turn lifetime as ordinary OUP conversations.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::extract::ws::{Message as AxumWsMessage, WebSocket, WebSocketUpgrade};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use futures::{SinkExt as _, StreamExt as _};
use octos_ui_protocol::{ApprovalDecision, GroundingMode, TurnStartParams, events};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::AppState;
use crate::auth::AuthIdentity;
use crate::backend::{TurnEvent, TurnHandle, TurnRequest};
use crate::media_proxy::{
    MediaEndpoints, OaspWsSession, synthesize_turn_wav_on_ws, transcribe_wav_on_oasp,
    upgrade_media_ws,
};
use crate::media_store::{encode_wav, wav_duration_sec};

const MAX_VOICE_WS_FRAME_BYTES: usize = 16 * 1024 * 1024;
const MAX_UTTERANCE_SECONDS: usize = 60;
const VOICE_WS_PING_INTERVAL: Duration = Duration::from_secs(25);
const FIRST_CLAUSE_MIN_CHARS: usize = 14;
const REGULAR_CLAUSE_MIN_CHARS: usize = 24;
const UNIFIED_VOICE_SESSION_TITLE: &str = "Octo 实时语音笔记";

/// Only used to find pre-migration conversations within their original workspace.
pub(crate) fn legacy_voice_session_id(user_id: &str) -> String {
    let sanitized: String = user_id
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(48)
        .collect();
    if sanitized.is_empty() {
        "voice-notebook-default".to_string()
    } else {
        format!("voice-notebook-{sanitized}")
    }
}

#[derive(Debug, Clone)]
struct VoiceSessionConfig {
    session_id: String,
    workspace_root: String,
    voice: String,
    language: Option<String>,
    sample_rate: u32,
    web_search: bool,
}

#[derive(Debug, Deserialize)]
struct VoiceConfigPayload {
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    workspace_root: Option<String>,
    #[serde(default)]
    voice: Option<String>,
    #[serde(default)]
    language: Option<String>,
    #[serde(default)]
    sample_rate: Option<u32>,
    #[serde(default)]
    web_search: Option<bool>,
}

// Restrict discovery and execution together. A broad suffix match would
// also accept, for example, an office action named "export__web_fetch".
const WEB_READS: &[&str] = &["web_search", "web_fetch"];
const MCP_WEB_READS: &[&str] = &["web_search", "web_fetch", "deep_search"];

fn is_web_search_connector_name(name: &str) -> bool {
    name.split(['-', '_']).any(|part| {
        matches!(
            part.to_ascii_lowercase().as_str(),
            "search" | "tavily" | "brave" | "exa"
        )
    }) || matches!(
        name.to_ascii_lowercase().as_str(),
        "web-tools" | "web_tools"
    )
}

fn is_voice_web_read_tool(name: &str) -> bool {
    WEB_READS.contains(&name)
        || name
            .strip_prefix("mcp__")
            .and_then(|s| s.split_once("__"))
            .is_some_and(|(server, op)| {
                is_web_search_connector_name(server) && MCP_WEB_READS.contains(&op)
            })
}

/// Incremental sentence splitter that strips Markdown formatting and flushes
/// speakable clauses on punctuation so sentence #1 hits TTS immediately.
#[derive(Debug, Default)]
pub(crate) struct SentenceChunker {
    buf: String,
    in_code_fence: bool,
    emitted_any: bool,
}

impl SentenceChunker {
    pub(crate) fn push(&mut self, delta: &str) -> Vec<String> {
        self.buf.push_str(delta);
        self.drain_ready(false)
    }

    pub(crate) fn finish(&mut self) -> Vec<String> {
        self.drain_ready(true)
    }

    fn drain_ready(&mut self, flush_all: bool) -> Vec<String> {
        let mut out = Vec::new();
        loop {
            if let Some(fence_pos) = self.buf.find("```") {
                if !self.in_code_fence {
                    let before = self.buf[..fence_pos].to_string();
                    self.buf.drain(..fence_pos + 3);
                    self.in_code_fence = true;
                    if let Some(cleaned) = clean_spoken_sentence(&before) {
                        self.emitted_any = true;
                        out.push(cleaned);
                    }
                    continue;
                } else {
                    self.buf.drain(..fence_pos + 3);
                    self.in_code_fence = false;
                    continue;
                }
            }
            if self.in_code_fence {
                if flush_all {
                    self.buf.clear();
                } else if self.buf.len() > 8 {
                    let keep_from = self.buf.len().saturating_sub(4);
                    let mut boundary = keep_from;
                    while boundary < self.buf.len() && !self.buf.is_char_boundary(boundary) {
                        boundary += 1;
                    }
                    self.buf.drain(..boundary);
                }
                break;
            }

            let min_clause = if self.emitted_any {
                REGULAR_CLAUSE_MIN_CHARS
            } else {
                FIRST_CLAUSE_MIN_CHARS
            };

            if let Some(split_byte) = find_sentence_split(&self.buf, min_clause) {
                let raw = self.buf[..split_byte].to_string();
                self.buf.drain(..split_byte);
                if let Some(cleaned) = clean_spoken_sentence(&raw) {
                    self.emitted_any = true;
                    out.push(cleaned);
                }
                continue;
            }

            if flush_all {
                let rest = std::mem::take(&mut self.buf);
                if let Some(cleaned) = clean_spoken_sentence(&rest) {
                    self.emitted_any = true;
                    out.push(cleaned);
                }
            }
            break;
        }
        out
    }
}

fn find_sentence_split(s: &str, min_clause_chars: usize) -> Option<usize> {
    let mut chars = 0usize;
    let mut iter = s.char_indices().peekable();
    while let Some((idx, ch)) = iter.next() {
        chars += 1;
        let next_idx = idx + ch.len_utf8();
        let hard_stop = matches!(ch, '。' | '！' | '？' | '；' | '\n')
            || (matches!(ch, '.' | '!' | '?' | ';')
                && iter
                    .peek()
                    .is_some_and(|(_, nxt)| nxt.is_whitespace() || *nxt == '"' || *nxt == '\''));
        if hard_stop && chars >= 4 {
            return Some(next_idx);
        }
        let soft_stop = matches!(ch, '，' | '：')
            || (matches!(ch, ',' | ':') && iter.peek().is_some_and(|(_, nxt)| nxt.is_whitespace()));
        if soft_stop && chars >= min_clause_chars {
            return Some(next_idx);
        }
    }
    None
}

pub(crate) fn clean_spoken_sentence(raw: &str) -> Option<String> {
    let mut out = String::with_capacity(raw.len());
    let chars: Vec<char> = raw.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        // Convert Markdown links `[label](url)` -> `label`.
        if chars[i] == '['
            && let Some(close_br) = chars[i + 1..].iter().position(|&c| c == ']')
        {
            let close_idx = i + 1 + close_br;
            if close_idx + 1 < chars.len()
                && chars[close_idx + 1] == '('
                && let Some(close_paren) = chars[close_idx + 2..].iter().position(|&c| c == ')')
            {
                for &c in &chars[i + 1..close_idx] {
                    out.push(c);
                }
                i = close_idx + 2 + close_paren + 1;
                continue;
            }
        }
        let ch = chars[i];
        if matches!(ch, '*' | '`' | '#' | '~' | '>' | '|') {
            i += 1;
            continue;
        }
        out.push(ch);
        i += 1;
    }

    let collapsed: String = out
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_matches(|c: char| matches!(c, '-' | '•' | '·' | '—' | ' '))
        .to_string();
    let has_speech = collapsed
        .chars()
        .any(|c| c.is_alphanumeric() || ('\u{4E00}'..='\u{9FFF}').contains(&c));
    has_speech.then_some(collapsed)
}

/// `GET /api/audio/voice/ws` — authenticated full-duplex real-time voice WebSocket.
pub async fn voice_ws(
    ws: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    axum::Extension(identity): axum::Extension<AuthIdentity>,
) -> Response {
    let ws = match upgrade_media_ws(ws, &headers, MAX_VOICE_WS_FRAME_BYTES) {
        Ok(u) => u,
        Err(status) => return (status, "origin not allowed").into_response(),
    };
    ws.on_upgrade(move |socket| handle_voice_ws(socket, state, identity))
}

/// The ordinary turn pump owns message persistence, approvals, and the session slot.
/// Only the speech-specific projection is forwarded to the websocket.
pub(crate) struct VoiceTurn {
    pub handle: TurnHandle,
    web_search: bool,
    heard: Option<usize>,
    tx: mpsc::Sender<SpeechEvent>,
}

enum SpeechEvent {
    Text(String),
    Rewind(usize),
    Tool(String, &'static str),
    Generated(String),
    Failed(String),
}

impl VoiceTurn {
    pub fn configure(&self, req: &mut TurnRequest, handle: &mut TurnHandle) {
        req.allow_user_questions = false;
        req.allow_saved_approval_scopes = false;
        req.approval_scopes.clear();
        req.allow_web_tools = self.web_search;
        req.effort = Some("off".into());
        let allow_mcp = self.web_search
            && req.permission_profile != octos_ui_protocol::PermissionProfile::ReadOnly;
        req.mcp_connectors
            .retain(|c| allow_mcp && c.enabled && is_web_search_connector_name(&c.name));
        let mut tools = vec!["memory_search".to_owned(), "memory_load".to_owned()];
        if self.web_search {
            tools.extend(WEB_READS.iter().map(|name| (*name).to_owned()));
            for connector in &req.mcp_connectors {
                tools.extend(
                    MCP_WEB_READS
                        .iter()
                        .map(|op| format!("mcp__{}__{op}", connector.name)),
                );
            }
        }
        handle.tool_allowlist = Some(tools.into());
        let transcript = &req.input;
        // Concise voice guidance keeps replies natural, spoken, and punchy without polluting stored transcript.
        let retrieval = if self.web_search {
            "如需实时信息，使用可用的只读搜索或网页读取工具。取得足够信息后直接回答。如果搜索不可用，说明限制。"
        } else {
            "联网搜索已关闭，请根据已有知识和记忆回答。如需实时信息，请提醒用户开启联网搜索。"
        };
        let spoken_input = format!(
            "[实时语音通话。用简洁自然的口语回答，避免表格和 Markdown 格式。{retrieval}]\n\n{transcript}"
        );

        req.input = match self.heard {
            Some(n) => format!(
                "[用户打断了上一次语音回复，只完整播放了前 {n} 个语音片段。不要假定用户已经听完整段文字。]\n{spoken_input}"
            ),
            None => spoken_input,
        };
    }

    pub fn approval(&self, name: &str) -> ApprovalDecision {
        if self.web_search && is_voice_web_read_tool(name) {
            ApprovalDecision::AllowOnce
        } else {
            ApprovalDecision::Deny
        }
    }

    async fn send(&self, ev: SpeechEvent) {
        tokio::select! {
            _ = self.handle.cancelled() => {}
            sent = self.tx.send(ev) => if sent.is_err() { self.handle.cancel(); }
        }
    }

    pub async fn forward(&self, event: &TurnEvent) {
        let ev = match event {
            TurnEvent::MessageDelta { delta } => SpeechEvent::Text(delta.clone()),
            TurnEvent::DraftReset { text_bytes, .. } => SpeechEvent::Rewind(*text_bytes),
            TurnEvent::ToolStarted { name, .. } => SpeechEvent::Tool(name.clone(), "running"),
            TurnEvent::ToolCompleted { name, is_error, .. } => {
                SpeechEvent::Tool(name.clone(), if *is_error { "error" } else { "done" })
            }
            TurnEvent::Error { message, .. } => SpeechEvent::Failed(message.clone()),
            _ => return,
        };
        self.send(ev).await;
    }

    pub async fn generated(&self, text: &str, saved: eyre::Result<()>) {
        self.send(match saved {
            Ok(()) => SpeechEvent::Generated(text.to_owned()),
            Err(err) => SpeechEvent::Failed(err.to_string()),
        })
        .await;
    }
}

impl VoiceSessionConfig {
    fn update(
        &mut self,
        state: &AppState,
        identity: &AuthIdentity,
        patch: VoiceConfigPayload,
    ) -> Result<(), String> {
        if self.session_id.is_empty() {
            let (root, team) = crate::rpc::resolve_session_workspace(
                state,
                identity,
                patch.workspace_root.as_deref(),
                None,
            )
            .map_err(|e| e.message)?;
            // Check team write seat before creating any voice session row.
            if !state.config.solo_mode
                && !identity.is_admin()
                && let Some(id) = team.as_deref()
            {
                let grant = state
                    .store
                    .effective_grant_for_user(identity.team_actor(), id)
                    .map_err(|e| crate::rpc::map_team_err(e).message)?;
                if !grant.is_some_and(|g| g.seat.can_write()) {
                    return Err("workspace write access required".into());
                }
            }
            let user = &identity.user.id;
            let session = state
                .store
                .open_voice_session(
                    user,
                    &root,
                    team.as_deref(),
                    &legacy_voice_session_id(user),
                    UNIFIED_VOICE_SESSION_TITLE,
                )
                .map_err(|e| e.to_string())?;
            crate::rpc::authorize_session_write(state, identity, &session)
                .map_err(|e| e.message)?;
            self.session_id = session.session_id;
            self.workspace_root = session.workspace_root;
        } else if patch
            .workspace_root
            .as_deref()
            .is_some_and(|root| root != self.workspace_root)
        {
            return Err("Switching workspaces requires a new voice call".into());
        }
        if patch
            .session_id
            .as_deref()
            .is_some_and(|sid| sid != self.session_id)
        {
            return Err("The voice session belongs to a different workspace".into());
        }
        if let Some(voice) = patch.voice.filter(|v| !v.trim().is_empty()) {
            self.voice = voice.trim().to_owned();
        }
        if let Some(lang) = patch.language {
            self.language = Some(lang.trim().to_owned()).filter(|l| !l.is_empty() && l != "auto");
        }
        if let Some(sr) = patch.sample_rate {
            self.sample_rate = sr.clamp(8_000, 48_000);
        }
        if let Some(enabled) = patch.web_search {
            self.web_search = enabled;
        }
        Ok(())
    }
}

struct VoiceInput {
    handle: TurnHandle,
    request_id: Option<u64>,
    cfg: VoiceSessionConfig,
    pcm: Vec<u8>,
    text: Option<String>,
    heard: Option<usize>,
}

enum Command {
    Speak(Box<VoiceInput>),
    Interrupted(Option<u64>),
}

async fn handle_voice_ws(socket: WebSocket, state: Arc<AppState>, identity: AuthIdentity) {
    let (mut ws_tx, mut ws_rx) = socket.split();
    let (out_tx, mut out_rx) = mpsc::channel::<Value>(64);

    let writer = tokio::spawn(async move {
        let mut ping_interval = tokio::time::interval(VOICE_WS_PING_INTERVAL);
        ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ping_interval.tick().await;
        loop {
            tokio::select! {
                msg = out_rx.recv() => {
                    let Some(val) = msg else { break };
                    if ws_tx.send(AxumWsMessage::Text(val.to_string().into())).await.is_err() {
                        break;
                    }
                }
                _ = ping_interval.tick() => {
                    if ws_tx.send(AxumWsMessage::Ping(Vec::new().into())).await.is_err() {
                        break;
                    }
                }
            }
        }
    });

    let mut cfg = VoiceSessionConfig {
        session_id: String::new(),
        workspace_root: String::new(),
        voice: "vivian".into(),
        language: Some("zh".into()),
        sample_rate: 16_000,
        web_search: true,
    };
    // One consumer per socket. The reader keeps accepting PCM while the current
    // turn is being cancelled. An interrupt acknowledgment is ordered after it.
    let (jobs, mut queue) = mpsc::channel::<Command>(4);
    let worker_tx = out_tx.clone();
    let mut shutdown_rx = state.shutdown_tx.as_ref().map(|tx| tx.subscribe());
    let worker_state = state.clone();
    let worker_identity = identity.clone();
    let worker = tokio::spawn(async move {
        let mut interrupted = false;
        while let Some(cmd) = queue.recv().await {
            let id = match cmd {
                Command::Speak(input) => {
                    let id = input.request_id;
                    let cancel = input.handle.cancel_token();
                    if !cancel.is_cancelled() {
                        run_voice_turn(&worker_state, &worker_identity, *input, &worker_tx).await;
                    }
                    // A Notebook interrupt cancels the shared handle directly.
                    // Report it even if no barge-in arrived on this socket.
                    interrupted = cancel.is_cancelled();
                    if !interrupted {
                        continue;
                    }
                    id
                }
                // Playback may outlive generation. In that case the request
                // already returned normally, but its audio still needs an ack.
                Command::Interrupted(id) if !interrupted => id,
                Command::Interrupted(_) => continue,
            };
            if worker_tx
                .send(json!({"type":"voice.interrupted", "request_id": id}))
                .await
                .is_err()
            {
                break;
            }
        }
    });

    let mut pcm = Vec::new();
    let mut overflow = false;
    let mut active: Option<(Option<u64>, TurnHandle)> = None;
    let mut heard = None;
    loop {
        let next_frame = tokio::select! {
            frame = ws_rx.next() => frame,
            _ = out_tx.closed() => break,
            changed = async {
                match shutdown_rx.as_mut() {
                    Some(rx) => rx.changed().await,
                    None => std::future::pending().await,
                }
            } => {
                if changed.is_err() || shutdown_rx.as_ref().is_some_and(|r| *r.borrow()) {
                    break;
                }
                continue;
            }
        };

        let Some(frame) = next_frame else {
            break;
        };
        let Ok(msg) = frame else {
            break;
        };

        match msg {
            AxumWsMessage::Binary(bytes) => {
                let capacity = cfg.sample_rate as usize * 2 * MAX_UTTERANCE_SECONDS;
                if pcm.len() + bytes.len() > capacity {
                    overflow = true;
                    pcm.clear();
                } else if !overflow {
                    pcm.extend_from_slice(&bytes);
                }
            }
            AxumWsMessage::Text(raw) => {
                let Ok(val) = serde_json::from_str::<Value>(&raw) else {
                    let _ = out_tx
                        .send(json!({"type":"voice.error","error":"invalid JSON frame"}))
                        .await;
                    continue;
                };
                let id = val.get("request_id").and_then(Value::as_u64);
                match val.get("type").and_then(Value::as_str).unwrap_or("") {
                    "voice.config" => {
                        let result = serde_json::from_value::<VoiceConfigPayload>(val)
                            .map_err(|err| err.to_string())
                            .and_then(|patch| cfg.update(&state, &identity, patch));
                        if let Err(error) = result {
                            let _ = out_tx
                                .send(json!({"type":"voice.error", "error":error, "fatal":true}))
                                .await;
                            break;
                        }
                        let _ = out_tx
                            .send(json!({
                                "type":"voice.ready", "session_id":cfg.session_id,
                                "workspace_root":cfg.workspace_root, "voice":cfg.voice,
                                "language":cfg.language.as_deref().unwrap_or("auto"),
                                "sample_rate":cfg.sample_rate, "web_search":cfg.web_search,
                            }))
                            .await;
                    }
                    "voice.barge_in" => {
                        // A late interrupt for a previous request must never
                        // cancel the current turn on this socket.
                        if active.as_ref().is_none_or(|(current, _)| *current != id) {
                            continue;
                        }
                        if let Some((_, turn)) = active.take() {
                            turn.cancel();
                            heard = val
                                .get("played_chunks")
                                .and_then(Value::as_u64)
                                .map(|n| n as usize);
                        }
                        if jobs.send(Command::Interrupted(id)).await.is_err() {
                            break;
                        }
                    }
                    "voice.reset_audio" => {
                        pcm.clear();
                        overflow = false;
                    }
                    "voice.commit" => {
                        let text = val
                            .get("text")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned);
                        let audio = std::mem::take(&mut pcm);
                        let too_long = std::mem::take(&mut overflow);
                        if cfg.session_id.is_empty() || (too_long && text.is_none()) {
                            let error = if cfg.session_id.is_empty() {
                                "Configure a voice session first"
                            } else {
                                "Speech exceeded the utterance limit. Please send a shorter segment."
                            };
                            let _ = out_tx
                                .send(json!({"type":"voice.error","request_id":id,"error":error}))
                                .await;
                            continue;
                        }
                        if text.is_none() && audio.len() < 1600 {
                            let _ = out_tx.send(json!({"type":"voice.state","request_id":id,"state":"listening"})).await;
                            continue;
                        }
                        let handle = TurnHandle::new(format!("trn_{}", Uuid::now_v7().simple()));
                        if let Some((_, old)) = active.replace((id, handle.clone())) {
                            old.cancel();
                        }
                        let input = VoiceInput {
                            handle,
                            request_id: id,
                            cfg: cfg.clone(),
                            pcm: audio,
                            text,
                            heard: heard.take(),
                        };
                        if jobs.send(Command::Speak(Box::new(input))).await.is_err() {
                            break;
                        }
                    }
                    _ => {}
                }
            }
            AxumWsMessage::Close(_) => break,
            _ => {}
        }
    }

    if let Some((_, turn)) = active {
        turn.cancel();
    }
    drop(jobs);
    drop(out_tx);
    let _ = worker.await;
    let _ = writer.await;
}

#[derive(Clone)]
struct VoiceOutput {
    tx: mpsc::Sender<Value>,
    turn_id: String,
    request_id: Option<u64>,
}

impl VoiceOutput {
    async fn send(&self, mut frame: Value) {
        frame["request_id"] = json!(self.request_id);
        frame["turn_id"] = json!(self.turn_id);
        let _ = self.tx.send(frame).await;
    }

    async fn error(&self, error: &str) {
        self.send(json!({"type":"voice.error", "error":error}))
            .await;
    }
}

struct SpeechQueue {
    sentences: mpsc::Sender<String>,
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<Result<(), String>>,
}

impl SpeechQueue {
    fn start(
        state: &AppState,
        cfg: &VoiceSessionConfig,
        output: VoiceOutput,
        handle: &TurnHandle,
    ) -> Self {
        let (sentences, mut rx) = mpsc::channel::<String>(32);
        let cancel = handle.cancel_token().child_token();
        let stop = cancel.clone();
        let data = state.store.data_dir().to_path_buf();
        let voice = cfg.voice.clone();
        let language = cfg.language.clone();
        // Open while the model is generating the first clause.
        let task = tokio::spawn(async move {
            let ep = MediaEndpoints::from_env();
            let base = ep.tts_url.ok_or("Speech synthesis is not configured")?;
            let mut conn = tokio::select! {
                _ = stop.cancelled() => return Ok(()),
                opened = OaspWsSession::connect(&base, ep.api_key.as_deref()) =>
                    opened.map_err(|err| err.message)?,
            };
            let mut seq = 0;
            loop {
                let sentence = tokio::select! {
                    _ = stop.cancelled() => break,
                    next = rx.recv() => match next {
                        Some(sentence) => sentence,
                        None => break,
                    },
                };
                let result = synthesize_turn_wav_on_ws(
                    &mut conn,
                    &data,
                    &voice,
                    &sentence,
                    language.as_deref(),
                    stop.clone(),
                )
                .await;
                if stop.is_cancelled() {
                    break;
                }
                let wav = result.map_err(|err| err.message)?;
                let duration = wav_duration_sec(&wav).unwrap_or(0.0);
                let audio = base64::engine::general_purpose::STANDARD.encode(wav);
                let frame = json!({
                    "type":"voice.audio", "seq":seq, "text":sentence,
                    "duration_sec":duration, "sample_rate":24000, "audio_base64":audio,
                });
                tokio::select! {
                    _ = stop.cancelled() => break,
                    _ = output.send(frame) => seq += 1,
                }
            }
            conn.close().await;
            Ok(())
        });
        Self {
            sentences,
            cancel,
            task,
        }
    }

    async fn enqueue(&self, sentences: Vec<String>) {
        for sentence in sentences {
            tokio::select! {
                _ = self.cancel.cancelled() => return,
                sent = self.sentences.send(sentence) => if sent.is_err() { return; },
            }
        }
    }

    async fn finish(self) -> Result<(), String> {
        drop(self.sentences);
        self.task.await.map_err(|err| err.to_string())?
    }
}

async fn run_voice_turn(
    state: &Arc<AppState>,
    identity: &AuthIdentity,
    input: VoiceInput,
    out_tx: &mpsc::Sender<Value>,
) {
    let VoiceInput {
        handle,
        request_id,
        cfg,
        pcm,
        text,
        heard,
    } = input;
    let output = VoiceOutput {
        tx: out_tx.clone(),
        turn_id: handle.turn_id.clone(),
        request_id,
    };
    let (transcript, asr_ms, duration) = if let Some(text) = text {
        (text, 0.0, None)
    } else {
        output
            .send(json!({"type":"voice.state","state":"transcribing"}))
            .await;
        let wav = encode_wav(&pcm, cfg.sample_rate, 1, 16);
        match transcribe_wav_on_oasp(&wav, cfg.language.as_deref(), handle.cancel_token()).await {
            Ok(tr) => (
                tr.text.trim().to_string(),
                tr.wall_ms.unwrap_or(0.0),
                Some(tr.duration_sec),
            ),
            Err(err) => {
                if !handle.is_cancelled() {
                    output.error(&err.message).await;
                }
                return;
            }
        }
    };
    if handle.is_cancelled() {
        return;
    }
    if transcript.is_empty() {
        output
            .send(json!({"type":"voice.state","state":"listening"}))
            .await;
        return;
    }

    let (tx, mut stream) = mpsc::channel(128);
    let params = TurnStartParams {
        session_id: cfg.session_id.clone(),
        input: transcript.clone(),
        media: Vec::new(),
        permission_profile: None,
        model: None,
        effort: None,
        grounding_mode: Some(GroundingMode::Open),
        source_ids: None,
    };
    let voice = VoiceTurn {
        handle: handle.clone(),
        web_search: cfg.web_search,
        heard,
        tx,
    };
    if let Err(err) = crate::rpc::turn::start_turn(state, identity, params, Some(voice)).await {
        if !handle.is_cancelled() {
            output.error(&err.message).await;
        }
        return;
    }
    // Only admitted turns enter the transcript. Session history is written by the shared pump.
    output
        .send(json!({
            "type":"voice.transcript","session_id":cfg.session_id,"text":transcript,
            "asr_ms":asr_ms,"duration_sec":duration,
        }))
        .await;
    output
        .send(json!({"type":"voice.state","state":"thinking","session_id":cfg.session_id}))
        .await;
    let mut speech = SpeechQueue::start(state, &cfg, output.clone(), &handle);
    let mut chunker = SentenceChunker::default();
    let mut reply = String::new();
    let mut generated = false;
    let mut failure = None;
    let mut tools = Vec::new();
    // Drain through channel close, including on cancellation. The sender belongs
    // to the shared pump and is dropped only after it has released the turn.
    while let Some(event) = stream.recv().await {
        if handle.is_cancelled() {
            continue;
        }
        match event {
            SpeechEvent::Text(delta) => {
                reply.push_str(&delta);
                output
                    .send(json!({"type":"voice.assistant_delta","delta":delta}))
                    .await;
                speech.enqueue(chunker.push(&delta)).await;
            }
            SpeechEvent::Rewind(bytes) => {
                if bytes == 0 {
                    continue;
                }
                crate::backend::discard_draft_tail(&mut reply, bytes);
                speech.cancel.cancel();
                let _ = speech.finish().await;
                output
                    .send(json!({"type":"voice.draft_reset","text":reply}))
                    .await;
                chunker = SentenceChunker::default();
                speech = SpeechQueue::start(state, &cfg, output.clone(), &handle);
            }
            SpeechEvent::Tool(name, status) => {
                if status == "running" && !tools.contains(&name) {
                    tools.push(name.clone());
                }
                output
                    .send(json!({"type":"voice.tool","name":name,"status":status}))
                    .await;
            }
            SpeechEvent::Generated(text) => {
                if let Some(tail) = text.strip_prefix(&reply) {
                    speech.enqueue(chunker.push(tail)).await;
                }
                speech.enqueue(chunker.finish()).await;
                reply = text;
                generated = true;
            }
            SpeechEvent::Failed(message) => {
                speech.cancel.cancel();
                failure = Some(message);
            }
        }
    }

    let audio = speech.finish().await;
    let interrupted = handle.is_cancelled();
    let status = if interrupted {
        " · 已打断"
    } else if failure.is_some() || !generated {
        " · 回复未完成"
    } else if audio.is_err() {
        " · 合成失败"
    } else {
        ""
    };
    let when = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S UTC");
    let mut entry = format!("## {when}{status}\n\n**你**\n\n{transcript}");
    if !reply.is_empty() {
        entry.push_str(&format!("\n\n**Octo** · {}\n\n{reply}", cfg.voice));
    }
    if !tools.is_empty() {
        entry.push_str(&format!("\n\n> 调用工具：{}", tools.join("、")));
    }
    match state
        .store
        .append_voice_note(&cfg.session_id, UNIFIED_VOICE_SESSION_TITLE, &entry)
    {
        Ok(note) => {
            state.hub.emit_session_event(
                &cfg.session_id,
                None,
                events::NOTEBOOK_NOTE_UPDATED,
                json!({"action":"upserted","note":note}),
            );
            output.send(json!({
                "type":"voice.archived","session_id":cfg.session_id,"messages":if reply.is_empty() {1} else {2}
            })).await;
        }
        Err(err) => {
            output
                .send(json!({"type":"voice.archive_error","error":err.to_string()}))
                .await
        }
    }
    if interrupted {
        return;
    }
    if let Some(err) = failure.or_else(|| audio.err()) {
        output.error(&err).await;
    } else if !generated {
        output.error("Voice turn ended without a reply").await;
    } else {
        output
            .send(json!({"type":"voice.turn_done","session_id":cfg.session_id,"text":reply}))
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_state(solo: bool) -> (tempfile::TempDir, Arc<AppState>, AuthIdentity) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("default");
        std::fs::create_dir(&root).unwrap();
        let store = Arc::new(octos_store::Store::open(dir.path()).unwrap());
        let config = crate::ServerConfig::new("127.0.0.1:0".parse().unwrap(), solo, root);
        let state = AppState::new(
            config,
            store,
            Arc::new(crate::backend::StubTurnBackend::new()),
        );
        let caller = test_user(&state, "caller@example.com");
        (dir, state, caller)
    }

    fn test_user(state: &AppState, email: &str) -> AuthIdentity {
        AuthIdentity {
            user: state
                .store
                .create_user(email, "Voice", octos_ui_protocol::UserRole::User)
                .unwrap(),
            is_admin_token: false,
            raw_token: None,
        }
    }

    fn empty_voice_cfg() -> VoiceSessionConfig {
        VoiceSessionConfig {
            session_id: String::new(),
            workspace_root: String::new(),
            voice: "test".into(),
            language: None,
            sample_rate: 16_000,
            web_search: false,
        }
    }

    fn config_patch(workspace_root: Option<String>) -> VoiceConfigPayload {
        VoiceConfigPayload {
            session_id: None,
            workspace_root,
            voice: None,
            language: None,
            sample_rate: None,
            web_search: None,
        }
    }

    #[test]
    fn draft_reset_handles_partial_utf8_and_oversized_counts() {
        let mut text = "a中🦀".to_string();
        crate::backend::discard_draft_tail(&mut text, 0);
        assert_eq!(text, "a中🦀");
        crate::backend::discard_draft_tail(&mut text, 1);
        assert_eq!(text, "a中");
        crate::backend::discard_draft_tail(&mut text, 3);
        assert_eq!(text, "a");
        crate::backend::discard_draft_tail(&mut text, usize::MAX);
        assert!(text.is_empty());
    }

    #[tokio::test]
    async fn voice_config_confines_workspaces_and_rechecks_team_write_access() {
        use octos_ui_protocol::TeamSeat;

        let (_dir, state, mut caller) = test_state(false);
        let outside = state
            .config
            .default_workspace
            .to_string_lossy()
            .into_owned();

        // Non-admin cannot open a voice session in the server default workspace.
        let mut cfg = empty_voice_cfg();
        assert!(
            cfg.update(&state, &caller, config_patch(Some(outside.clone())))
                .is_err()
        );
        assert!(
            state
                .store
                .list_sessions(None, None, None, 100, 0)
                .unwrap()
                .is_empty()
        );

        // Admin can open in the server default workspace, but once admin is revoked,
        // starting a voice turn on that session is rejected.
        caller.is_admin_token = true;
        cfg.update(&state, &caller, config_patch(Some(outside.clone())))
            .unwrap();
        assert_eq!(cfg.workspace_root, outside);
        caller.is_admin_token = false;
        let (tx, _rx) = mpsc::channel(8);
        let voice = VoiceTurn {
            handle: TurnHandle::new("trn_revoked_admin"),
            web_search: false,
            heard: None,
            tx,
        };
        let params = TurnStartParams {
            session_id: cfg.session_id.clone(),
            input: "hello".into(),
            media: Vec::new(),
            permission_profile: None,
            model: None,
            effort: None,
            grounding_mode: Some(GroundingMode::Open),
            source_ids: None,
        };
        assert!(
            crate::rpc::turn::start_turn(&state, &caller, params, Some(voice))
                .await
                .is_err()
        );

        // Team Editor can open a voice session; once demoted to Reviewer, opening
        // fails without inserting a new session row.
        let owner = test_user(&state, "owner@example.com");
        let editor = test_user(&state, "editor@example.com");
        state.store.set_team_owner(&owner.user.id).unwrap();
        let team = state
            .store
            .create_team_workspace(&owner.user.id, "Test", None)
            .unwrap();
        let (_, invite) = state
            .store
            .create_invitation(
                &owner.user.id,
                &editor.user.email,
                &team.workspace_id,
                TeamSeat::Editor,
            )
            .unwrap();
        state
            .store
            .accept_invitation(&invite, editor.team_actor(), &editor.user.email)
            .unwrap();

        let mut team_cfg = empty_voice_cfg();
        team_cfg
            .update(&state, &editor, config_patch(Some(team.root.clone())))
            .unwrap();
        let team_session = state
            .store
            .get_session(&team_cfg.session_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            team_session.team_workspace_id.as_deref(),
            Some(team.workspace_id.as_str())
        );

        state
            .store
            .set_member_seat(
                &owner.user.id,
                &editor.user.id,
                &team.workspace_id,
                TeamSeat::Reviewer,
                None,
            )
            .unwrap();
        let sessions_before = state
            .store
            .list_sessions(None, None, None, 100, 0)
            .unwrap()
            .len();
        let mut reviewer_cfg = empty_voice_cfg();
        assert!(
            reviewer_cfg
                .update(&state, &editor, config_patch(Some(team.root)))
                .is_err()
        );
        assert_eq!(
            state
                .store
                .list_sessions(None, None, None, 100, 0)
                .unwrap()
                .len(),
            sessions_before
        );
    }

    #[tokio::test]
    async fn voice_config_isolates_legacy_default_workspace_session_for_non_admin() {
        let (_dir, state, mut caller) = test_state(false);
        let legacy_id = legacy_voice_session_id(&caller.user.id);
        let default_ws = state
            .config
            .default_workspace
            .to_string_lossy()
            .into_owned();
        let (old, _) = state
            .store
            .open_or_create_session(
                Some(&legacy_id),
                &caller.user.id,
                &caller.user.id,
                &default_ws,
                None,
                Some("Legacy Voice"),
            )
            .unwrap();

        // Non-admin opening an implicit voice call gets a personal-workspace session
        // and leaves the pre-migration default-workspace record untouched.
        caller.is_admin_token = false;
        let mut cfg = empty_voice_cfg();
        cfg.update(&state, &caller, config_patch(None)).unwrap();
        assert_ne!(cfg.session_id, old.session_id);
        assert_ne!(cfg.workspace_root, old.workspace_root);
        assert_eq!(
            state
                .store
                .get_session(&legacy_id)
                .unwrap()
                .unwrap()
                .workspace_root,
            old.workspace_root
        );
    }

    #[test]
    fn sentence_chunker_splits_clauses_and_strips_markdown() {
        let mut ch = SentenceChunker::default();
        let mut emitted = Vec::new();
        emitted.extend(ch.push("你好，今天**北京天气**非常晴朗，温度大概二十二度。"));
        emitted.extend(ch.push("详情看 [气象局](https://example.com)！```python\nprint(1)\n```"));
        emitted.extend(ch.push("还有什么需要帮忙的吗"));
        emitted.extend(ch.finish());

        assert!(
            emitted.len() >= 3,
            "expected multiple spoken chunks, got {emitted:?}"
        );
        assert!(
            emitted
                .iter()
                .all(|s| !s.contains("**") && !s.contains("print(1)"))
        );
        assert!(
            emitted
                .iter()
                .any(|s| s.contains("气象局") && !s.contains("https://"))
        );
    }

    #[tokio::test]
    async fn voice_ws_route_requires_authentication() {
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use tower::ServiceExt;

        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("workspace");
        std::fs::create_dir_all(&ws).unwrap();
        let store = Arc::new(octos_store::Store::open(dir.path()).unwrap());
        let mut cfg = crate::ServerConfig::new("127.0.0.1:0".parse().unwrap(), false, ws);
        cfg.allow_missing_connect_info_for_tests = true;
        let backend: Arc<dyn crate::TurnBackend> = Arc::new(crate::backend::StubTurnBackend::new());
        let state = AppState::new(cfg, store, backend);
        let app = crate::build_router(state);

        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/audio/voice/ws")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn voice_web_read_tool_policy_blocks_mutations_and_allows_web_reads() {
        assert!(is_voice_web_read_tool("web_search"));
        assert!(is_voice_web_read_tool("web_fetch"));
        assert!(is_voice_web_read_tool("mcp__web-tools__web_search"));
        assert!(is_voice_web_read_tool("mcp__web-tools__web_fetch"));
        assert!(is_voice_web_read_tool("mcp__web-tools__deep_search"));

        // Never auto-approve mutating, browser-interactive, or shell tools in voice calls.
        assert!(!is_voice_web_read_tool("exec_command"));
        assert!(!is_voice_web_read_tool("write_file"));
        assert!(!is_voice_web_read_tool("edit_file"));
        assert!(!is_voice_web_read_tool("mcp__web-tools__browser_act"));
        assert!(!is_voice_web_read_tool("mcp__office__create_pptx"));
        assert!(!is_voice_web_read_tool("mcp__office__web_fetch"));
        assert!(!is_voice_web_read_tool("mcp__web-tools__export__web_fetch"));

        assert!(is_web_search_connector_name("web-tools"));
        assert!(is_web_search_connector_name("Tavily-Search"));
        assert!(!is_web_search_connector_name("office"));
    }

    #[test]
    fn legacy_voice_session_id_is_deterministic_and_valid() {
        let a = legacy_voice_session_id("local");
        let b = legacy_voice_session_id("local");
        assert_eq!(a, b);
        assert_eq!(a, "voice-notebook-local");
        assert!(octos_store::validate_session_id(&a).is_ok());

        let sanitized = legacy_voice_session_id("usr:alice/dev@home");
        assert_eq!(sanitized, "voice-notebook-usralicedevhome");
        assert!(octos_store::validate_session_id(&sanitized).is_ok());

        let fallback = legacy_voice_session_id("   ");
        assert_eq!(fallback, "voice-notebook-default");
        assert!(octos_store::validate_session_id(&fallback).is_ok());
    }
}
