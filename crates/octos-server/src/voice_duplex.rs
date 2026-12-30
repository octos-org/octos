//! Full-duplex real-time voice WebSocket (`GET /api/audio/voice/ws`).
//!
//! Bridges browser pure-Rust WASM AEC3 (`sonora_wasm.wasm`) microphone streams directly
//! to OASP WebSocket `qwen3-asr` -> live Octos Agent turn (with tools & session history)
//! -> sentence-by-sentence streaming OASP WebSocket `qwen3-tts` (including cloned voices),
//! with instant barge-in cancellation (`task.cancel`) and interrupted-turn truncation.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::extract::ws::{Message as AxumWsMessage, WebSocket, WebSocketUpgrade};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use futures::{SinkExt as _, StreamExt as _};
use octos_ui_protocol::{ApprovalDecision, McpTransport, PermissionProfile, events};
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
const MAX_UTTERANCE_PCM_BYTES: usize = 16_000 * 2 * 60; // 60s @ 16 kHz PCM16 mono
const VOICE_WS_PING_INTERVAL: Duration = Duration::from_secs(25);
const FIRST_CLAUSE_MIN_CHARS: usize = 14;
const REGULAR_CLAUSE_MIN_CHARS: usize = 24;
const UNIFIED_VOICE_SESSION_TITLE: &str = "Octo 实时语音笔记";

/// Deterministic unified session ID per user so all live voice calls accumulate
/// in a single Notebook session instead of spawning one session per call.
pub(crate) fn unified_voice_session_id(user_id: &str) -> String {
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
    permission_profile: PermissionProfile,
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
    #[serde(default)]
    permission_profile: Option<PermissionProfile>,
}

/// Read-only web search/fetch tools permitted during a live voice call when the
/// user enables the Web Search toggle. Never approves shell, file-write, or browser mutation tools.
pub(crate) fn is_voice_web_read_tool(tool_name: &str) -> bool {
    if matches!(tool_name, "web_search" | "web_fetch") {
        return true;
    }
    if let Some(rest) = tool_name.strip_prefix("mcp__") {
        return rest.ends_with("__web_search")
            || rest.ends_with("__web_fetch")
            || rest.ends_with("__deep_search");
    }
    false
}

fn is_web_search_connector_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    lower == "web-tools"
        || lower == "web_tools"
        || lower.contains("search")
        || lower.contains("tavily")
        || lower.contains("brave")
        || lower.contains("exa")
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
        session_id: unified_voice_session_id(&identity.user.id),
        workspace_root: state.config.default_workspace.to_string_lossy().to_string(),
        voice: "vivian".to_string(),
        language: Some("zh".to_string()),
        sample_rate: 16_000,
        web_search: true,
        permission_profile: PermissionProfile::Sandbox,
    };

    let mut utterance_pcm: Vec<u8> = Vec::with_capacity(16_000 * 2 * 4);
    let mut active_turn_cancel: Option<CancellationToken> = None;
    let mut shutdown_rx = state.shutdown_tx.as_ref().map(|tx| tx.subscribe());

    loop {
        let next_frame = tokio::select! {
            frame = ws_rx.next() => frame,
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
                let remaining = MAX_UTTERANCE_PCM_BYTES.saturating_sub(utterance_pcm.len());
                if remaining > 0 {
                    let take = bytes.len().min(remaining);
                    utterance_pcm.extend_from_slice(&bytes[..take]);
                }
            }
            AxumWsMessage::Text(raw) => {
                let Ok(val) = serde_json::from_str::<Value>(raw.as_ref()) else {
                    let _ = out_tx
                        .send(json!({ "type": "voice.error", "error": "invalid JSON frame" }))
                        .await;
                    continue;
                };
                let kind = val.get("type").and_then(Value::as_str).unwrap_or("");
                match kind {
                    "voice.config" => {
                        if let Ok(patch) = serde_json::from_value::<VoiceConfigPayload>(val) {
                            if let Some(sid) = patch
                                .session_id
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                cfg.session_id = sid.to_string();
                            }
                            if let Some(ws_root) = patch
                                .workspace_root
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                cfg.workspace_root = ws_root.to_string();
                            }
                            if let Some(voice) = patch
                                .voice
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                cfg.voice = voice.to_string();
                            }
                            if let Some(lang) = patch.language {
                                let trimmed = lang.trim();
                                cfg.language = (!trimmed.is_empty() && trimmed != "auto")
                                    .then(|| trimmed.to_string());
                            }
                            if let Some(sr) = patch.sample_rate {
                                cfg.sample_rate = sr.clamp(8_000, 48_000);
                            }
                            if let Some(ws_enabled) = patch.web_search {
                                cfg.web_search = ws_enabled;
                            }
                            if let Some(perm) = patch.permission_profile
                                && (perm != PermissionProfile::Full
                                    || state.config.solo_mode
                                    || identity.is_admin())
                            {
                                cfg.permission_profile = perm;
                            }
                        }
                        let _ = out_tx
                            .send(json!({
                                "type": "voice.ready",
                                "session_id": cfg.session_id,
                                "workspace_root": cfg.workspace_root,
                                "voice": cfg.voice,
                                "language": cfg.language.as_deref().unwrap_or("auto"),
                                "sample_rate": cfg.sample_rate,
                                "web_search": cfg.web_search,
                            }))
                            .await;
                    }
                    "voice.barge_in" => {
                        if let Some(cancel) = active_turn_cancel.take() {
                            cancel.cancel();
                        }
                        let _ = out_tx.send(json!({ "type": "voice.interrupted" })).await;
                    }
                    "voice.reset_audio" => {
                        utterance_pcm.clear();
                    }
                    "voice.commit" => {
                        let direct_text = val
                            .get("text")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        let pcm = std::mem::take(&mut utterance_pcm);
                        if direct_text.is_none() && pcm.len() < 1600 {
                            let _ = out_tx
                                .send(json!({ "type": "voice.state", "state": "listening" }))
                                .await;
                            continue;
                        }
                        if let Some(prev) = active_turn_cancel.take() {
                            prev.cancel();
                        }
                        let turn_cancel = CancellationToken::new();
                        active_turn_cancel = Some(turn_cancel.clone());
                        let st = state.clone();
                        let id = identity.clone();
                        let turn_cfg = cfg.clone();
                        let tx = out_tx.clone();
                        tokio::spawn(async move {
                            run_voice_turn(st, id, turn_cfg, pcm, direct_text, turn_cancel, tx)
                                .await;
                        });
                    }
                    _ => {}
                }
            }
            AxumWsMessage::Close(_) => break,
            _ => {}
        }
    }

    if let Some(cancel) = active_turn_cancel.take() {
        cancel.cancel();
    }
    drop(out_tx);
    let _ = writer.await;
}

async fn run_voice_turn(
    state: Arc<AppState>,
    identity: AuthIdentity,
    cfg: VoiceSessionConfig,
    pcm16_bytes: Vec<u8>,
    direct_text: Option<String>,
    cancel: CancellationToken,
    out_tx: mpsc::Sender<Value>,
) {
    // 1. Transcribe captured PCM16 via OASP WS qwen3-asr (or use direct text).
    let (transcript, asr_ms, duration_sec) = if let Some(text) = direct_text {
        (text, 0.0, None)
    } else {
        let _ = out_tx
            .send(json!({ "type": "voice.state", "state": "transcribing" }))
            .await;
        let wav = encode_wav(&pcm16_bytes, cfg.sample_rate, 1, 16);
        match transcribe_wav_on_oasp(&wav, cfg.language.as_deref(), cancel.clone()).await {
            Ok(tr) => (
                tr.text.trim().to_string(),
                tr.wall_ms.unwrap_or(0.0),
                Some(tr.duration_sec),
            ),
            Err(err) => {
                if !cancel.is_cancelled() {
                    let _ = out_tx
                        .send(json!({ "type": "voice.error", "error": err.message }))
                        .await;
                }
                return;
            }
        }
    };

    if cancel.is_cancelled() {
        return;
    }
    if transcript.is_empty() {
        let _ = out_tx
            .send(json!({ "type": "voice.state", "state": "listening" }))
            .await;
        return;
    }

    // 2. Ensure the unified voice Octos session exists BEFORE emitting `voice.transcript`
    // so immediate client Notebook sync never races session creation.
    let (sess, created) = match state.store.open_or_create_session(
        Some(&cfg.session_id),
        &identity.user.id,
        &identity.user.id,
        &cfg.workspace_root,
        None,
        Some(UNIFIED_VOICE_SESSION_TITLE),
    ) {
        Ok(pair) => pair,
        Err(err) => {
            let _ = out_tx
                .send(json!({ "type": "voice.error", "error": err.to_string() }))
                .await;
            return;
        }
    };
    if created && sess.permission_profile != cfg.permission_profile {
        let _ = state
            .store
            .update_session_permission(&sess.session_id, cfg.permission_profile);
    }

    let _ = out_tx
        .send(json!({
            "type": "voice.transcript",
            "text": transcript,
            "asr_ms": asr_ms,
            "duration_sec": duration_sec,
            "session_id": sess.session_id,
        }))
        .await;

    let turn_id = format!("trn_{}", Uuid::now_v7().simple());
    let slot_handle = TurnHandle::new(turn_id.clone());
    if let Err(conflict) = state
        .hub
        .register_turn(
            &sess.session_id,
            &sess.owner_user_id,
            sess.team_workspace_id.clone(),
            slot_handle.clone(),
        )
        .await
    {
        let _ = out_tx
            .send(json!({ "type": "voice.error", "error": conflict }))
            .await;
        return;
    }

    let _ = out_tx
        .send(json!({
            "type": "voice.state",
            "state": "thinking",
            "session_id": sess.session_id,
            "turn_id": turn_id,
        }))
        .await;

    let res = execute_voice_agent_turn(
        &state,
        &identity,
        &cfg,
        &sess.session_id,
        &turn_id,
        &slot_handle,
        &transcript,
        cancel.clone(),
        &out_tx,
    )
    .await;

    state.hub.finish_turn(&sess.session_id, &turn_id).await;

    match res {
        Ok(reply) => {
            if !cancel.is_cancelled() {
                let _ = out_tx
                    .send(json!({
                        "type": "voice.turn_done",
                        "turn_id": turn_id,
                        "session_id": sess.session_id,
                        "text": reply,
                    }))
                    .await;
            }
        }
        Err(err) => {
            if !cancel.is_cancelled() {
                let _ = out_tx
                    .send(json!({ "type": "voice.error", "error": err }))
                    .await;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_voice_agent_turn(
    state: &Arc<AppState>,
    identity: &AuthIdentity,
    cfg: &VoiceSessionConfig,
    session_id: &str,
    turn_id: &str,
    slot_handle: &TurnHandle,
    transcript: &str,
    cancel: CancellationToken,
    out_tx: &mpsc::Sender<Value>,
) -> Result<String, String> {
    let history = state
        .store
        .list_active_branch_messages(session_id)
        .map_err(|e| e.to_string())?;
    state
        .store
        .append_message(
            session_id,
            Some(turn_id),
            "user",
            transcript,
            None,
            &[],
            &[],
            None,
        )
        .map_err(|e| e.to_string())?;

    let (profile, routes) = state
        .store
        .profile_llm_settings(&identity.user.id)
        .map_err(|e| e.to_string())?;
    let mut routes = routes.into_iter();
    let llm_route = routes.next();
    let can_use_privileged = state.config.solo_mode || identity.is_admin();
    let mcp_connectors: Vec<_> = state
        .store
        .list_mcp_connectors(&identity.user.id)
        .unwrap_or_default()
        .into_iter()
        .filter(|c| can_use_privileged || !matches!(c.transport, McpTransport::Stdio { .. }))
        .filter(|c| cfg.web_search || !is_web_search_connector_name(&c.name))
        .collect();
    let has_web_tools_mcp = mcp_connectors
        .iter()
        .any(|c| c.name.eq_ignore_ascii_case("web-tools"));

    // Concise voice guidance keeps replies natural, spoken, and punchy without polluting stored transcript.
    let spoken_input = if cfg.web_search {
        if has_web_tools_mcp {
            format!(
                "[实时语音通话模式 · 联网搜索已开启：请用自然口语直接回答，尽量简洁清晰、避免冗长表格和 Markdown 符号；查询实时信息（天气、餐馆、新闻、营业状态、股价等）时，请优先调用 mcp__web-tools__web_search 或 mcp__web-tools__web_fetch，但语音通话要求低延迟：最多做 1 轮快速检索（1-2 个查询），拿到结果或遇到限流/空结果时立刻结合结果或已有知识口语化回复，不要反复多轮重试搜索]\n\n{transcript}"
            )
        } else {
            format!(
                "[实时语音通话模式 · 联网搜索已开启：请用自然口语直接回答，尽量简洁清晰、避免冗长表格和 Markdown 符号；如需查实时信息请调用 web_search / web_fetch，最多做 1 轮快速检索后立刻口语化播报要点，不要反复重试]\n\n{transcript}"
            )
        }
    } else {
        format!(
            "[实时语音通话模式 · 联网搜索已关闭：禁止调用任何网络搜索或网页抓取工具，请直接基于已有知识和本地记忆自然口语简洁回答；若用户询问必须联网的实时信息，请简短提醒对方点击右上角开启「联网搜索」开关]\n\n{transcript}"
        )
    };

    let (ev_tx, mut ev_rx) = mpsc::channel::<TurnEvent>(128);
    let req = TurnRequest {
        session_id: session_id.to_string(),
        turn_id: turn_id.to_string(),
        workspace_root: cfg.workspace_root.clone(),
        input: spoken_input,
        media: Vec::new(),
        actor_user_id: Some(identity.user.id.clone()),
        actor_is_admin: identity.is_admin(),
        history,
        permission_profile: cfg.permission_profile,
        approval_scopes: Vec::new(),
        allow_saved_approval_scopes: false,
        allow_user_questions: false,
        allow_web_tools: cfg.web_search,
        model: profile.as_ref().and_then(|p| p.default_model.clone()),
        // Live voice prioritizes sub-2s spoken latency over long hidden reasoning.
        effort: Some("off".to_string()),
        llm_route,
        fallback_routes: routes.collect(),
        mcp_connectors,
        notebook: None,
    };

    let backend_handle = state
        .backend
        .start_turn(req, ev_tx)
        .await
        .map_err(|e| e.to_string())?;

    // Sentence-by-sentence streaming OASP WS TTS pipeline sharing ONE warm connection.
    let (tts_tx, mut tts_rx) = mpsc::channel::<String>(32);
    let tts_data_dir = state.store.data_dir().to_path_buf();
    let tts_voice = cfg.voice.clone();
    let tts_lang = cfg.language.clone();
    let tts_cancel = cancel.clone();
    let tts_out_tx = out_tx.clone();
    let tts_turn_id = turn_id.to_string();
    let tts_task = tokio::spawn(async move {
        let ep = MediaEndpoints::from_env();
        let Some(base) = ep.tts_url else {
            return;
        };
        let mut oasp: Option<OaspWsSession> = None;
        let mut seq: usize = 0;

        while let Some(sentence) = tokio::select! {
            _ = tts_cancel.cancelled() => None,
            item = tts_rx.recv() => item,
        } {
            if tts_cancel.is_cancelled() {
                break;
            }
            if oasp.is_none() {
                match OaspWsSession::connect(&base, ep.api_key.as_deref()).await {
                    Ok(conn) => oasp = Some(conn),
                    Err(err) => {
                        let _ = tts_out_tx
                            .send(json!({ "type": "voice.error", "error": err.message }))
                            .await;
                        break;
                    }
                }
            }
            let Some(conn) = oasp.as_mut() else {
                break;
            };
            match synthesize_turn_wav_on_ws(
                conn,
                &tts_data_dir,
                &tts_voice,
                &sentence,
                tts_lang.as_deref(),
                tts_cancel.clone(),
            )
            .await
            {
                Ok(wav) => {
                    if tts_cancel.is_cancelled() {
                        break;
                    }
                    let dur = wav_duration_sec(&wav).unwrap_or(0.0);
                    let audio_b64 = base64::engine::general_purpose::STANDARD.encode(&wav);
                    let _ = tts_out_tx
                        .send(json!({
                            "type": "voice.audio",
                            "turn_id": tts_turn_id,
                            "seq": seq,
                            "text": sentence,
                            "duration_sec": (dur * 1000.0).round() / 1000.0,
                            "sample_rate": 24000,
                            "audio_base64": audio_b64,
                        }))
                        .await;
                    seq += 1;
                }
                Err(err) => {
                    if !tts_cancel.is_cancelled() {
                        let _ = tts_out_tx
                            .send(json!({ "type": "voice.error", "error": err.message }))
                            .await;
                    }
                    break;
                }
            }
        }
        if let Some(conn) = oasp {
            conn.close().await;
        }
    });

    let mut chunker = SentenceChunker::default();
    let mut acc = String::new();
    let mut final_text: Option<String> = None;
    let mut final_err: Option<String> = None;
    let mut cancelled = false;
    let mut tts_sender = Some(tts_tx);

    loop {
        let ev = tokio::select! {
            _ = cancel.cancelled() => {
                cancelled = true;
                backend_handle.cancel();
                break;
            }
            _ = slot_handle.cancelled() => {
                cancelled = true;
                cancel.cancel();
                backend_handle.cancel();
                break;
            }
            ev = ev_rx.recv() => ev,
        };
        let Some(ev) = ev else {
            break;
        };
        match ev {
            TurnEvent::Started => state.hub.emit_session_event(
                session_id,
                Some(turn_id),
                events::TURN_STARTED,
                json!({ "turn_id": turn_id, "voice": true }),
            ),
            TurnEvent::DraftReset { text_bytes, .. } => {
                let keep = acc.len().saturating_sub(text_bytes);
                acc.truncate(keep);
            }
            TurnEvent::MessageDelta { delta } => {
                acc.push_str(&delta);
                state.hub.emit_session_event(
                    session_id,
                    Some(turn_id),
                    events::MESSAGE_DELTA,
                    json!({ "delta": delta }),
                );
                let _ = out_tx
                    .send(json!({
                        "type": "voice.assistant_delta",
                        "turn_id": turn_id,
                        "delta": delta,
                    }))
                    .await;
                if let Some(ref tx) = tts_sender {
                    for sentence in chunker.push(&delta) {
                        let _ = tx.send(sentence).await;
                    }
                }
            }
            TurnEvent::ToolStarted {
                tool_call_id,
                name,
                arguments,
            } => {
                state.hub.emit_session_event(
                    session_id,
                    Some(turn_id),
                    events::TOOL_STARTED,
                    json!({ "tool_call_id": tool_call_id, "name": name, "arguments": arguments }),
                );
                let _ = out_tx
                    .send(json!({
                        "type": "voice.tool",
                        "turn_id": turn_id,
                        "name": name,
                        "status": "running",
                    }))
                    .await;
            }
            TurnEvent::ToolCompleted {
                tool_call_id,
                name,
                output,
                is_error,
            } => {
                state.hub.emit_session_event(
                    session_id,
                    Some(turn_id),
                    events::TOOL_COMPLETED,
                    json!({
                        "tool_call_id": tool_call_id,
                        "name": name,
                        "output": output,
                        "is_error": is_error,
                    }),
                );
                let _ = out_tx
                    .send(json!({
                        "type": "voice.tool",
                        "turn_id": turn_id,
                        "name": name,
                        "status": if is_error { "error" } else { "done" },
                    }))
                    .await;
            }
            TurnEvent::ApprovalRequested(req) => {
                let decision = if cfg.web_search && is_voice_web_read_tool(&req.tool_name) {
                    ApprovalDecision::AllowOnce
                } else {
                    ApprovalDecision::Deny
                };
                let _ = state
                    .backend
                    .respond_approval(session_id, &req.request_id, decision)
                    .await;
            }
            TurnEvent::Completed {
                content,
                reasoning,
                tool_calls,
                citations,
                usage,
            } => {
                let reply = if content.trim().is_empty() {
                    acc.clone()
                } else {
                    content
                };
                if let Some(ref tx) = tts_sender {
                    for sentence in chunker.finish() {
                        let _ = tx.send(sentence).await;
                    }
                }
                let _ = state
                    .store
                    .append_message_with_citations(octos_store::NewMessage {
                        session_id,
                        turn_id: Some(turn_id),
                        role: "assistant",
                        content: &reply,
                        reasoning: reasoning.as_deref(),
                        tool_calls: &tool_calls,
                        media: &[],
                        usage: usage.as_ref(),
                        citations: &citations,
                    });
                state.hub.emit_session_event(
                    session_id,
                    Some(turn_id),
                    events::TURN_COMPLETED,
                    json!({ "turn_id": turn_id, "voice": true, "usage": usage }),
                );
                final_text = Some(reply);
                break;
            }
            TurnEvent::Error {
                message,
                tool_calls,
                usage,
            } => {
                if !acc.trim().is_empty() || !tool_calls.is_empty() {
                    let _ = state.store.append_message(
                        session_id,
                        Some(turn_id),
                        "assistant",
                        &acc,
                        None,
                        &tool_calls,
                        &[],
                        usage.as_ref(),
                    );
                }
                state.hub.emit_session_event(
                    session_id,
                    Some(turn_id),
                    events::TURN_ERROR,
                    json!({ "turn_id": turn_id, "message": message, "usage": usage }),
                );
                final_err = Some(message);
                break;
            }
            _ => {}
        }
    }

    if cancelled && !acc.trim().is_empty() {
        let truncated = format!("{} [用户打断]", acc.trim());
        let _ = state.store.append_message(
            session_id,
            Some(turn_id),
            "assistant",
            &truncated,
            None,
            &[],
            &[],
            None,
        );
    }

    // Close sentence channel so TTS finishes cleanly (or aborts immediately if cancelled).
    tts_sender.take();
    let _ = tts_task.await;

    if let Some(err) = final_err {
        return Err(err);
    }
    Ok(final_text.unwrap_or(acc))
}

#[cfg(test)]
mod tests {
    use super::*;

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

        assert!(is_web_search_connector_name("web-tools"));
        assert!(is_web_search_connector_name("Tavily-Search"));
        assert!(!is_web_search_connector_name("office"));
    }

    #[test]
    fn unified_voice_session_id_is_deterministic_and_valid() {
        let a = unified_voice_session_id("local");
        let b = unified_voice_session_id("local");
        assert_eq!(a, b);
        assert_eq!(a, "voice-notebook-local");
        assert!(octos_store::validate_session_id(&a).is_ok());

        let sanitized = unified_voice_session_id("usr:alice/dev@home");
        assert_eq!(sanitized, "voice-notebook-usralicedevhome");
        assert!(octos_store::validate_session_id(&sanitized).is_ok());

        let fallback = unified_voice_session_id("   ");
        assert_eq!(fallback, "voice-notebook-default");
        assert!(octos_store::validate_session_id(&fallback).is_ok());
    }
}
