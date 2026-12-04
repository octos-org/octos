//! Rust SDK for the Open Agentic Session Protocol (`OASP/1.0-draft`).
//!
//! Provides a standalone, multiplexed async client supporting both LAN/cluster
//! WebSocket (`ws://.../v1/oasp/ws`) and same-host Unix Domain Socket
//! (`unix://~/.ominix/oasp.sock`, NDJSON JSON-RPC 2.0) transports, plus HTTP
//! discovery and live engine telemetry helpers (`/health`, `/v1/models`,
//! `/v1/oasp/state`).

pub mod client;
pub mod error;
pub mod protocol;
pub mod transport;

pub use client::{OaspClient, TaskAttachHandle, TaskHandle, TaskStream};
pub use error::{OaspError, OaspErrorCode, Result, RpcError};
pub use protocol::{
    Acl, CacheOnComplete, CachePolicy, ClientInfo, CtxDropParams, CtxDropResult, CtxForkParams,
    CtxForkResult, CtxHintParams, CtxHintResult, CtxHintState, CtxInspectResult, CtxPinParams,
    CtxPinResult, CtxUnpinResult, DEFAULT_PROFILES, DeadlinePolicy, EffectiveSchedule,
    EngineCounters, EngineState, GenerationParams, GroupCancelResult, GroupCreateParams,
    GroupCreateResult, GroupEvent, GroupPolicy, GroupSealResult, GroupStatusResult, HelloParams,
    HelloResult, InputTokensDetails, KvOccupancy, KvResidencyEvent, KvTier, Modality, ModelInfo,
    OASP_PROTOCOL_VERSION, OutputTokensDetails, PROFILE_CORE_V1, PROFILE_GROUP_V1,
    PROFILE_MULTIMODAL_V1, PROFILE_SCHED_V1, PinSpec, PreemptionMode, ReasoningEffort,
    ReplicaState, Schedule, ServerInfo, ServerLimits, StarvationPolicy, TaskAttachResult,
    TaskCancelResult, TaskEvent, TaskReprioritizeParams, TaskReprioritizeResult, TaskSubmitParams,
    TaskSubmitResult, TaskTiming, TaskUsage, TelemetryConfig, WarmMode, WorkloadClass,
};
pub use transport::{
    HealthResponse, HttpModelEntry, HttpModelsResponse, OaspEndpoint, OaspHttpClient,
};
