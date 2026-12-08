//! OS-touching runtime support helpers extracted from `octos-core`.
//!
//! Houses filesystem, environment, and subprocess helpers (`git_worktree`,
//! `agent_repo_git`, `env_hygiene`, `session_scope`, `file_handle`) so
//! `octos-core` remains a pure data-primitives crate with zero OS I/O.

pub mod agent_repo_git;
pub mod env_hygiene;
pub mod file_handle;
pub mod git_worktree;
pub mod process_util;
pub mod session_scope;

pub use env_hygiene::{
    BLOCKED_ENV_VARS, is_registered_secret_env_name, is_secret_env_name, register_secret_env_names,
    sanitize_git_command_env, sanitize_git_config_group_env,
};
pub use git_worktree::{
    PreparedWorktree, RecordedCheckout, branch_commit_and_tree, clean_checkout_command,
    clean_checkout_path, clear_worktree_admin_entry, commit_has_regular_file,
    deliverable_commit_command, git_ref_exists, inspect_recorded_checkout, is_git_repo,
    is_work_checkout, new_work_checkout, prepare_clean_checkout_dir, prepare_fleet_worktree,
    probe_git_repo, recovery_snapshot_command, remove_checkout_keep_branch, sh_single_quote,
    sweep_task_checkouts, worktree_populate_command,
};
pub use session_scope::{
    DEFAULT_MULTI_TENANT_SHARED_ZONE_NAMES, HiddenFolders, MULTI_TENANT_USERS_DIR_NAME,
    MULTI_TENANT_WORKSPACE_DIR_NAME, PathClassification, ReadOnlyView,
    SESSION_SCOPE_SCHEMA_VERSION, ScopeMode, SessionScope, SessionScopeError, canonical_root_lossy,
    canonicalize_lossy, canonicalize_skill_read_zones, is_safe_session_id,
};
