//! Swarm-local glue around the shared dispatch-policy gate.
//!
//! The gate type and enforcement logic live in
//! [`octos_agent::dispatch_policy`] — both
//! [`crate::dispatcher::Swarm::dispatch_once`] and the
//! [`octos_agent::tools::SpawnTool`] `agent_mcp` branch route through
//! the same checks so a single bypass cannot reopen the audit's #701
//! / #714 finding.
//!
//! This module keeps a swarm-side adapter ([`enforce_or_outcome`])
//! that folds a [`octos_agent::GateDenial`] into a swarm-local
//! [`crate::SubtaskOutcome`] so the existing event / metrics path
//! does not have to learn the agent crate's failure type.

use octos_agent::tools::mcp_agent::McpAgentBackend;
use octos_agent::{DispatchPolicy, DispatchTarget, enforce_dispatch_gates};

use crate::result::{SubtaskOutcome, SubtaskStatus};
use crate::topology::ContractSpec;

/// Helper for the dispatcher: enforce gates and synthesise a
/// [`SubtaskOutcome`] on denial. Returns `Ok(())` if dispatch may
/// proceed, otherwise the failure outcome to use in place of a backend
/// dispatch.
pub(crate) async fn enforce_or_outcome(
    policy: &DispatchPolicy,
    backend: &dyn McpAgentBackend,
    contract: &ContractSpec,
    prior_attempts: u32,
) -> std::result::Result<(), Box<SubtaskOutcome>> {
    let target = DispatchTarget {
        dispatch_id: &contract.contract_id,
        tool_name: &contract.tool_name,
        task: &contract.task,
    };
    match enforce_dispatch_gates(policy, backend, target).await {
        Ok(()) => Ok(()),
        Err(denial) => Err(Box::new(SubtaskOutcome {
            contract_id: contract.contract_id.clone(),
            label: contract.label.clone(),
            status: SubtaskStatus::TerminalFailed,
            attempts: prior_attempts.saturating_add(1),
            last_dispatch_outcome: denial.last_dispatch_outcome.to_string(),
            output: denial.reason.clone(),
            files_to_send: Vec::new(),
            error: Some(denial.reason),
        })),
    }
}
