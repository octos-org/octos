//! Workspace contract for presentation delivery. The installed PPTX skill owns authoring.
use crate::workflow_runtime::{
    WorkflowInstance, WorkflowKind, WorkflowLimits, WorkflowPhase, WorkflowTerminalOutput,
};
use octos_agent::{WorkspacePolicy, WorkspaceProjectKind};

pub fn build() -> WorkflowInstance {
    WorkflowInstance {
        kind: WorkflowKind::Slides,
        label: "Slides deliverable".into(),
        ack_message: "Presentation work has started.".into(),
        current_phase: WorkflowPhase::new("design"),
        allowed_tools: [
            "pptx_tool", "discover_tools", "run_tool", "read_file", "write_file", "edit_file",
            "glob", "shell", "peer_handoff", "peer_send_input", "check_workspace_contract",
        ].into_iter().map(str::to_owned).collect(),
        limits: WorkflowLimits::default(),
        terminal_output: WorkflowTerminalOutput {
            deliver_final_artifact_only: true,
            forbid_intermediate_files: true,
            required_artifact_kind: "presentation".into(),
        },
        additional_instructions: "Load the installed pptx skill and follow its authoring and review workflow. For editable reconstruction from page references, submit the page set together using the installed workflow_start capability when available. Deliver the final presentation after its review and workspace checks pass.".into(),
    }
}

pub fn workspace_policy() -> WorkspacePolicy {
    WorkspacePolicy::for_kind(WorkspaceProjectKind::Slides)
}
