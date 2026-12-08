//! OUP handlers for session browser human handoff and private sign-in (`UPCR-2026-R4F92D6A1`).
use super::super::*;
use super::{Target, denied, wire_state};
use octos_agent::tools::browser::{
    handoff::{BrowserInputEvent, HandoffError},
    managed::{BrowserUpdate, SessionBrowser},
    view::{BrowserViewConfig, FrameViewport},
};
use octos_ui_protocol::ui_protocol::rpc_error_codes;

pub(in super::super) const FEATURE: &str = "session.browser_handoff.v1";
pub(super) const METHODS: &[&str] = &[
    "session/browser/control/take",
    "session/browser/control/heartbeat",
    "session/browser/control/return",
    "session/browser/control/resume",
    "session/browser/input",
    "session/browser/login/set",
    "session/browser/forget",
];

pub(in super::super) fn advertise(caps: &mut UiProtocolCapabilities) {
    if !caps.supported_features.iter().any(|f| f == FEATURE) {
        caps.supported_features.push(FEATURE.into());
    }
    for m in METHODS {
        if !caps.supported_methods.iter().any(|x| x == m) {
            caps.supported_methods.push((*m).to_owned());
        }
    }
}

pub(super) fn owner_subject(identity: &AuthIdentity) -> String {
    match identity {
        AuthIdentity::Admin => "solo:admin".to_owned(),
        AuthIdentity::User { id, .. } => format!("user:{id}"),
    }
}

pub(super) fn controller_label(identity: &AuthIdentity, conn_id: u64) -> String {
    match identity {
        AuthIdentity::Admin => format!("owner#{conn_id}"),
        AuthIdentity::User { id, .. } => format!("{id}#{conn_id}"),
    }
}

pub(super) fn wire_control(
    browser: Option<&SessionBrowser>,
    update: &BrowserUpdate,
    cfg: Option<&BrowserViewConfig>,
    conn_id: u64,
    can_control: bool,
) -> Value {
    let available =
        can_control && cfg.is_some_and(|c| c.enabled && c.handoff_enabled) && browser.is_some();
    let is_self = update.control.controller_conn == Some(conn_id);
    let remember_login_available =
        can_control && browser.is_some_and(SessionBrowser::remember_login_available);
    json!({
        "available": available,
        "mode": update.control.mode,
        "controller_id": update.control.controller_id,
        "is_self": is_self,
        "lease_expires_at": update.control.lease_expires_at,
        "private": update.control.private,
        "resume_requires_origin_confirm": update.control.resume_requires_origin_confirm,
        "remember_login_available": remember_login_available,
        "remember_login": update.control.remember_login,
        "remember_login_expires_at": update.control.remember_login_expires_at,
        "control_lease_seconds": cfg.map_or(60, |c| c.control_lease_seconds),
        "remembered_login_ttl_days": cfg.map_or(7, |c| c.remembered_login_ttl_days),
    })
}

fn conflict(kind: &str, msg: &str) -> RpcError {
    RpcError::new(rpc_error_codes::RESOURCE_CONFLICT, msg).with_data(json!({ "kind": kind }))
}

fn map_err(err: HandoffError) -> RpcError {
    match err {
        HandoffError::Disabled => conflict("handoff_disabled", "Browser handoff is disabled"),
        HandoffError::NotRunning => conflict(
            "browser_not_running",
            "No browser is running in this session",
        ),
        HandoffError::ControlHeld => {
            conflict("control_held", "Another client holds browser control")
        }
        HandoffError::ControlNotHeld => {
            conflict("control_not_held", "Browser control lease is not held")
        }
        HandoffError::StaleFrame => {
            conflict("stale_frame", "Input targets an outdated browser frame")
        }
        HandoffError::OriginMismatch { current_origin } => RpcError::new(
            rpc_error_codes::RESOURCE_CONFLICT,
            "Displayed origin does not match current page",
        )
        .with_data(json!({
            "kind": "origin_mismatch",
            "current_origin": current_origin,
        })),
        HandoffError::RememberLoginUnavailable => conflict(
            "remember_login_unavailable",
            "Persistent login storage is unavailable on this server",
        ),
        HandoffError::InvalidInput(m) => RpcError::invalid_params(m),
        HandoffError::Internal(m) => RpcError::new(-32004, m),
    }
}

fn audit(actor: &str, session_ref: &str, action: &str, origin: Option<&str>, outcome: &str) {
    tracing::info!(
        target: "octos.browser.audit",
        actor = actor,
        session_ref = session_ref,
        action = action,
        origin = origin.unwrap_or(""),
        outcome = outcome,
        "session browser handoff"
    );
}

fn req_str<'a>(params: &'a Value, key: &str) -> Result<&'a str, RpcError> {
    params
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RpcError::invalid_params(format!("Missing {key}")))
}

fn req_u64(params: &Value, key: &str) -> Result<u64, RpcError> {
    params
        .get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| RpcError::invalid_params(format!("Missing {key}")))
}

pub(super) async fn dispatch(
    method: &str,
    params: &Value,
    reference: &str,
    target: Target,
    conn_id: u64,
    effects_enabled: bool,
    agent_input_enabled: bool,
    held: &mut Vec<std::sync::Weak<SessionBrowser>>,
) -> Result<Value, RpcError> {
    let browser = target.browser.map_err(|reason| {
        if reason == "not_permitted" {
            return denied();
        }
        conflict(reason, "Session browser unavailable")
    })?;
    let cfg = target.config.as_ref();
    let actor = controller_label(&target.identity, conn_id);
    let subject = owner_subject(&target.identity);
    let build_state = |upd: &BrowserUpdate| {
        wire_state(
            reference,
            upd,
            &target.limits,
            Some(&browser),
            cfg,
            super::WireFlags {
                handoff: true,
                can_control: target.team_can_write,
                effects: effects_enabled,
                agent_input: agent_input_enabled,
            },
            conn_id,
        )
    };

    match method {
        "session/browser/control/take" => {
            let private = params
                .get("private")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let confirmed_origin = params.get("confirmed_origin").and_then(Value::as_str);
            let action = if private {
                "private_enter"
            } else {
                "control_take"
            };
            match browser
                .take_control(conn_id, actor.clone(), private, confirmed_origin)
                .await
            {
                Ok(upd) => {
                    held.retain(|w| w.strong_count() > 0);
                    if !held.iter().any(|w| {
                        w.upgrade()
                            .is_some_and(|existing| Arc::ptr_eq(&existing, &browser))
                    }) {
                        held.push(Arc::downgrade(&browser));
                    }
                    audit(&actor, reference, action, upd.origin.as_deref(), "ok");
                    Ok(json!({
                        "lease_id": upd.control.lease_id,
                        "controller_id": upd.control.controller_id,
                        "expires_at": upd.control.lease_expires_at,
                        "state": build_state(&upd),
                    }))
                }
                Err(e) => {
                    audit(&actor, reference, action, None, "refused");
                    Err(map_err(e))
                }
            }
        }
        "session/browser/control/heartbeat" => {
            let lease_id = req_str(params, "lease_id")?;
            let expires_at = browser
                .heartbeat_control(conn_id, lease_id)
                .await
                .map_err(map_err)?;
            Ok(json!({ "lease_id": lease_id, "expires_at": expires_at }))
        }
        "session/browser/control/return" => {
            let lease_id = req_str(params, "lease_id")?;
            let resume = params
                .get("resume")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let confirmed_origin = params.get("confirmed_origin").and_then(Value::as_str);
            match browser
                .return_control(conn_id, lease_id, resume, confirmed_origin)
                .await
            {
                Ok(upd) => {
                    held.retain(|w| {
                        w.upgrade()
                            .is_some_and(|existing| !Arc::ptr_eq(&existing, &browser))
                    });
                    audit(
                        &actor,
                        reference,
                        "control_return",
                        upd.origin.as_deref(),
                        "ok",
                    );
                    Ok(json!({ "returned": true, "state": build_state(&upd) }))
                }
                Err(e) => {
                    audit(&actor, reference, "control_return", None, "refused");
                    Err(map_err(e))
                }
            }
        }
        "session/browser/control/resume" => {
            let confirmed_origin = params.get("confirmed_origin").and_then(Value::as_str);
            match browser.resume_control(confirmed_origin).await {
                Ok(upd) => {
                    audit(
                        &actor,
                        reference,
                        "control_resume",
                        upd.origin.as_deref(),
                        "ok",
                    );
                    Ok(json!({ "state": build_state(&upd) }))
                }
                Err(e) => {
                    audit(&actor, reference, "control_resume", None, "refused");
                    Err(map_err(e))
                }
            }
        }
        "session/browser/input" => {
            // Never log input parameters, text, keystrokes, or pointer targets.
            let lease_id = req_str(params, "lease_id")?;
            let browser_gen = req_u64(params, "browser_generation")?;
            let page_gen = req_u64(params, "page_generation")?;
            let vp_val = params
                .get("viewport")
                .ok_or_else(|| RpcError::invalid_params("Missing viewport"))?;
            let viewport = FrameViewport {
                width: req_u64(vp_val, "width")? as u32,
                height: req_u64(vp_val, "height")? as u32,
            };
            let event_val = params
                .get("event")
                .ok_or_else(|| RpcError::invalid_params("Missing event"))?;
            let event: BrowserInputEvent = serde_json::from_value(event_val.clone())
                .map_err(|_| RpcError::invalid_params("Invalid input event"))?;
            browser
                .send_input(conn_id, lease_id, browser_gen, page_gen, viewport, &event)
                .await
                .map_err(map_err)?;
            Ok(json!({ "accepted": true }))
        }
        "session/browser/login/set" => {
            let remember = params
                .get("remember")
                .and_then(Value::as_bool)
                .ok_or_else(|| RpcError::invalid_params("Missing remember (boolean)"))?;
            match browser.set_remember_login(&subject, remember).await {
                Ok((remembered, expires_at, upd)) => {
                    audit(
                        &actor,
                        reference,
                        if remembered {
                            "remember_login_on"
                        } else {
                            "remember_login_off"
                        },
                        upd.origin.as_deref(),
                        "ok",
                    );
                    Ok(json!({
                        "remembered": remembered,
                        "expires_at": expires_at,
                        "state": build_state(&upd),
                    }))
                }
                Err(e) => {
                    audit(&actor, reference, "remember_login", None, "refused");
                    Err(map_err(e))
                }
            }
        }
        "session/browser/forget" => {
            let upd = browser.forget(&subject).await.map_err(map_err)?;
            held.retain(|w| {
                w.upgrade()
                    .is_some_and(|existing| !Arc::ptr_eq(&existing, &browser))
            });
            audit(&actor, reference, "forget", None, "ok");
            Ok(json!({ "forgotten": true, "state": build_state(&upd) }))
        }
        _ => Err(RpcError::method_not_supported(method)),
    }
}
