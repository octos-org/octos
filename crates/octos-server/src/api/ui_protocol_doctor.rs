//! `server/doctor/run` (N190): the `octos doctor --json` report for the
//! server's own data dir, for a directly connected administrator.
//!
//! The checks live in the `octos` CLI, so the server runs its own binary
//! (`current_exe doctor --json`) and returns the parsed report unchanged.
//! The doctor never prints secret values.

use super::*;

pub(super) const FEATURE: &str = "server.doctor.v1";
pub(super) const RUN: &str = "server/doctor/run";

const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

pub(super) fn advertise(capabilities: &mut UiProtocolCapabilities) {
    push_capability_feature(&mut capabilities.supported_features, FEATURE);
    capabilities.supported_methods.push(RUN.to_owned());
}

pub(super) async fn run(
    state: &AppState,
    features: ConnectionUiFeatures,
) -> Result<Value, RpcError> {
    if !features.admin_llm_operator {
        return Err(RpcError::permission_denied(
            "server/doctor/run requires a directly connected administrator",
        ));
    }
    let exe = std::env::current_exe().map_err(|error| {
        RpcError::internal_error(format!("cannot locate octos binary: {error}"))
    })?;
    let mut command = tokio::process::Command::new(exe);
    command.arg("doctor").arg("--json").kill_on_drop(true);
    if let Some(sessions) = state.sessions.as_ref() {
        command
            .arg("--data-dir")
            .arg(sessions.lock().await.data_dir());
    }
    let output = tokio::time::timeout(TIMEOUT, command.output())
        .await
        .map_err(|_| RpcError::internal_error("octos doctor timed out"))?
        .map_err(|error| RpcError::internal_error(format!("cannot run octos doctor: {error}")))?;
    // The doctor exits non-zero when a check fails; the JSON report is the result.
    serde_json::from_slice(&output.stdout).map_err(|error| {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let tail: String = stderr
            .chars()
            .rev()
            .take(500)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        RpcError::internal_error(format!("octos doctor returned no report ({error}): {tail}"))
    })
}
