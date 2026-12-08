//! Spend ceilings for sub-agent dispatch, configured per profile as
//! `cost_budget` (per-dispatch, per-contract and global USD).
//!
//! [`CostBudgetPolicy::project`] is a pure in-memory check: callers sum
//! historical spend and pass it in, and the most restrictive axis wins.

use serde::{Deserialize, Serialize};

/// Optional per-profile spend ceilings.
///
/// All fields are `Option` so operators can enable exactly the axes
/// they care about — per-dispatch only, per-contract only, or global
/// only. When multiple axes are populated the most restrictive wins.
///
/// # Example
///
/// ```
/// use octos_agent::cost_ledger::{BudgetProjection, CostBudgetPolicy};
/// let policy = CostBudgetPolicy {
///     per_dispatch_usd: Some(0.50),
///     ..Default::default()
/// };
/// assert!(matches!(
///     policy.project(1.00, 0.0, 0.0),
///     BudgetProjection::Rejected { .. }
/// ));
/// ```
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default, rename_all = "snake_case")]
pub struct CostBudgetPolicy {
    /// Hard ceiling per individual dispatch. Dispatch rejected before
    /// spawn if the projected cost exceeds this value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub per_dispatch_usd: Option<f64>,
    /// Hard ceiling accumulated across all dispatches bound to a
    /// single contract id. Projected cost + historical spend on the
    /// same contract must stay below this.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub per_contract_usd: Option<f64>,
    /// Hard ceiling accumulated across every contract the ledger has
    /// seen. Useful for tenant-wide spend caps.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub global_usd: Option<f64>,
}

/// Outcome of a budget projection check. Exhaustive so callers handle
/// every rejection reason explicitly.
#[derive(Debug, Clone, PartialEq)]
pub enum BudgetProjection {
    /// Dispatch may proceed. Carries the projected USD for logging.
    Allowed { projected_usd: f64 },
    /// Dispatch rejected — the carried error describes which axis
    /// tripped and by how much.
    Rejected {
        projected_usd: f64,
        reason: BudgetRejectionReason,
    },
}

/// Exhaustive set of reasons a projection may trip. Mirrors the axes of
/// [`CostBudgetPolicy`] so operators can log "which ceiling was hit"
/// without inspecting private state.
#[derive(Debug, Clone, PartialEq)]
pub enum BudgetRejectionReason {
    PerDispatchExceeded { limit_usd: f64, projected_usd: f64 },
    PerContractExceeded { limit_usd: f64, projected_usd: f64 },
    GlobalExceeded { limit_usd: f64, projected_usd: f64 },
}

impl std::fmt::Display for BudgetRejectionReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (label, limit_usd, projected_usd) = match *self {
            Self::PerDispatchExceeded {
                limit_usd,
                projected_usd,
            } => ("per-dispatch", limit_usd, projected_usd),
            Self::PerContractExceeded {
                limit_usd,
                projected_usd,
            } => ("per-contract", limit_usd, projected_usd),
            Self::GlobalExceeded {
                limit_usd,
                projected_usd,
            } => ("global", limit_usd, projected_usd),
        };
        write!(
            f,
            "{label} budget ${limit_usd:.4} exceeded by projection ${projected_usd:.4}"
        )
    }
}

impl CostBudgetPolicy {
    /// Pure in-memory check. Callers are expected to sum
    /// historical spend for the contract and globally before calling
    /// this so the implementation stays IO-free and unit-testable.
    pub fn project(
        &self,
        projected_usd: f64,
        contract_spend_usd: f64,
        global_spend_usd: f64,
    ) -> BudgetProjection {
        let check = |limit: Option<f64>, total: f64| limit.filter(|&lim| total > lim);
        let reason = if let Some(limit_usd) = check(self.per_dispatch_usd, projected_usd) {
            Some(BudgetRejectionReason::PerDispatchExceeded {
                limit_usd,
                projected_usd,
            })
        } else if let Some(limit_usd) =
            check(self.per_contract_usd, contract_spend_usd + projected_usd)
        {
            Some(BudgetRejectionReason::PerContractExceeded {
                limit_usd,
                projected_usd: contract_spend_usd + projected_usd,
            })
        } else {
            check(self.global_usd, global_spend_usd + projected_usd).map(|limit_usd| {
                BudgetRejectionReason::GlobalExceeded {
                    limit_usd,
                    projected_usd: global_spend_usd + projected_usd,
                }
            })
        };
        match reason {
            Some(reason) => BudgetProjection::Rejected {
                projected_usd,
                reason,
            },
            None => BudgetProjection::Allowed { projected_usd },
        }
    }
}
