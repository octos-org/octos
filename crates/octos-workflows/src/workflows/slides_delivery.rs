//! Slides project workspace policy.
use octos_agent::{WorkspacePolicy, WorkspaceProjectKind};

pub fn workspace_policy() -> WorkspacePolicy {
    WorkspacePolicy::for_kind(WorkspaceProjectKind::Slides)
}
