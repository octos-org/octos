//! OASP L2 multimodal helpers (`oasp.multimodal.v1`): shared-connection
//! [`OaspEmbedder`] (`Modality::Embed`) and voice ASR/TTS task helpers
//! (`Modality::Asr`, `Modality::Tts`).

use async_trait::async_trait;
use base64::Engine as _;
use eyre::{Result, eyre};
use oasp_sdk::{
    CachePolicy, DeadlinePolicy, Modality, OaspError, OaspErrorCode, PROFILE_MULTIMODAL_V1,
    Schedule, TaskEvent, TaskSubmitParams, TaskTiming, WorkloadClass,
};
use serde_json::{Value, json};

use crate::embedding::{EmbedQueueFull, EmbeddingPriority, EmbeddingProvider};

use super::OASP_CODE_OVERLOADED_SHED;
use super::session::{OaspCancelGuard, OaspSessionHandle, next_idempotency_key};

/// Result of an OASP `Modality::Asr` transcription task.
#[derive(Clone, Debug, PartialEq)]
pub struct OaspAsrResult {
    pub text: String,
    pub timing: Option<TaskTiming>,
}

/// Result of an OASP `Modality::Tts` speech synthesis task.
#[derive(Clone, Debug, PartialEq)]
pub struct OaspTtsResult {
    pub audio_bytes: Vec<u8>,
    pub format: String,
    pub timing: Option<TaskTiming>,
}

/// [`EmbeddingProvider`] executing `Modality::Embed` over a shared multiplexed
/// OASP connection so embeddings share GPU/NPU scheduling with LLM turns.
#[derive(Clone)]
pub struct OaspEmbedder {
    session: OaspSessionHandle,
    model: String,
    dimension: usize,
}

impl OaspEmbedder {
    pub fn new(session: OaspSessionHandle, model: impl Into<String>, dimension: usize) -> Self {
        Self {
            session,
            model: model.into(),
            dimension,
        }
    }

    pub fn from_provider(
        provider: &super::OaspProvider,
        model: impl Into<String>,
        dimension: usize,
    ) -> Self {
        Self::new(provider.session_handle(), model, dimension)
    }

    pub fn model(&self) -> &str {
        &self.model
    }
}

#[async_trait]
impl EmbeddingProvider for OaspEmbedder {
    async fn embed(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
        self.embed_with_priority(texts, EmbeddingPriority::Foreground)
            .await
    }

    async fn embed_with_priority(
        &self,
        texts: &[&str],
        priority: EmbeddingPriority,
    ) -> Result<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let schedule = match priority {
            EmbeddingPriority::Foreground => Schedule {
                class: Some(WorkloadClass::Interactive),
                preemptible: Some(false),
                ..Default::default()
            },
            EmbeddingPriority::Background => Schedule {
                class: Some(WorkloadClass::Background),
                preemptible: Some(true),
                ..Default::default()
            },
        };
        let params = TaskSubmitParams {
            idempotency_key: Some(next_idempotency_key()),
            modality: Some(Modality::Embed),
            model: Some(self.model.clone()),
            delta: Some(json!(texts)),
            schedule: Some(schedule),
            cache: Some(CachePolicy {
                read: Some(false),
                write: Some(false),
                ..Default::default()
            }),
            acl: self.session.default_acl.clone(),
            ..Default::default()
        };
        let ev = match self.session.run_multimodal_task(params).await {
            Ok(ev) => ev,
            Err(OaspError::Rpc(rpc))
                if priority == EmbeddingPriority::Background
                    && rpc.kind() == OaspErrorCode::Other(OASP_CODE_OVERLOADED_SHED) =>
            {
                return Err(EmbedQueueFull {
                    detail: format!("OASP overloaded_shed: {}", rpc.message),
                }
                .into());
            }
            Err(err) => return Err(eyre!("OASP embed failed: {err}")),
        };
        let vectors = extract_embeddings(&ev)?;
        if vectors.len() != texts.len() {
            return Err(eyre!(
                "OASP embed returned {} vectors for {} inputs",
                vectors.len(),
                texts.len()
            ));
        }
        Ok(vectors)
    }

    fn dimension(&self) -> usize {
        self.dimension
    }
}

impl OaspSessionHandle {
    /// Returns `true` when the connected server negotiated `oasp.multimodal.v1`.
    pub async fn supports_multimodal(&self) -> bool {
        let Ok(client) = self.client().await else {
            return false;
        };
        client
            .hello()
            .accepted_profiles
            .iter()
            .any(|p| p == PROFILE_MULTIMODAL_V1)
    }

    /// Return the first advertised model ID for `modality`, if any.
    pub async fn model_for_modality(&self, modality: Modality) -> Option<String> {
        let client = self.client().await.ok()?;
        client
            .hello()
            .models
            .iter()
            .find(|m| m.modality == modality)
            .map(|m| m.id.clone())
    }

    /// Submit a `Modality::Asr` transcription task over the shared OASP socket.
    pub async fn transcribe_audio(
        &self,
        model: Option<&str>,
        audio_bytes: &[u8],
        mime_type: &str,
        language: Option<&str>,
        deadline_ms: Option<u64>,
    ) -> Result<OaspAsrResult> {
        let resolved_model = match model {
            Some(m) => m.to_string(),
            None => self
                .model_for_modality(Modality::Asr)
                .await
                .ok_or_else(|| eyre!("OASP server advertises no ASR model"))?,
        };
        let b64 = base64::engine::general_purpose::STANDARD.encode(audio_bytes);
        let mut item = json!({
            "type": "input_audio",
            "mime_type": mime_type,
            "data": b64,
        });
        if let Some(lang) = language {
            item["language"] = json!(lang);
        }
        let params = TaskSubmitParams {
            idempotency_key: Some(next_idempotency_key()),
            modality: Some(Modality::Asr),
            model: Some(resolved_model),
            delta: Some(Value::Array(vec![item])),
            schedule: Some(interactive_voice_schedule(deadline_ms)),
            cache: Some(CachePolicy {
                read: Some(false),
                write: Some(false),
                ..Default::default()
            }),
            acl: self.default_acl.clone(),
            ..Default::default()
        };
        let ev = self
            .run_multimodal_task(params)
            .await
            .map_err(|e| eyre!("OASP ASR failed: {e}"))?;
        let text = extract_asr_text(&ev);
        Ok(OaspAsrResult {
            text,
            timing: ev.timing,
        })
    }

    /// Submit a `Modality::Tts` speech synthesis task over the shared OASP socket.
    pub async fn synthesize_speech(
        &self,
        model: Option<&str>,
        text: &str,
        voice: Option<&str>,
        format: Option<&str>,
        deadline_ms: Option<u64>,
    ) -> Result<OaspTtsResult> {
        let resolved_model = match model {
            Some(m) => m.to_string(),
            None => self
                .model_for_modality(Modality::Tts)
                .await
                .ok_or_else(|| eyre!("OASP server advertises no TTS model"))?,
        };
        let mut item = json!({
            "type": "input_text",
            "text": text,
        });
        if let Some(v) = voice {
            item["voice"] = json!(v);
        }
        if let Some(f) = format {
            item["format"] = json!(f);
        }
        let params = TaskSubmitParams {
            idempotency_key: Some(next_idempotency_key()),
            modality: Some(Modality::Tts),
            model: Some(resolved_model),
            delta: Some(Value::Array(vec![item])),
            schedule: Some(interactive_voice_schedule(deadline_ms)),
            cache: Some(CachePolicy {
                read: Some(false),
                write: Some(false),
                ..Default::default()
            }),
            acl: self.default_acl.clone(),
            ..Default::default()
        };
        let ev = self
            .run_multimodal_task(params)
            .await
            .map_err(|e| eyre!("OASP TTS failed: {e}"))?;
        let (audio_bytes, out_format) = extract_tts_audio(&ev, format.unwrap_or("wav"))?;
        Ok(OaspTtsResult {
            audio_bytes,
            format: out_format,
            timing: ev.timing,
        })
    }

    pub(super) async fn run_multimodal_task(
        &self,
        params: TaskSubmitParams,
    ) -> std::result::Result<TaskEvent, OaspError> {
        let client = self.client().await?;
        let mut handle = client.task_submit(params).await?;
        if handle.submit.deduplicated {
            let attached = client.task_attach(&handle.submit.task_id, 0).await?;
            handle.events = attached.events;
        }
        let mut guard =
            OaspCancelGuard::new(client, handle.task_id().to_string(), "client_cancelled");
        let terminal = handle.events.wait_terminal().await?;
        guard.disarm();
        match terminal.event_type.as_str() {
            "task.completed" => Ok(terminal),
            "task.deadline_missed" => Err(OaspError::Rpc(oasp_sdk::RpcError {
                code: OaspErrorCode::DeadlineMissed.as_i32(),
                message: terminal
                    .message
                    .unwrap_or_else(|| "OASP multimodal deadline missed".into()),
                data: None,
            })),
            "task.cancelled" => Err(OaspError::Protocol(
                terminal
                    .reason
                    .unwrap_or_else(|| "OASP multimodal task cancelled".into()),
            )),
            _ => Err(OaspError::Rpc(oasp_sdk::RpcError {
                code: terminal.code.unwrap_or(-32000),
                message: terminal
                    .message
                    .or(terminal.reason)
                    .unwrap_or_else(|| "OASP multimodal task failed".into()),
                data: None,
            })),
        }
    }
}

fn interactive_voice_schedule(deadline_ms: Option<u64>) -> Schedule {
    Schedule {
        class: Some(WorkloadClass::Interactive),
        preemptible: Some(false),
        completion_deadline_ms: deadline_ms,
        deadline_policy: deadline_ms.map(|_| DeadlinePolicy::AbortIfMissed),
        ..Default::default()
    }
}

fn parse_f32_vec(val: &Value) -> Option<Vec<f32>> {
    let arr = val.as_array()?;
    let mut out = Vec::with_capacity(arr.len());
    for elem in arr {
        out.push(elem.as_f64()? as f32);
    }
    Some(out)
}

fn extract_embeddings(ev: &TaskEvent) -> Result<Vec<Vec<f32>>> {
    let items = ev
        .output
        .as_ref()
        .ok_or_else(|| eyre!("OASP embed completed with empty output"))?;
    let mut out = Vec::new();
    for item in items {
        if let Some(vec) = item.get("embedding").and_then(parse_f32_vec) {
            out.push(vec);
        } else if let Some(vecs) = item.get("embeddings").and_then(Value::as_array) {
            for v in vecs {
                if let Some(parsed) = parse_f32_vec(v) {
                    out.push(parsed);
                }
            }
        } else if let Some(data) = item.get("data").and_then(Value::as_array) {
            for entry in data {
                if let Some(parsed) = entry.get("embedding").and_then(parse_f32_vec) {
                    out.push(parsed);
                }
            }
        }
    }
    if out.is_empty() {
        return Err(eyre!("OASP embed output contained no embedding vectors"));
    }
    Ok(out)
}

fn extract_asr_text(ev: &TaskEvent) -> String {
    let from_message = ev.completed_text();
    if !from_message.is_empty() {
        return from_message;
    }
    let Some(items) = ev.output.as_ref() else {
        return String::new();
    };
    let mut out = String::new();
    for item in items {
        if let Some(t) = item.get("text").and_then(Value::as_str) {
            out.push_str(t);
        }
    }
    out
}

fn extract_tts_audio(ev: &TaskEvent, default_format: &str) -> Result<(Vec<u8>, String)> {
    let items = ev
        .output
        .as_ref()
        .ok_or_else(|| eyre!("OASP TTS completed with empty output"))?;
    for item in items {
        let b64 = item
            .get("data")
            .and_then(Value::as_str)
            .or_else(|| item.get("audio_base64").and_then(Value::as_str))
            .or_else(|| item.get("audio").and_then(Value::as_str));
        if let Some(encoded) = b64 {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .map_err(|e| eyre!("invalid base64 audio in OASP TTS output: {e}"))?;
            let fmt = item
                .get("format")
                .and_then(Value::as_str)
                .or_else(|| item.get("mime_type").and_then(Value::as_str))
                .unwrap_or(default_format)
                .to_string();
            return Ok((bytes, fmt));
        }
    }
    Err(eyre!("OASP TTS output contained no audio payload"))
}
