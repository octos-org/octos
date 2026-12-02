//! Slides project workspace policy.
use octos_agent::workspace_policy::{
    MagicByteKind, Validator, ValidatorFileSource, ValidatorPhaseKind, ValidatorSpec,
    WorkspacePolicyWorkspace,
};
use octos_agent::{
    ValidationPolicy, WorkspaceArtifactsPolicy, WorkspacePolicy, WorkspacePolicyKind,
    WorkspaceSnapshotTrigger, WorkspaceTrackingPolicy, WorkspaceVersionControlPolicy,
    WorkspaceVersionControlProvider,
};
use std::collections::BTreeMap;

/// Build the slides workspace policy. When `slug` is `Some`, the
/// artifact globs are baked with the project's slug so they point at
/// the canonical post-rebind location
/// (`skill-output/slides/<slug>/output/...`). When `slug` is `None`,
/// generic patterns are used (suitable for the `for_kind(Slides)`
/// default and tests that don't know the slug).
pub fn workspace_policy_for_slug(slug: Option<&str>) -> WorkspacePolicy {
    let (primary, deck, previews) = match slug {
        Some(s) => (
            format!("skill-output/slides/{s}/output/deck.pptx"),
            format!("skill-output/slides/{s}/output/deck.pptx"),
            format!("skill-output/slides/{s}/output/**/slide-*.png"),
        ),
        None => (
            "output/deck.pptx".into(),
            "output/deck.pptx".into(),
            "output/**/slide-*.png".into(),
        ),
    };
    let mut policy = workspace_policy();
    policy.artifacts = WorkspaceArtifactsPolicy {
        entries: BTreeMap::from([
            ("primary".into(), primary),
            ("deck".into(), deck),
            ("previews".into(), previews),
        ]),
    };
    policy
}

pub fn workspace_policy() -> WorkspacePolicy {
    WorkspacePolicy {
        schema_version: octos_agent::WORKSPACE_POLICY_SCHEMA_VERSION,
        workspace: WorkspacePolicyWorkspace {
            kind: WorkspacePolicyKind::Slides,
        },
        version_control: WorkspaceVersionControlPolicy {
            provider: WorkspaceVersionControlProvider::Git,
            auto_init: true,
            trigger: WorkspaceSnapshotTrigger::TurnEnd,
            fail_on_error: true,
        },
        tracking: WorkspaceTrackingPolicy {
            ignore: vec![
                "history/**".into(),
                "output/**".into(),
                "skill-output/**".into(),
                "*.pptx".into(),
                "*.tmp".into(),
                ".DS_Store".into(),
            ],
        },
        validation: ValidationPolicy {
            on_turn_end: vec![
                "file_exists:script.js".into(),
                "file_exists:memory.md".into(),
                "file_exists:changelog.md".into(),
            ],
            on_source_change: Vec::new(),
            // Path-based `file_exists` checks were removed: the deck
            // lands under `<workspace>/skill-output/slides/<slug>/` via
            // the host's plugin work-dir rebind (outside the project
            // dir), so the previous `file_exists:output/...` could
            // never match in production. The MagicBytes validator
            // below now consumes the plugin's `files_to_send` list via
            // the SpawnOnlyFiles source.
            on_completion: Vec::new(),
            // octos #997: gate the slides project on the PPTX
            // magic-bytes signature so an HTML "success" deck trips
            // the contract. Uses `SpawnOnlyFiles` source — the spawn
            // loop wires `files_to_send` through to
            // `run_project_root_validators`, which filters to files
            // belonging to this project
            // (`<session>/skill-output/slides/<slug>/` or the legacy
            // `<session>/slides/<slug>/`) before passing them to the
            // validator runner.
            validators: vec![Validator {
                id: "slides.mofa_slides.pptx_magic_bytes".into(),
                required: true,
                soft_fail: false,
                timeout_ms: None,
                phase: ValidatorPhaseKind::Completion,
                spec: ValidatorSpec::MagicBytes {
                    glob: String::new(),
                    format: MagicByteKind::Pptx,
                    source: ValidatorFileSource::SpawnOnlyFiles,
                    extension: Some("pptx".into()),
                },
            }],
        },
        artifacts: WorkspaceArtifactsPolicy {
            entries: BTreeMap::from([
                ("primary".into(), "output/deck.pptx".into()),
                ("deck".into(), "output/deck.pptx".into()),
                ("previews".into(), "output/**/slide-*.png".into()),
            ]),
        },
        spawn_tasks: BTreeMap::new(),
        compaction: None,
    }
}
