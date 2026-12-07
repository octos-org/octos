//! Octos UI Protocol (OUP) wire types, codecs, notifications, and autonomy RPC contracts.
//!
//! Extracted from `octos-core` so lower-level crates (LLM, memory, research,
//! workflows, sandbox) depend only on pure primitives without recompiling on
//! protocol changes.

pub mod app_ui;
pub mod app_ui_codec;
pub mod autonomy_rpc;
pub mod browser_action;
pub mod im_group_bindings;
pub mod notifications;
pub mod resource_rules;
pub mod snapshot_shares;
pub mod ui_protocol;

pub use octos_core::TurnId;
pub use ui_protocol::{EventEnvelope, TurnContext};
