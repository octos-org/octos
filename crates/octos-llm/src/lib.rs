//! LLM provider abstraction for octos.
//!
//! This crate provides a unified interface for interacting with LLM providers:
//! - Anthropic (Claude)
//! - OpenAI (GPT-4)
//! - Google Gemini
//! - Ollama (local models)

pub mod adaptive;
mod call_policy;
mod config;
pub mod content_classifier;
pub mod context;
mod context_override;
pub mod credential_pool;
pub mod discovery;
pub mod embedding;
mod failover;
pub mod lane;
mod local_context_probe;
pub mod local_discovery;
pub mod pricing;
mod provider;
pub mod responsiveness;
mod retry;
pub mod router;
pub mod sse;
mod swappable;
pub mod tool_media;
mod types;
pub mod vision;

mod cache_manifest;
pub mod error;
pub mod host;
pub mod middleware;

pub mod anthropic;
pub mod gemini;
#[cfg(feature = "oasp")]
pub mod oasp;
pub mod ominix;
pub mod openai;
#[cfg(feature = "responses")]
pub mod openai_responses;
pub mod openrouter;
pub mod registry;
pub mod vertex_auth;

pub use adaptive::{
    AdaptiveConfig, AdaptiveMode, AdaptiveRouter, AdaptiveStatus, AutoEscalationCallback,
    AutoEscalationConfig, AutoEscalationDecision, AutoEscalationEvent, BaselineEntry,
    FailoverEvent, MetricsSnapshot, ModelCatalogEntry, ModelType, QosAttemptEvent, QosAttemptKind,
    QosCatalog, QosHistoryRecorder, RouterContext, SharedMetrics, SharedPolicy,
    SharedProviderMetrics, StatusCallback, current_router_context, derive_cold_start_catalog,
    subscribe_failover_events, with_router_context,
};
pub use cache_manifest::{
    SharedToolSpecs, ToolSpecCacheArtifacts, ToolSpecCacheSegment, cached_tool_spec_artifacts,
    canonical_object_keys, register_tool_spec_cache,
};
pub use call_policy::{LlmCallPolicy, current_llm_call_policy, with_llm_call_policy};
pub use config::{
    CacheRetention, CallDeadlinePolicy, CallSchedule, ChatConfig, PromptCacheContext,
    ReasoningEffort, ResponseFormat, SemanticCheckpointHint, ToolChoice, WorkloadClassHint,
};
pub use content_classifier::{
    ClassificationDecision, ContentClassifier, HarnessRoutingDecisionPayload, ModelTier,
    RoutingConfig,
};
pub use context_override::ContextWindowOverride;
pub use credential_pool::{
    CREDENTIAL_POOL_SCHEMA_VERSION, Credential, CredentialPool, CredentialRotationEvent,
    CredentialState, DEFAULT_COOLDOWN_US, DEFAULT_CREDENTIAL_POOL_DB_FILENAME, ErrorId,
    InMemoryRotationEventSink, NullOAuthRefresher, NullRotationEventSink, OAuthRefresher,
    PersistentCredentialPool, PersistentCredentialPoolOptions, RotationEventSink, RotationStrategy,
    rotation_reason,
};
pub use embedding::{EmbedQueueFull, EmbeddingPriority, EmbeddingProvider, OpenAIEmbedder};
pub use error::{LlmError, LlmErrorKind, StreamError};
pub use failover::ProviderChain;
pub use lane::{
    LANE_CONTEXT, Lane, LaneContext, LaneRoutingConfig, current_lane_context,
    default_lane_candidates, resolve_lane_for_topic, topic_prefix, with_lane_context,
};
pub use local_context_probe::LocalContextProbe;
pub use middleware::MiddlewareStack;
#[cfg(feature = "oasp")]
pub use oasp::{
    OaspAsrResult, OaspEmbedder, OaspGroupHandle, OaspProvider, OaspSessionHandle, OaspTaskScope,
    OaspTtsResult, current_oasp_task_scope, with_oasp_task_scope,
};
pub use ominix::{OminixClient, PlatformModels};
pub use provider::{
    ApiStyle, DEFAULT_EMBEDDING_CONNECT_TIMEOUT_SECS, DEFAULT_EMBEDDING_TIMEOUT_SECS,
    DEFAULT_LLM_CONNECT_TIMEOUT_SECS, DEFAULT_LLM_TIMEOUT_SECS, LaneFailure, LlmProvider,
    OperationalStage, attribute_lane_failures, build_http_client, lane_failure_summary, lane_label,
    operational_error_message, run_correlated_batch, run_correlated_quorum, run_correlated_race,
    transport_error_message,
};
pub use responsiveness::ResponsivenessObserver;
pub use retry::{RetryConfig, RetryProvider};
pub use router::{ProviderRouter, SubProviderMeta};
pub use swappable::SwappableProvider;
pub use types::{
    CacheLane, ChatResponse, ChatStream, ProviderMetadata, SemanticCheckpointReport, StopReason,
    StreamEvent, ThinkTagStreamSplitter, TokenUsage, ToolSpec, strip_think_tags,
};
