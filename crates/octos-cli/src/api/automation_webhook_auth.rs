use std::sync::Arc;

use axum::{
    Json,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::Sha256;

use super::{AppState, cron_panel, folder_jobs};

pub(super) const MAX_BYTES: usize = 16_384;
const WINDOW_SECONDS: u64 = 300;
const MIN_INTERVAL_MS: i64 = 10_000;

pub(super) fn valid_key_env(alias: &str) -> bool {
    !alias.is_empty()
        && alias.len() <= 48
        && alias
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
}

pub(super) async fn receive(
    State(state): State<Arc<AppState>>,
    Path((profile, job)): Path<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<(StatusCode, Json<Value>), StatusCode> {
    if state.host_managed.is_some()
        || !job.starts_with("webhook-")
        || crate::profiles::validate_profile_id(&profile).is_err()
    {
        return Err(StatusCode::NOT_FOUND);
    }
    let header = |name| headers.get(name).and_then(|value| value.to_str().ok());
    let event_id = header("x-octos-event-id")
        .filter(|id| {
            !id.is_empty()
                && id.len() <= 96
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_-.".contains(&byte))
        })
        .ok_or(StatusCode::UNAUTHORIZED)?
        .to_owned();
    let time = header("x-octos-event-time")
        .and_then(|value| value.parse::<i64>().ok())
        .filter(|time| chrono::Utc::now().timestamp().abs_diff(*time) <= WINDOW_SECONDS)
        .ok_or(StatusCode::UNAUTHORIZED)?;
    let signature = header("x-octos-signature")
        .filter(|value| value.len() == 43)
        .and_then(|value| URL_SAFE_NO_PAD.decode(value).ok())
        .ok_or(StatusCode::UNAUTHORIZED)?;
    let data = super::handlers::resolve_profile_data_dir_by_id(&state, &profile)
        .map_err(|_| StatusCode::UNAUTHORIZED)?;
    let service =
        cron_panel::live_cron_service(&state, &profile).ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let result = folder_jobs::webhooks(data, move |store| {
        let payload = serde_json::from_slice::<Value>(&body);
        let event = store.webhook(
            &job,
            &profile,
            event_id.clone(),
            &payload.as_ref().unwrap_or(&Value::Null),
            |alias| {
                let namespace = profile.to_ascii_uppercase().replace('-', "_");
                let Ok(key) = std::env::var(format!("OCTOS_WEBHOOK_KEY_{namespace}__{alias}"))
                else {
                    return false;
                };
                if key.len() < 32 {
                    return false;
                }
                let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(key.as_bytes()) else {
                    return false;
                };
                mac.update(
                    format!("POST\n/webhook/automation/{profile}/{job}\n{time}\n{event_id}\n")
                        .as_bytes(),
                );
                mac.update(&body);
                mac.verify_slice(&signature).is_ok()
            },
        );
        let Some(event) = event else {
            return Ok(Err(StatusCode::UNAUTHORIZED));
        };
        if payload.is_err() {
            return Ok(Err(StatusCode::BAD_REQUEST));
        }
        let admission = service
            .run_event(event, MIN_INTERVAL_MS)
            .map_err(|_| cron_panel::CronApplicationError::CronStoreIo)?;
        Ok(admission.ok_or(StatusCode::TOO_MANY_REQUESTS))
    })
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)??;
    Ok((StatusCode::ACCEPTED, Json(json!({"run_id":result}))))
}
