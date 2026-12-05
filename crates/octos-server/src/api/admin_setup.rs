//! First-run admin setup endpoints.
//!
//! Exposes the status + rotation handlers that back the dashboard
//! `BootstrapGate` and `SetupRotateToken` page. All routes live under
//! `/api/admin/...` and are gated by the admin auth middleware.

use std::path::PathBuf;
use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};

use super::AppState;
use crate::admin_token_store::AdminTokenRecord;
use crate::setup_state_store::SetupState;
use crate::smtp_secret_store::SmtpSecretStore;

#[derive(Serialize)]
pub struct TokenStatus {
    pub rotated: bool,
}

#[derive(Deserialize)]
pub struct RotateBody {
    pub new_token: String,
}

#[derive(Debug, Serialize)]
pub struct ErrorBody {
    pub code: &'static str,
    pub message: String,
}

/// GET `/api/admin/token/status` — whether the bootstrap token has been
/// rotated into a hashed persistent record.
pub async fn token_status(State(state): State<Arc<AppState>>) -> Json<TokenStatus> {
    Json(TokenStatus {
        rotated: state.admin_token_store.exists(),
    })
}

/// POST `/api/admin/token/rotate` — replace the bootstrap token with a
/// hashed persistent record. Refuses if a record already exists (operator
/// must `octos admin reset-token` to restart).
pub async fn rotate_token(
    identity: Option<axum::Extension<super::router::AuthIdentity>>,
    State(state): State<Arc<AppState>>,
    Json(body): Json<RotateBody>,
) -> Result<StatusCode, (StatusCode, Json<ErrorBody>)> {
    // T-0937: audit the rotation attempt either way — never the token value.
    let audit = |after: serde_json::Value| {
        super::admin_audit::record_admin_action(
            &state,
            identity.as_ref().map(|identity| &identity.0),
            "admin.token.rotate",
            "admin-token",
            None,
            Some(after),
        )
    };
    if let Err(rejection) = validate_token_strength(&body.new_token) {
        let _ = audit(serde_json::json!({ "refused": true, "reason": rejection.1.code }));
        return Err(rejection);
    }
    if state.admin_token_store.exists() {
        let _ = audit(serde_json::json!({ "refused": true, "reason": "already_rotated" }));
        return Err((
            StatusCode::CONFLICT,
            Json(ErrorBody {
                code: "already_rotated",
                message:
                    "admin token has already been rotated; use `octos admin reset-token` to start over"
                        .into(),
            }),
        ));
    }
    // alan0x (T-0937 rework): the audit INTENT must be durable before the
    // irreversible save — a failed intent refuses the rotation; a failed
    // save records the abort; a failed completion still leaves the intent.
    let identity_ref = identity.as_ref().map(|identity| &identity.0);
    super::admin_audit::record_admin_intent(
        &state,
        identity_ref,
        "admin.token.rotate",
        "admin-token",
        None,
    )
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorBody {
                code: "admin_audit_failed",
                message: e.to_string(),
            }),
        )
    })?;
    let record = AdminTokenRecord::from_plaintext(&body.new_token);
    if let Err(e) = state.admin_token_store.save(&record) {
        tracing::error!(error = ?e, "failed to persist rotated admin token");
        super::admin_audit::record_admin_abort(
            &state,
            identity_ref,
            "admin.token.rotate",
            "admin-token",
            "save_failed",
        );
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorBody {
                code: "save_failed",
                message: e.to_string(),
            }),
        ));
    }
    super::admin_audit::record_admin_outcome(
        &state,
        identity_ref,
        "admin.token.rotate",
        "admin-token",
        serde_json::json!({ "rotated": true }),
    );
    tracing::info!("admin token rotated via dashboard");
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct StepBody {
    pub step: u32,
}

/// GET `/api/admin/setup/state` — current wizard state (completion, skip,
/// last step reached). Returns a default (all-empty) state when no file
/// exists yet.
pub async fn get_setup_state(
    State(state): State<Arc<AppState>>,
) -> Result<Json<SetupState>, (StatusCode, Json<ErrorBody>)> {
    state.setup_state_store.load().map(Json).map_err(|e| {
        tracing::error!(error = ?e, "failed to load setup state");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorBody {
                code: "load_failed",
                message: e.to_string(),
            }),
        )
    })
}

/// POST `/api/admin/setup/step` — record the furthest wizard step reached.
/// Rejects `step > 4` with `invalid_step`.
pub async fn post_setup_step(
    State(state): State<Arc<AppState>>,
    Json(body): Json<StepBody>,
) -> Result<StatusCode, (StatusCode, Json<ErrorBody>)> {
    if body.step > 4 {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ErrorBody {
                code: "invalid_step",
                message: "step must be between 0 and 4 inclusive".into(),
            }),
        ));
    }
    state
        .setup_state_store
        .update_last_step(body.step)
        .map_err(|e| {
            tracing::error!(error = ?e, "failed to persist setup step");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorBody {
                    code: "save_failed",
                    message: e.to_string(),
                }),
            )
        })?;
    Ok(StatusCode::NO_CONTENT)
}

/// POST `/api/admin/setup/complete` — mark the wizard as completed.
pub async fn post_setup_complete(
    State(state): State<Arc<AppState>>,
) -> Result<StatusCode, (StatusCode, Json<ErrorBody>)> {
    state.setup_state_store.mark_complete().map_err(|e| {
        tracing::error!(error = ?e, "failed to mark setup complete");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorBody {
                code: "save_failed",
                message: e.to_string(),
            }),
        )
    })?;
    Ok(StatusCode::NO_CONTENT)
}

/// POST `/api/admin/setup/skip` — mark the wizard as skipped.
pub async fn post_setup_skip(
    State(state): State<Arc<AppState>>,
) -> Result<StatusCode, (StatusCode, Json<ErrorBody>)> {
    state.setup_state_store.mark_skipped().map_err(|e| {
        tracing::error!(error = ?e, "failed to mark setup skipped");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorBody {
                code: "save_failed",
                message: e.to_string(),
            }),
        )
    })?;
    Ok(StatusCode::NO_CONTENT)
}

/// Minimum length for a freshly-rotated admin token.
///
/// We deliberately accept passphrases as short as 8 characters here because
/// the dashboard's setup flow lets operators type their own password. The
/// previous 32-char + multi-class floor was tuned for a now-removed
/// auto-generated random secret; forcing operators to type 32 characters of
/// gibberish hurt usability without buying much real security (the
/// admin-token store hashes the value with Argon2id, and the dashboard is
/// only reachable behind the operator's session/network gate). If your
/// deployment needs a stricter policy, run the dashboard behind an
/// authenticating proxy or rotate via the `octos admin reset-token` CLI.
const MIN_ROTATED_TOKEN_LEN: usize = 8;

fn validate_token_strength(t: &str) -> Result<(), (StatusCode, Json<ErrorBody>)> {
    // The login form trims the token before sending it, so accepting a
    // token with leading/trailing whitespace would lock the operator out on
    // their next login (server hashes the raw value, login submits the
    // trimmed one). Reject the mismatch outright with a clear error.
    if t.trim().len() != t.len() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ErrorBody {
                code: "weak_token",
                message: "token must not have leading or trailing whitespace".into(),
            }),
        ));
    }
    if t.len() < MIN_ROTATED_TOKEN_LEN {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ErrorBody {
                code: "weak_token",
                message: format!("token must be at least {MIN_ROTATED_TOKEN_LEN} characters"),
            }),
        ));
    }
    Ok(())
}

// ------------------------- SMTP configuration ----------------------------

#[derive(Debug, Serialize)]
pub struct SmtpSettings {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub from_address: String,
    /// Whether `smtp_secret.json` currently holds a password. The password
    /// itself is never returned by the API.
    pub password_configured: bool,
    /// Sibling of `dashboard_auth.smtp` in `config.json`. Surfaced here so
    /// the wizard's SMTP step can present the toggle alongside the SMTP
    /// fields (matches the cloud-host-deploy.sh interactive prompts).
    pub allow_self_registration: bool,
}

#[derive(Debug, Deserialize)]
pub struct SmtpSettingsBody {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub from_address: String,
    /// Optional — when `Some` and non-empty, overwrites `smtp_secret.json`.
    #[serde(default)]
    pub password: Option<String>,
    /// Optional — when present, also writes `dashboard_auth.allow_self_registration`
    /// in `config.json` and hot-reloads the in-memory `AuthManager` flag.
    /// Omitted callers leave the existing value alone.
    #[serde(default)]
    pub allow_self_registration: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct SmtpTestBody {
    pub to: String,
}

#[derive(Debug, Serialize)]
pub struct SmtpTestResult {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Derive the data directory from the admin-token store, which always lives
/// at `{data_dir}/admin_token.json`.
fn data_dir_from_state(state: &AppState) -> Option<PathBuf> {
    state
        .admin_token_store
        .path()
        .parent()
        .map(|p| p.to_path_buf())
}

fn require_config_path(state: &AppState) -> Result<PathBuf, (StatusCode, Json<ErrorBody>)> {
    match &state.config_path {
        Some(p) => Ok(p.clone()),
        None => {
            // Confirm the server has a resolvable data dir (else it cannot
            // safely write anything) before computing the config target.
            data_dir_from_state(state).ok_or((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorBody {
                    code: "no_data_dir",
                    message: "server has no resolvable data directory".into(),
                }),
            ))?;
            // Resolve the canonical config_home (NOT data_dir) so admin writes
            // land where the resolver READS config. The daemon carries its
            // OCTOS_HOME / OCTOS_CONFIG_DIR in the environment, so resolving
            // with no override reproduces serve's own config_home: XDG for a
            // default install, the state dir for an explicit OCTOS_HOME, the
            // tenant dir for OCTOS_CONFIG_DIR. This closes the leak where the
            // old `data_dir/config.json` fallback could write the host's
            // `~/.octos/config.json` under an OCTOS_CONFIG_DIR tenant.
            let ctx = crate::config_context::resolve_config_context(None);
            Ok(ctx.config_home.join("config.json"))
        }
    }
}

struct SmtpFromConfig {
    host: String,
    port: u16,
    username: String,
    from_address: String,
    allow_self_registration: bool,
}

fn read_smtp_from_config(
    state: &AppState,
) -> Result<SmtpFromConfig, (StatusCode, Json<ErrorBody>)> {
    let path = require_config_path(state)?;
    let body = match std::fs::read_to_string(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(SmtpFromConfig {
                host: String::new(),
                port: 465,
                username: String::new(),
                from_address: String::new(),
                allow_self_registration: false,
            });
        }
        Err(e) => {
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorBody {
                    code: "read_failed",
                    message: e.to_string(),
                }),
            ));
        }
    };
    let value: serde_json::Value = serde_json::from_str(&body).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorBody {
                code: "parse_failed",
                message: e.to_string(),
            }),
        )
    })?;
    let dashboard_auth = value
        .get("dashboard_auth")
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));
    let smtp = dashboard_auth
        .get("smtp")
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));
    let host = smtp
        .get("host")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let port = smtp.get("port").and_then(|v| v.as_u64()).unwrap_or(465) as u16;
    let username = smtp
        .get("username")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let from_address = smtp
        .get("from_address")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let allow_self_registration = dashboard_auth
        .get("allow_self_registration")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    Ok(SmtpFromConfig {
        host,
        port,
        username,
        from_address,
        allow_self_registration,
    })
}

/// GET `/api/admin/smtp` — current SMTP settings plus whether the password
/// file is populated. The password itself is never returned.
pub async fn get_smtp(
    State(state): State<Arc<AppState>>,
) -> Result<Json<SmtpSettings>, (StatusCode, Json<ErrorBody>)> {
    let cfg = read_smtp_from_config(&state)?;
    let password_configured = data_dir_from_state(&state)
        .map(|dir| SmtpSecretStore::new(&dir).exists())
        .unwrap_or(false);
    Ok(Json(SmtpSettings {
        host: cfg.host,
        port: cfg.port,
        username: cfg.username,
        from_address: cfg.from_address,
        password_configured,
        allow_self_registration: cfg.allow_self_registration,
    }))
}

fn validate_smtp_body(body: &SmtpSettingsBody) -> Result<(), (StatusCode, Json<ErrorBody>)> {
    if body.host.trim().is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ErrorBody {
                code: "invalid_host",
                message: "host must not be empty".into(),
            }),
        ));
    }
    if body.port == 0 {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ErrorBody {
                code: "invalid_port",
                message: "port must be greater than 0".into(),
            }),
        ));
    }
    if !body.from_address.contains('@') {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ErrorBody {
                code: "invalid_from_address",
                message: "from_address must contain '@'".into(),
            }),
        ));
    }
    Ok(())
}

/// POST `/api/admin/smtp` — persist the SMTP block into `config.json` and,
/// optionally, a fresh password into `smtp_secret.json`. Returns 204.
pub async fn post_smtp(
    identity: Option<axum::Extension<super::router::AuthIdentity>>,
    State(state): State<Arc<AppState>>,
    Json(body): Json<SmtpSettingsBody>,
) -> Result<StatusCode, (StatusCode, Json<ErrorBody>)> {
    // T-0937: redacted summary only — host/port/from/flags, never secrets.
    let summary = |refused: Option<&str>| {
        let mut value = serde_json::json!({
            "host": body.host,
            "port": body.port,
            "username": body.username,
            "from_address": body.from_address,
            "password_set": body.password.as_ref().is_some_and(|pw| !pw.is_empty()),
            "allow_self_registration": body.allow_self_registration,
        });
        if let Some(reason) = refused {
            value["refused"] = serde_json::json!(true);
            value["reason"] = serde_json::json!(reason);
        }
        value
    };
    let audit = |after: serde_json::Value| {
        super::admin_audit::record_admin_action(
            &state,
            identity.as_ref().map(|identity| &identity.0),
            "admin.smtp.update",
            "smtp",
            None,
            Some(after),
        )
    };
    if let Err(rejection) = validate_smtp_body(&body) {
        let reason = rejection.1.code;
        let _ = audit(summary(Some(reason)));
        return Err(rejection);
    }

    // alan0x (T-0937 rework): intent durable before any write.
    let identity_ref = identity.as_ref().map(|identity| &identity.0);
    super::admin_audit::record_admin_intent(
        &state,
        identity_ref,
        "admin.smtp.update",
        "smtp",
        None,
    )
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorBody {
                code: "admin_audit_failed",
                message: e.to_string(),
            }),
        )
    })?;

    if let Some(ref pw) = body.password {
        if !pw.is_empty() {
            let data_dir = data_dir_from_state(&state).ok_or((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorBody {
                    code: "no_data_dir",
                    message: "server has no resolvable data directory".into(),
                }),
            ))?;
            if let Err(e) = SmtpSecretStore::new(&data_dir).save(pw) {
                super::admin_audit::record_admin_abort(
                    &state,
                    identity_ref,
                    "admin.smtp.update",
                    "smtp",
                    "password_save_failed",
                );
                return Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(ErrorBody {
                        code: "save_failed",
                        message: e.to_string(),
                    }),
                ));
            }
        }
    }

    let path = require_config_path(&state)?;
    let config_write = crate::config::write_mutation(&path, |value| {
        let obj = value
            .as_object_mut()
            .ok_or_else(|| eyre::eyre!("config.json root is not a JSON object"))?;
        let auth = obj
            .entry("dashboard_auth".to_string())
            .or_insert_with(|| serde_json::json!({}));
        let auth_obj = auth
            .as_object_mut()
            .ok_or_else(|| eyre::eyre!("dashboard_auth is not an object"))?;
        let smtp = auth_obj
            .entry("smtp".to_string())
            .or_insert_with(|| serde_json::json!({}));
        let smtp_obj = smtp
            .as_object_mut()
            .ok_or_else(|| eyre::eyre!("dashboard_auth.smtp is not an object"))?;
        smtp_obj.insert("host".into(), serde_json::json!(body.host));
        smtp_obj.insert("port".into(), serde_json::json!(body.port));
        smtp_obj.insert("username".into(), serde_json::json!(body.username));
        smtp_obj.insert("from_address".into(), serde_json::json!(body.from_address));
        // Backfill `password_env` when it is missing so lettre can still find
        // a fallback env var if `smtp_secret.json` is ever removed.
        smtp_obj
            .entry("password_env".to_string())
            .or_insert_with(|| serde_json::json!("SMTP_PASSWORD"));
        // Optionally update the sibling allow_self_registration field. Only
        // written when the caller explicitly supplied a value, so legacy
        // callers that omit the field keep the existing setting.
        if let Some(allow) = body.allow_self_registration {
            auth_obj.insert("allow_self_registration".into(), serde_json::json!(allow));
        }
        Ok(())
    });
    if let Err(e) = config_write {
        super::admin_audit::record_admin_abort(
            &state,
            identity_ref,
            "admin.smtp.update",
            "smtp",
            "config_save_failed",
        );
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorBody {
                code: "save_failed",
                message: e.to_string(),
            }),
        ));
    }

    // Refresh the in-memory SMTP config so the test endpoint and subsequent OTP
    // sends pick up the new values without a server restart.
    if let Some(ref auth_mgr) = state.auth_manager {
        auth_mgr
            .set_smtp_config(Some(crate::otp::SmtpConfig {
                host: body.host.clone(),
                port: body.port,
                username: body.username.clone(),
                password_env: "SMTP_PASSWORD".to_string(),
                from_address: body.from_address.clone(),
            }))
            .await;
        if let Some(allow) = body.allow_self_registration {
            auth_mgr.set_allow_self_registration(allow);
        }
    }

    super::admin_audit::record_admin_outcome(
        &state,
        identity_ref,
        "admin.smtp.update",
        "smtp",
        summary(None),
    );
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize)]
pub struct EmailTokenBody {
    pub to: String,
    pub token: String,
}

#[derive(Debug, Serialize)]
pub struct EmailTokenResult {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// POST `/api/admin/token/email` — email the freshly rotated admin token to
/// the given address. Requires SMTP to already be configured (typically by
/// the CLI installer before the dashboard came up).
pub async fn post_token_email(
    State(state): State<Arc<AppState>>,
    Json(body): Json<EmailTokenBody>,
) -> Json<EmailTokenResult> {
    if !body.to.contains('@') {
        return Json(EmailTokenResult {
            ok: false,
            message: None,
            error: Some("recipient address must contain '@'".into()),
        });
    }
    if body.token.trim().is_empty() {
        return Json(EmailTokenResult {
            ok: false,
            message: None,
            error: Some("token must not be empty".into()),
        });
    }
    let Some(ref auth_mgr) = state.auth_manager else {
        return Json(EmailTokenResult {
            ok: false,
            message: None,
            error: Some("SMTP is not configured on the server".into()),
        });
    };
    let escaped = html_escape(&body.token);
    let html = format!(
        "<p>Your new octos admin token:</p>\
         <pre style=\"font-family:monospace;font-size:14px;padding:12px;background:#f4f4f4;border-radius:6px;word-break:break-all\">{}</pre>\
         <p style=\"color:#666;font-size:12px\">Save this somewhere safe — it won't be shown in the dashboard again.</p>",
        escaped
    );
    match auth_mgr
        .send_html_email(&body.to, "Your octos admin token", &html)
        .await
    {
        Ok(true) => Json(EmailTokenResult {
            ok: true,
            message: Some(format!("token emailed to {}", body.to)),
            error: None,
        }),
        Ok(false) => Json(EmailTokenResult {
            ok: false,
            message: None,
            error: Some("SMTP is not configured on the server".into()),
        }),
        Err(e) => Json(EmailTokenResult {
            ok: false,
            message: None,
            error: Some(e.to_string()),
        }),
    }
}

fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

/// POST `/api/admin/smtp/test` — send a diagnostic email to the caller.
pub async fn post_smtp_test(
    State(state): State<Arc<AppState>>,
    Json(body): Json<SmtpTestBody>,
) -> Json<SmtpTestResult> {
    if !body.to.contains('@') {
        return Json(SmtpTestResult {
            ok: false,
            message: None,
            error: Some("recipient address must contain '@'".into()),
        });
    }
    let Some(ref auth_mgr) = state.auth_manager else {
        return Json(SmtpTestResult {
            ok: false,
            message: None,
            error: Some(
                "SMTP is not configured on the server (no dashboard_auth.smtp block)".into(),
            ),
        });
    };
    match auth_mgr
        .send_html_email(
            &body.to,
            "octos SMTP test",
            "<p>Your octos SMTP settings are working.</p>",
        )
        .await
    {
        Ok(true) => Json(SmtpTestResult {
            ok: true,
            message: Some(format!("test email sent to {}", body.to)),
            error: None,
        }),
        Ok(false) => Json(SmtpTestResult {
            ok: false,
            message: None,
            error: Some("SMTP not configured on the server".into()),
        }),
        Err(e) => Json(SmtpTestResult {
            ok: false,
            message: None,
            error: Some(e.to_string()),
        }),
    }
}

// ------------------------- Deployment mode -------------------------------

#[derive(Debug, Serialize, Deserialize)]
pub struct DeploymentModeBody {
    pub mode: String,
    /// True when the `mode` field is explicitly present in `config.json`.
    /// False when the value is the implicit default (file or field absent).
    /// The wizard uses this to distinguish first-run nudges from a deliberate
    /// user choice it must not silently overwrite.
    #[serde(default, skip_serializing_if = "is_false")]
    pub explicit: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Serialize)]
pub struct DeploymentModeDetection {
    pub detected: String,
}

fn valid_mode(m: &str) -> bool {
    matches!(m, "local" | "tenant" | "cloud")
}

/// GET `/api/admin/deployment-mode` — read the current mode from `config.json`.
pub async fn get_deployment_mode(
    State(state): State<Arc<AppState>>,
) -> Result<Json<DeploymentModeBody>, (StatusCode, Json<ErrorBody>)> {
    let path = require_config_path(&state)?;
    let (mode, explicit) = if path.exists() {
        let body = std::fs::read_to_string(&path).map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorBody {
                    code: "read_failed",
                    message: e.to_string(),
                }),
            )
        })?;
        let value: serde_json::Value = serde_json::from_str(&body).map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorBody {
                    code: "parse_failed",
                    message: e.to_string(),
                }),
            )
        })?;
        match value.get("mode").and_then(|v| v.as_str()) {
            Some(m) => (m.to_string(), true),
            None => ("local".to_string(), false),
        }
    } else {
        ("local".to_string(), false)
    };
    Ok(Json(DeploymentModeBody { mode, explicit }))
}

/// POST `/api/admin/deployment-mode` — persist the mode into `config.json`.
pub async fn post_deployment_mode(
    State(state): State<Arc<AppState>>,
    Json(body): Json<DeploymentModeBody>,
) -> Result<StatusCode, (StatusCode, Json<ErrorBody>)> {
    if !valid_mode(&body.mode) {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ErrorBody {
                code: "invalid_mode",
                message: "mode must be one of: local, tenant, cloud".into(),
            }),
        ));
    }
    let path = require_config_path(&state)?;
    let mode = body.mode.clone();
    crate::config::write_mutation(&path, move |value| {
        let obj = value
            .as_object_mut()
            .ok_or_else(|| eyre::eyre!("config.json root is not a JSON object"))?;
        obj.insert("mode".into(), serde_json::json!(mode));
        Ok(())
    })
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorBody {
                code: "save_failed",
                message: e.to_string(),
            }),
        )
    })?;
    Ok(StatusCode::NO_CONTENT)
}

/// GET `/api/admin/deployment-mode/detect` — heuristic detection.
///
/// Source-of-truth precedence (highest first):
///   1. AppState.tunnel_domain — populated from config.json's tunnel_domain
///      field at startup. Set by cloud-host-deploy.sh when the host is
///      provisioned as a relay. Authoritative when present.
///   2. TUNNEL_DOMAIN env var — legacy signal kept for compatibility with
///      older installs that exported it instead of writing to config.json.
///   3. <data_dir>/frpc.toml — present means this host is a tenant
///      tunneling out to a relay.
///   4. Fallback: local.
pub async fn get_deployment_mode_detect(
    State(state): State<Arc<AppState>>,
) -> Json<DeploymentModeDetection> {
    let detected = if state
        .tunnel_domain
        .as_deref()
        .map(|d| !d.is_empty())
        .unwrap_or(false)
        || std::env::var("TUNNEL_DOMAIN").is_ok()
    {
        "cloud"
    } else {
        let frpc_exists = data_dir_from_state(&state)
            .map(|dir| dir.join("frpc.toml").exists())
            .unwrap_or(false);
        if frpc_exists { "tenant" } else { "local" }
    };
    Json(DeploymentModeDetection {
        detected: detected.into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(dir: &std::path::Path) -> Arc<AppState> {
        let mut state = AppState::empty_for_tests();
        state.admin_audit_store = Some(Arc::new(
            octos_store::admin_audit_store::AdminAuditStore::open(dir).unwrap(),
        ));
        Arc::new(state)
    }

    fn audit_phases(state: &AppState) -> Vec<String> {
        state
            .admin_audit_store
            .as_ref()
            .unwrap()
            .list(octos_store::admin_audit_store::AdminAuditQuery::default())
            .unwrap()
            .entries
            .iter()
            .filter_map(|e| {
                e.after_summary
                    .as_ref()?
                    .get("phase")?
                    .as_str()
                    .map(str::to_owned)
            })
            .collect()
    }

    /// alan0x (T-0937 rework): the two-phase audit is restart-durable; a
    /// failed token save leaves an intent+abort pair and NO rotated token.
    #[tokio::test]
    async fn rotate_audit_intent_outcome_durable_and_save_failure_aborts_accountably() {
        let temp = tempfile::tempdir().unwrap();
        let state = state(temp.path());
        let rotate = |state: &Arc<AppState>| {
            rotate_token(
                None,
                State(state.clone()),
                Json(RotateBody {
                    new_token: "new-secret-token-123".into(),
                }),
            )
        };

        // alan0x: platform-independent failure fixture — a regular file at
        // the would-be record directory. The save's create_dir_all fails,
        // the record path itself never exists (`exists()` stays false), and
        // this also fails as root (no permission bits involved).
        let record_dir = state
            .admin_token_store
            .path()
            .parent()
            .unwrap()
            .to_path_buf();
        let _ = std::fs::remove_dir_all(&record_dir);
        std::fs::write(&record_dir, b"blocked").unwrap();
        let err = rotate(&state).await.unwrap_err();
        assert_eq!(err.0, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(!state.admin_token_store.exists(), "no token may persist");
        let mut phases = audit_phases(&state);
        phases.sort();
        assert_eq!(phases, ["aborted", "intent"], "abort is accountable");

        // Unblock: the retry succeeds; redb commits are durable at commit
        // time, so the same handle reads what a restart would see.
        std::fs::remove_file(&record_dir).unwrap();
        rotate(&state).await.unwrap();
        assert!(state.admin_token_store.exists());
        let mut phases = audit_phases(&state);
        phases.sort();
        assert_eq!(phases, ["aborted", "completed", "intent", "intent"]);
    }
}
