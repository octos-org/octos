//! `octos-diagnostics` — shared, **product-agnostic** diagnostics + update
//! *planning* for the octos binaries (`octos doctor`, and `octos update
//! --check`).
//!
//! This crate is the dependency-light seam factored out of octoscode's
//! `doctor`/`install_method` modules (octoscode#182, ADR
//! `docs/adr/octos-diagnostics-extraction-scope.md`):
//!
//! - the report model ([`CheckStatus`] / [`Check`] / [`Report`]) with the
//!   `[✓]/[!]/[✗]` glyphs, JSON support-bundle output, and exit-code policy;
//! - a [`ProductSpec`] seam so the same logic serves both octoscode and the
//!   octos server — **the current version is always passed IN** by the caller,
//!   never read from this crate's `CARGO_PKG_VERSION`;
//! - [`InstallMethod`] detection ([`detect`]) and PATH/shadow checks ([`locate`],
//!   [`on_path_check`], [`shadow_check`]) including the #189 npm-shim handling;
//! - pure update planning producing an [`UpdatePlan`] (NO mutation);
//! - generic local checks (terminal, config/data-dir writability) and a
//!   [`protocol_skew_check`] adapter over `octos_ui_protocol::ui_protocol`'s pure
//!   comparator.
//!
//! The default build (`default = []`) stays dep-light (no `reqwest`). The
//! optional `github` feature gates the blocking GitHub Releases client
//! ([`reachability`] and [`update_check`]).

#![allow(clippy::result_large_err)]

mod checks;
#[cfg(feature = "github")]
mod github;
mod install_method;
mod locate;
mod report;
mod spec;
mod update;

pub use checks::{
    config_writability_check, data_writability_check, protocol_skew_check, terminal_checks,
};
#[cfg(feature = "github")]
pub use github::{Reachability, reachability, update_check};
pub use install_method::{InstallMethod, detect};
pub use locate::{LocatedBinaries, locate, on_path_check, shadow_check};
pub use report::{Check, CheckStatus, Report};
pub use spec::ProductSpec;
pub use update::UpdatePlan;
