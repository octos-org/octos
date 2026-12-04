//! Prompt-cache helpers shared by providers and the agent: the operator
//! kill-switch for provider cache controls, canonical JSON key ordering, and
//! the registry-owned tool-spec artifact cache.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};

use serde_json::Value;

/// Shared operator kill-switch for provider-specific prompt-cache controls.
/// Semantic ledger and compaction correctness remain active when this is
/// false; only optional wire affinity/breakpoint features are disabled.
pub(crate) fn prompt_cache_features_enabled_from(env_value: Option<&str>) -> bool {
    match env_value {
        Some(value) => !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        ),
        None => true,
    }
}

pub(crate) fn prompt_cache_features_enabled() -> bool {
    prompt_cache_features_enabled_from(std::env::var("OCTOS_PROMPT_CACHING").ok().as_deref())
}

/// Return `value` with object keys sorted deeply. `serde_json::to_vec` emits
/// keys in the Map backend's order — sorted (BTreeMap) without the
/// `preserve_order` feature, insertion order (IndexMap) with it — so hashing
/// the raw serialization would fingerprint the same logical input
/// differently depending on the build graph's feature unification. Sorting
/// the keys pins the bytes to the content; reordering preserves byte length,
/// so segment byte accounting is unchanged.
///
/// Exported for sibling prompt-cache hashing that must pin the same bytes to
/// the same content (octos-agent's fingerprint identities hash foreign JSON
/// through this before digesting).
pub fn canonical_object_keys(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<(String, Value)> = map
                .into_iter()
                .map(|(key, item)| (key, canonical_object_keys(item)))
                .collect();
            entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            Value::Object(entries.into_iter().collect())
        }
        Value::Array(items) => Value::Array(items.into_iter().map(canonical_object_keys).collect()),
        other => other,
    }
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Immutable shared ownership for a registry's complete RFC-0 tool list.
/// Keeping the Vec private is a cache-safety invariant: even the unique Arc
/// owner cannot mutate the slice while a weak artifact-cache entry names it.
#[derive(Debug)]
pub struct SharedToolSpecs {
    specs: Vec<crate::types::ToolSpec>,
}

impl SharedToolSpecs {
    pub fn new(specs: Vec<crate::types::ToolSpec>) -> Self {
        Self { specs }
    }

    pub fn as_slice(&self) -> &[crate::types::ToolSpec] {
        &self.specs
    }
}

impl std::ops::Deref for SharedToolSpecs {
    type Target = [crate::types::ToolSpec];

    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

/// Precomputed, redacted fingerprint data for one registry-owned tool list.
/// The cache contains no schema text; callers still retain and send every
/// original `ToolSpec` in RFC-0 order on every request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolSpecCacheSegment {
    pub kind: String,
    pub hash: String,
    pub estimated_tokens: usize,
}

#[derive(Clone, Debug)]
pub struct ToolSpecCacheArtifacts {
    pub segments: Arc<Vec<ToolSpecCacheSegment>>,
    pub estimated_context_tokens: u32,
}

struct ToolSpecCacheEntry {
    key: (usize, usize),
    specs: Weak<SharedToolSpecs>,
    artifacts: Arc<ToolSpecCacheArtifacts>,
}

// A small process-wide LRU is shared by registries rather than keyed by
// session. Weak entries retain no schemas after the last live snapshot drops;
// SharedToolSpecs' private Vec prevents mutation while an entry names it. The
// 32-entry bound prevents unbounded metadata retention and pointer-reuse ABA
// is rejected by a failed Weak upgrade after matching the slice address and length.
const TOOL_SPEC_CACHE_CAPACITY: usize = 32;
static TOOL_SPEC_CACHE: OnceLock<Mutex<VecDeque<ToolSpecCacheEntry>>> = OnceLock::new();

fn tool_spec_cache() -> &'static Mutex<VecDeque<ToolSpecCacheEntry>> {
    TOOL_SPEC_CACHE.get_or_init(|| Mutex::new(VecDeque::new()))
}

fn tool_spec_cache_key(tools: &[crate::types::ToolSpec]) -> (usize, usize) {
    (tools.as_ptr() as usize, tools.len())
}

/// Register artifacts for one immutable, shared registry snapshot. Lookup
/// verifies exact slice identity and a live owner, preventing pointer-reuse
/// ABA from attaching old authorization data to a new list.
pub fn register_tool_spec_cache(
    specs: &Arc<SharedToolSpecs>,
    segments: Vec<ToolSpecCacheSegment>,
    estimated_context_tokens: u32,
) {
    if segments.len() != specs.len() {
        return;
    }
    let key = tool_spec_cache_key(specs.as_slice());
    let artifacts = Arc::new(ToolSpecCacheArtifacts {
        segments: Arc::new(segments),
        estimated_context_tokens,
    });
    let mut cache = lock_unpoisoned(tool_spec_cache());
    if let Some(position) = cache.iter().position(|entry| entry.key == key) {
        cache.remove(position);
    } else if cache.len() == TOOL_SPEC_CACHE_CAPACITY {
        cache.pop_front();
    }
    cache.push_back(ToolSpecCacheEntry {
        key,
        specs: Arc::downgrade(specs),
        artifacts,
    });
}

/// Return precomputed artifacts only when `tools` is the exact live shared
/// slice that was registered. Ordinary vectors and subslices retain the old
/// uncached behavior.
pub fn cached_tool_spec_artifacts(
    tools: &[crate::types::ToolSpec],
) -> Option<Arc<ToolSpecCacheArtifacts>> {
    let key = tool_spec_cache_key(tools);
    let mut cache = lock_unpoisoned(tool_spec_cache());
    let position = cache.iter().position(|entry| entry.key == key)?;
    let entry = cache.remove(position)?;
    // A live immutable owner still has the address and length registered above.
    entry.specs.upgrade()?;
    let artifacts = entry.artifacts.clone();
    cache.push_back(entry);
    Some(artifacts)
}
