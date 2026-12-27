//! Core three-tier personal memory engine for Octos.
//!
//! Provides persistent, injection-screened memory across three tiers:
//! - Knowledge bank (`MemoryStore`): hot-tier `MEMORY.md`, entity pages under `bank/`,
//!   append-only staging notes under `staging/notes/`, and usage heat tracking.
//! - Recall index (`RecallStore`): SQLite FTS5 BM25 + HNSW vector hybrid search,
//!   two-stage retrieval, aging, and snapshots.
//! - Episodic store (`EpisodeStore`): summaries of completed tasks/sessions with
//!   hybrid similarity retrieval.
//! - Consolidation (`consolidate`): lock-serialized LLM merge of staging notes into
//!   `MEMORY.md` plus direct entry listing/editing/deletion.

pub mod consolidate;
pub mod screen;

mod episode;
mod hybrid_search;
mod memory_request;
mod memory_store;
mod quant;
mod recall;
mod record;
mod store;
mod util;

pub use episode::{AgentId, Episode, EpisodeOutcome, EpisodeSource, TaskId};
pub use hybrid_search::{HybridScore, VectorCoverage};
pub use memory_request::MemoryRequestConflict;
pub use memory_store::{
    DEFAULT_MAX_INJECT_TOKENS, ExtractionItem, MemoryStore, NoteKind, NoteOrigin, StagingNote,
    UsageMap, UsageStat, estimate_tokens, extract_abstract, is_reserved_memory_name,
    is_valid_entry_id,
};
pub use recall::{
    AgeReport, DEFAULT_RECALL_DIMENSION, Hit, RecallConfig, RecallStats, RecallStore,
    RecordDeleteOutcome, SearchFilter, UpsertReport, record_from_bank_page, record_from_episode,
};
pub use record::{Record, RecordKind, Trust};
pub use screen::first_threat;
pub use store::{
    DEFAULT_DIMENSION as EPISODIC_INDEX_DIMENSION, EmbeddingSpace, EmbeddingSpaceMismatch,
    EpisodeStore,
};
