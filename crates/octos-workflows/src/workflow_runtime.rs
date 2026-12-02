use serde::{Deserialize, Serialize};

#[path = "workflow_families/mod.rs"]
pub mod workflow_families;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowKind {
    DeepResearch,
    ResearchPodcast,
    Slides,
    Site,
}

impl WorkflowKind {
    pub fn detect_forced_background(content: &str) -> Option<Self> {
        let lower = content.to_ascii_lowercase();
        if explicitly_foreground(&lower, content) {
            return None;
        }

        let has_podcast =
            lower.contains("podcast") || content.contains("播客") || content.contains("语音播客");
        let has_research_signal = lower.contains("deep research")
            || lower.contains("research")
            || lower.contains("latest")
            || lower.contains("news")
            || content.contains("研究")
            || content.contains("深入")
            || content.contains("深度")
            || content.contains("最新")
            || content.contains("今日")
            || content.contains("热点")
            || content.contains("新闻")
            || content.contains("搜索")
            || content.contains("资料");

        if has_podcast && has_research_signal {
            return Some(Self::ResearchPodcast);
        }

        let has_deep_research = lower.contains("deep research")
            || content.contains("深度研究")
            || content.contains("深入研究")
            || content.contains("深度调查")
            || content.contains("深度搜索")
            || content.contains("深度调研");
        if has_deep_research {
            return Some(Self::DeepResearch);
        }

        None
    }

    pub fn build(self) -> WorkflowInstance {
        workflow_families::compile_default(self)
    }

    pub fn plan(self) -> workflow_families::WorkflowPlan {
        workflow_families::WorkflowPlanRequest::default_for_kind(self).compile()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WorkflowPhase(String);

impl WorkflowPhase {
    pub fn new(name: impl Into<String>) -> Self {
        Self(name.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowLimits {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_search_passes: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_pipeline_runs: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_dialogue_lines: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_audio_minutes: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_generate_calls: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowTerminalOutput {
    pub deliver_final_artifact_only: bool,
    pub forbid_intermediate_files: bool,
    pub required_artifact_kind: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowInstance {
    #[serde(rename = "workflow_kind")]
    pub kind: WorkflowKind,
    pub label: String,
    pub ack_message: String,
    pub current_phase: WorkflowPhase,
    pub allowed_tools: Vec<String>,
    pub limits: WorkflowLimits,
    pub terminal_output: WorkflowTerminalOutput,
    pub additional_instructions: String,
}

impl WorkflowInstance {
    pub fn with_phase(&self, phase: WorkflowPhase) -> Self {
        let mut next = self.clone();
        next.current_phase = phase;
        next
    }
}

fn explicitly_foreground(lower: &str, original: &str) -> bool {
    lower.contains("wait synchronously")
        || lower.contains("wait for completion")
        || lower.contains("don't use background")
        || lower.contains("do not use background")
        || original.contains("不要后台")
        || original.contains("别后台")
        || original.contains("同步")
        || original.contains("等待完成")
}
