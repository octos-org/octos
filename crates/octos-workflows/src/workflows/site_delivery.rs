//! Site project templates: build output directories and workspace policies.
use octos_agent::workspace_policy::WorkspacePolicyWorkspace;
use octos_agent::{
    ValidationPolicy, WorkspaceArtifactsPolicy, WorkspacePolicy, WorkspacePolicyKind,
    WorkspaceSnapshotTrigger, WorkspaceTrackingPolicy, WorkspaceVersionControlPolicy,
    WorkspaceVersionControlProvider,
};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SiteTemplate {
    AstroSite,
    NextjsApp,
    ReactVite,
    Docs,
}

impl SiteTemplate {
    /// Lossy slug → template mapping. Unknown slugs collapse to
    /// `Docs`, which keeps non-security call-sites (e.g.
    /// `build_output_dir_for_template`, `workspace_policy_for_template`)
    /// from panicking when callers pass in legacy / future template
    /// slugs that should still be "scaffold a docs-ish workspace".
    ///
    /// **Security-sensitive callers MUST use [`from_slug_strict`]**.
    /// Codex round-2 BLOCKING #2 (issue #996 follow-up): treating
    /// unknown slugs as `Docs` was default-allow for the preview
    /// validator — a malicious `metadata.template: "anything-goes"`
    /// paired with `build_output_dir: "docs"` slipped past the
    /// per-template-equality gate because the synthetic `Docs`
    /// variant claims `output_dir() == "docs"`. The strict variant
    /// returns `None` on unknown slugs so the validator can reject.
    pub fn from_slug(slug: &str) -> Self {
        Self::from_slug_strict(slug).unwrap_or(Self::Docs)
    }

    /// Strict slug → template mapping. Returns `None` for any slug
    /// not produced by the in-tree scaffolders. Used by the
    /// `build_output_dir` validator to reject unknown templates
    /// instead of silently defaulting to `Docs`. The known set is:
    /// `astro-site`, `nextjs-app`, `react-vite`, `quarto-lesson`.
    ///
    /// Keep this in sync with the preset table in
    /// `crates/octos-cli/src/project_templates.rs::site_preset_from_topic`.
    pub fn from_slug_strict(slug: &str) -> Option<Self> {
        match slug.trim().to_ascii_lowercase().as_str() {
            "astro-site" => Some(Self::AstroSite),
            "nextjs-app" => Some(Self::NextjsApp),
            "react-vite" => Some(Self::ReactVite),
            "quarto-lesson" => Some(Self::Docs),
            _ => None,
        }
    }

    pub const fn output_dir(self) -> &'static str {
        match self {
            Self::AstroSite => "dist",
            Self::NextjsApp => "out",
            Self::ReactVite => "dist",
            Self::Docs => "docs",
        }
    }
}

pub fn build_output_dir_for_template_kind(template: SiteTemplate) -> &'static str {
    template.output_dir()
}

pub fn build_output_dir_for_template(template: &str) -> &'static str {
    build_output_dir_for_template_kind(SiteTemplate::from_slug(template))
}

pub fn workspace_policy_for_template_kind(template: SiteTemplate) -> WorkspacePolicy {
    let build_output_dir = build_output_dir_for_template_kind(template);
    WorkspacePolicy {
        schema_version: octos_agent::WORKSPACE_POLICY_SCHEMA_VERSION,
        workspace: WorkspacePolicyWorkspace {
            kind: WorkspacePolicyKind::Sites,
        },
        version_control: WorkspaceVersionControlPolicy {
            provider: WorkspaceVersionControlProvider::Git,
            auto_init: true,
            trigger: WorkspaceSnapshotTrigger::TurnEnd,
            fail_on_error: true,
        },
        tracking: WorkspaceTrackingPolicy {
            ignore: vec![
                "node_modules/**".into(),
                "dist/**".into(),
                "out/**".into(),
                "docs/**".into(),
                "build/**".into(),
                ".astro/**".into(),
                ".next/**".into(),
                ".quarto/**".into(),
                "*.log".into(),
                ".DS_Store".into(),
            ],
        },
        validation: ValidationPolicy {
            on_turn_end: vec![
                "file_exists:mofa-site-session.json".into(),
                "file_exists:site-plan.json".into(),
                "file_exists:optimized-prompt.md".into(),
            ],
            on_source_change: Vec::new(),
            on_completion: vec![format!("file_exists:{build_output_dir}/index.html")],
            validators: Vec::new(),
        },
        artifacts: WorkspaceArtifactsPolicy {
            entries: BTreeMap::from([
                ("primary".into(), format!("{build_output_dir}/index.html")),
                (
                    "entrypoint".into(),
                    format!("{build_output_dir}/index.html"),
                ),
            ]),
        },
        spawn_tasks: BTreeMap::new(),
        compaction: None,
    }
}

pub fn workspace_policy_for_template(template: &str) -> WorkspacePolicy {
    workspace_policy_for_template_kind(SiteTemplate::from_slug(template))
}
