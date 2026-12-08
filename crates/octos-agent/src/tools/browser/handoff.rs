//! Exclusive human handoff, private sign-in, CDP input dispatch, and isolated
//! persistent browser profiles (`UPCR-2026-R4F92D6A1`).

use chromiumoxide::Page;
use chromiumoxide::cdp::browser_protocol::input::{
    DispatchKeyEventParams, DispatchKeyEventType, DispatchMouseEventParams, DispatchMouseEventType,
    InsertTextParams, MouseButton,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::view::{FrameViewport, display_origin};

const MAX_INPUT_TEXT_BYTES: usize = 4096;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlMode {
    #[default]
    Agent,
    Human,
    Private,
    Paused,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ControlSnapshot {
    pub mode: ControlMode,
    pub controller_conn: Option<u64>,
    pub controller_id: Option<String>,
    pub lease_id: Option<String>,
    pub lease_expires_at: Option<DateTime<Utc>>,
    pub private: bool,
    pub resume_requires_origin_confirm: bool,
    pub remember_login: bool,
    pub remember_login_expires_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone)]
pub enum HandoffError {
    Disabled,
    NotRunning,
    ControlHeld,
    ControlNotHeld,
    StaleFrame,
    OriginMismatch { current_origin: Option<String> },
    RememberLoginUnavailable,
    InvalidInput(String),
    Internal(String),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BrowserInputEvent {
    Click {
        x: f64,
        y: f64,
        button: Option<String>,
        click_count: Option<i64>,
    },
    Move {
        x: f64,
        y: f64,
    },
    Wheel {
        x: f64,
        y: f64,
        delta_x: f64,
        delta_y: f64,
    },
    Key {
        key: String,
        code: Option<String>,
        modifiers: Option<i64>,
    },
    Text {
        text: String,
    },
}

pub fn normalize_confirmed_origin(raw: Option<&str>) -> Option<String> {
    raw.and_then(display_origin)
}

pub fn origins_match(current: Option<&str>, confirmed: Option<&str>) -> bool {
    match (
        normalize_confirmed_origin(current),
        normalize_confirmed_origin(confirmed),
    ) {
        (Some(cur), Some(conf)) => cur == conf,
        _ => false,
    }
}

fn check_point(x: f64, y: f64, vp: &FrameViewport) -> Result<(), HandoffError> {
    if !x.is_finite()
        || !y.is_finite()
        || x < 0.0
        || y < 0.0
        || x > f64::from(vp.width)
        || y > f64::from(vp.height)
    {
        return Err(HandoffError::InvalidInput(
            "pointer coordinates outside viewport".into(),
        ));
    }
    Ok(())
}

fn parse_button(raw: Option<&str>) -> Result<(MouseButton, i64), HandoffError> {
    match raw.unwrap_or("left") {
        "left" => Ok((MouseButton::Left, 1)),
        "right" => Ok((MouseButton::Right, 2)),
        "middle" => Ok((MouseButton::Middle, 4)),
        _ => Err(HandoffError::InvalidInput(
            "unsupported mouse button".into(),
        )),
    }
}

fn named_vk(key: &str) -> Option<(i64, &'static str, Option<&'static str>)> {
    match key {
        "Backspace" => Some((8, "Backspace", None)),
        "Tab" => Some((9, "Tab", None)),
        "Enter" => Some((13, "Enter", Some("\r"))),
        "Escape" => Some((27, "Escape", None)),
        "Space" | " " => Some((32, "Space", Some(" "))),
        "PageUp" => Some((33, "PageUp", None)),
        "PageDown" => Some((34, "PageDown", None)),
        "End" => Some((35, "End", None)),
        "Home" => Some((36, "Home", None)),
        "ArrowLeft" => Some((37, "ArrowLeft", None)),
        "ArrowUp" => Some((38, "ArrowUp", None)),
        "ArrowRight" => Some((39, "ArrowRight", None)),
        "ArrowDown" => Some((40, "ArrowDown", None)),
        "Delete" => Some((46, "Delete", None)),
        _ => None,
    }
}

pub async fn dispatch_cdp_input(
    page: &Page,
    vp: &FrameViewport,
    event: &BrowserInputEvent,
) -> Result<(), HandoffError> {
    let map_err = |e: chromiumoxide::error::CdpError| HandoffError::Internal(format!("cdp: {e}"));
    match event {
        BrowserInputEvent::Click {
            x,
            y,
            button,
            click_count,
        } => {
            check_point(*x, *y, vp)?;
            let (btn, mask) = parse_button(button.as_deref())?;
            let count = click_count.unwrap_or(1);
            if !(1..=2).contains(&count) {
                return Err(HandoffError::InvalidInput(
                    "click_count must be 1 or 2".into(),
                ));
            }
            let down = DispatchMouseEventParams::builder()
                .r#type(DispatchMouseEventType::MousePressed)
                .x(*x)
                .y(*y)
                .button(btn.clone())
                .buttons(mask)
                .click_count(count)
                .build()
                .map_err(HandoffError::Internal)?;
            let up = DispatchMouseEventParams::builder()
                .r#type(DispatchMouseEventType::MouseReleased)
                .x(*x)
                .y(*y)
                .button(btn)
                .buttons(0)
                .click_count(count)
                .build()
                .map_err(HandoffError::Internal)?;
            page.execute(down).await.map_err(map_err)?;
            page.execute(up).await.map_err(map_err)?;
        }
        BrowserInputEvent::Move { x, y } => {
            check_point(*x, *y, vp)?;
            let mv = DispatchMouseEventParams::builder()
                .r#type(DispatchMouseEventType::MouseMoved)
                .x(*x)
                .y(*y)
                .build()
                .map_err(HandoffError::Internal)?;
            page.execute(mv).await.map_err(map_err)?;
        }
        BrowserInputEvent::Wheel {
            x,
            y,
            delta_x,
            delta_y,
        } => {
            check_point(*x, *y, vp)?;
            if !delta_x.is_finite() || !delta_y.is_finite() {
                return Err(HandoffError::InvalidInput(
                    "wheel delta must be finite".into(),
                ));
            }
            let wh = DispatchMouseEventParams::builder()
                .r#type(DispatchMouseEventType::MouseWheel)
                .x(*x)
                .y(*y)
                .delta_x(delta_x.clamp(-2000.0, 2000.0))
                .delta_y(delta_y.clamp(-2000.0, 2000.0))
                .build()
                .map_err(HandoffError::Internal)?;
            page.execute(wh).await.map_err(map_err)?;
        }
        BrowserInputEvent::Key {
            key,
            code,
            modifiers,
        } => {
            // A raw control character (e.g. "\r") carries keypress text that
            // submits a form like Enter while dodging the named-key checks.
            if key.is_empty() || key.len() > 64 || key.chars().any(char::is_control) {
                return Err(HandoffError::InvalidInput("invalid key".into()));
            }
            let mods = modifiers.unwrap_or(0);
            if !(0..=15).contains(&mods) {
                return Err(HandoffError::InvalidInput("invalid modifiers".into()));
            }
            let mut down = DispatchKeyEventParams::builder()
                .r#type(DispatchKeyEventType::KeyDown)
                .key(key.clone())
                .modifiers(mods);
            let mut up = DispatchKeyEventParams::builder()
                .r#type(DispatchKeyEventType::KeyUp)
                .key(key.clone())
                .modifiers(mods);
            if let Some((vk, default_code, txt)) = named_vk(key) {
                let c = code.as_deref().unwrap_or(default_code).to_owned();
                down = down
                    .code(c.clone())
                    .windows_virtual_key_code(vk)
                    .native_virtual_key_code(vk);
                up = up
                    .code(c)
                    .windows_virtual_key_code(vk)
                    .native_virtual_key_code(vk);
                if let Some(t) = txt {
                    down = down.text(t).unmodified_text(t);
                }
            } else {
                if let Some(c) = code {
                    down = down.code(c.clone());
                    up = up.code(c.clone());
                }
                if key.chars().count() == 1 && (mods & 0b0111) == 0 {
                    down = down.text(key.clone()).unmodified_text(key.clone());
                }
            }
            page.execute(down.build().map_err(HandoffError::Internal)?)
                .await
                .map_err(map_err)?;
            page.execute(up.build().map_err(HandoffError::Internal)?)
                .await
                .map_err(map_err)?;
        }
        BrowserInputEvent::Text { text } => {
            if text.is_empty() || text.len() > MAX_INPUT_TEXT_BYTES {
                return Err(HandoffError::InvalidInput(
                    "text length out of bounds".into(),
                ));
            }
            page.execute(InsertTextParams::new(text.clone()))
                .await
                .map_err(map_err)?;
        }
    }
    Ok(())
}
