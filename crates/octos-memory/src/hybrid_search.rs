//! Hybrid search index: BM25 text search + HNSW vector similarity.

use std::collections::HashMap;

use hnsw_rs::prelude::*;
use serde::{Deserialize, Serialize};

/// Serializable BM25 corpus and slot layout for fast [`HybridIndex`] reload.
#[derive(Serialize, Deserialize)]
pub(crate) struct Bm25Snapshot {
    pub(crate) ids: Vec<String>,
    pub(crate) doc_lengths: Vec<u32>,
    pub(crate) has_embedding: Vec<bool>,
    pub(crate) inverted: Vec<(String, Vec<(u32, u32)>)>,
}

/// Hybrid search index combining BM25 keyword search with HNSW vector similarity.
pub(crate) struct HybridIndex {
    /// BM25 inverted index: term -> [(doc_idx, raw_term_count)]
    inverted: HashMap<String, Vec<(usize, u32)>>,
    /// Document lengths (number of tokens per doc)
    doc_lengths: Vec<usize>,
    /// Running total of all document lengths (avoids O(n) recomputation)
    total_len: usize,
    /// Average document length
    avg_dl: f64,
    /// Episode IDs in insertion order (empty string = tombstoned slot)
    ids: Vec<String>,
    /// O(1) lookup from live episode ID -> slot index in `ids`/`doc_lengths`/`has_embedding`.
    id_to_slot: HashMap<String, usize>,
    /// HNSW vector index (None when no embeddings stored)
    hnsw: Option<Hnsw<'static, f32, DistCosine>>,
    /// Which docs have embeddings (by index)
    has_embedding: Vec<bool>,
    /// Expected vector dimension.
    dimension: usize,
    dimension_mismatches: usize,
    mismatch_logged: bool,
    tombstoned_vectors: usize,
    tombstoned_docs: usize,
}

///
/// The failure this exists to surface is invisible at query time: a vector
/// whose width does not match the index is dropped and that episode silently
/// falls back to BM25-only recall. Nothing about the search result says so — it
/// is just quietly worse. This makes the state queryable so a health check can
/// report it instead of leaving it to be inferred from log archaeology.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VectorCoverage {
    pub total: usize,
    pub vectorized: usize,
    pub dimension_mismatches: usize,
    pub dimension: usize,
}

impl VectorCoverage {
    /// Fraction of documents reachable by vector search, `0.0..=1.0`.
    /// An empty index reports `1.0` — nothing is missing.
    pub fn ratio(&self) -> f64 {
        if self.total == 0 {
            1.0
        } else {
            self.vectorized as f64 / self.total as f64
        }
    }

    /// True when at least one vector was rejected for a width mismatch, i.e.
    /// the configured embedding model disagrees with the index this store was
    /// built at. Re-embedding is the only fix; the vectors cannot be converted.
    pub fn has_dimension_mismatch(&self) -> bool {
        self.dimension_mismatches > 0
    }
}

const BM25_K1: f64 = 1.2;
const BM25_B: f64 = 0.75;
/// Switch [`HybridIndex::bm25_score`] to a dense score accumulator once a query
/// walks at least `corpus_size / DENSE_ACCUM_DIVISOR` postings. Below that the
/// dense buffer's O(n) clear costs more than the hashing it saves.
const DENSE_ACCUM_DIVISOR: usize = 8;
/// Default weight for vector similarity in hybrid scoring.
const DEFAULT_VECTOR_WEIGHT: f32 = 0.7;
/// Default weight for BM25 text relevance in hybrid scoring.
const DEFAULT_BM25_WEIGHT: f32 = 0.3;

///
/// `combined` is the weighted-sum score (vector + BM25). `bm25` and `vector`
/// expose the underlying per-modality similarity in `[0, 1]` so downstream
/// gates can be modality-aware, admitting a strong single-modality match (e.g.
/// a keyword-perfect episode without a stored embedding) that the combined
/// score would down-weight below the gate.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HybridScore {
    pub combined: f32,
    pub bm25: f32,
    pub vector: f32,
}

impl HybridScore {
    /// Best per-modality score for this document. Useful as input to a
    /// modality-aware similarity gate: a document with a perfect BM25
    /// match (1.0) and no embedding still scores 1.0 here, instead of
    /// being capped at `bm25_weight` by the combined score.
    pub fn best_modality(&self) -> f32 {
        self.bm25.max(self.vector)
    }
}

/// HNSW index parameters.
/// max_nb_connection: max edges per node in the graph (higher = more accurate, more memory).
const HNSW_MAX_NB_CONNECTION: usize = 16;
/// HNSW capacity: pre-allocated slots for documents.
const HNSW_CAPACITY: usize = 10_000;
/// HNSW ef_construction: search width during index build (higher = slower build, better recall).
const HNSW_EF_CONSTRUCTION: usize = 200;
/// HNSW max_layer: maximum graph layers.
const HNSW_MAX_LAYER: usize = 16;
/// Minimum HNSW `ef_search` floor for small candidate pools.
const HNSW_MIN_EF_SEARCH: usize = 30;

/// Per-modality candidate pool size when a `min_best_modality` floor is
/// supplied to [`HybridIndex::search_scored_filtered`].
///
/// The standard `search_scored` path uses `limit * 4` (e.g. 24 for the
/// agent's `limit=6`) which is fine when no floor is applied — the
/// caller doesn't care about candidates outside the top-N anyway. But
/// when a floor IS supplied, codex P2 round 3 flagged that capping the
/// per-modality pool to `limit * 4` reintroduces the dead band one
/// level up: a store with 25+ slightly-stronger vector-only hits AND
/// 25+ slightly-stronger BM25-only hits could push a genuinely
/// hybrid-strong (both modalities moderate, both clearing the floor)
/// candidate out of BOTH per-modality top-24 pools, so the floored
/// search never sees it.
///
/// `FLOOR_PREFILTER_POOL = HNSW_CAPACITY` (= 10_000) fully decouples
/// the prefilter pool from the injection limit: the floor sees every
/// candidate the index can hold. The cost is at most one HNSW
/// `search(..., 10_000, ...)` call per query, which is bounded by the
/// real document count (HNSW caps at HNSW_CAPACITY anyway) and only
/// runs when a caller explicitly asks for the floor.
const FLOOR_PREFILTER_POOL: usize = HNSW_CAPACITY;

/// Compute the BM25 per-modality candidate pool size for a single
/// `search_scored_filtered` call.
///
/// Pulled out as a free helper so a direct unit test can guard the
/// formula against regression (codex P3 round 5: the prior
/// large-`limit` regression test couldn't fail on a fixed-10_000
/// implementation because indexing 10_000+ docs in a unit test is
/// impractical).
///
/// Semantics:
/// - No floor: `limit * 4` matches the standard `search_scored` budget.
/// - Floor supplied: `max(FLOOR_PREFILTER_POOL, limit * 4)` — at
///   least the floor pool (so small-`limit` callers get the
///   contamination-safe pool) AND at least `limit * 4` (so
///   large-`limit` callers aren't capped at the floor pool).
fn bm25_fetch_count(limit: usize, min_best_modality: Option<f32>) -> usize {
    match min_best_modality {
        Some(_) => FLOOR_PREFILTER_POOL.max(limit * 4),
        None => limit * 4,
    }
}

/// Compute dynamic HNSW `ef_search` scaled to the requested candidate pool `k`,
/// floored at [`HNSW_MIN_EF_SEARCH`] and bounded by the live vector count and
/// [`HNSW_CAPACITY`].
fn hnsw_ef_search(requested_k: usize, live_vectors: usize) -> usize {
    requested_k
        .min(live_vectors.max(HNSW_MIN_EF_SEARCH))
        .clamp(HNSW_MIN_EF_SEARCH, HNSW_CAPACITY)
}

impl HybridIndex {
    /// Create a new hybrid index with the given vector dimension.
    pub(crate) fn new(dimension: usize) -> Self {
        Self {
            inverted: HashMap::new(),
            doc_lengths: Vec::new(),
            total_len: 0,
            avg_dl: 0.0,
            ids: Vec::new(),
            id_to_slot: HashMap::new(),
            hnsw: None,
            has_embedding: Vec::new(),
            dimension,
            dimension_mismatches: 0,
            mismatch_logged: false,
            tombstoned_vectors: 0,
            tombstoned_docs: 0,
        }
    }

    fn recompute_avg_dl(&mut self) {
        let live = self.live_docs();
        self.avg_dl = if live == 0 {
            0.0
        } else {
            self.total_len as f64 / live as f64
        };
    }

    fn ensure_hnsw(&mut self) -> &mut Hnsw<'static, f32, DistCosine> {
        self.hnsw.get_or_insert_with(|| {
            Hnsw::new(
                HNSW_MAX_NB_CONNECTION,
                HNSW_CAPACITY,
                HNSW_MAX_LAYER,
                HNSW_EF_CONSTRUCTION,
                DistCosine,
            )
        })
    }

    /// Snapshot of how much of this index is reachable by vector search.
    ///
    /// `len()` counts DOCUMENTS; this counts how many of them actually carry a
    /// vector, which is the number that degrades silently when the embedding
    /// model and the index disagree.
    pub(crate) fn vector_coverage(&self) -> VectorCoverage {
        VectorCoverage {
            total: self.live_docs(),
            vectorized: self
                .has_embedding
                .iter()
                .zip(&self.ids)
                .filter(|&(&has, id)| has && !id.is_empty())
                .count(),
            dimension_mismatches: self.dimension_mismatches,
            dimension: self.dimension,
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.ids.len()
    }

    /// Index a document's BM25 tokens using caller-owned scratch buffers.
    fn index_bm25_doc(
        &mut self,
        episode_id: &str,
        text: &str,
        lower_buf: &mut String,
        token_spans: &mut Vec<(usize, usize)>,
    ) -> usize {
        let doc_idx = self.ids.len();
        self.ids.push(episode_id.to_owned());
        self.id_to_slot.insert(episode_id.to_owned(), doc_idx);

        lowercase_into(text, lower_buf);
        token_spans.clear();
        for_each_bm25_token(lower_buf, |s, e| token_spans.push((s, e)));
        let len = token_spans.len();
        self.doc_lengths.push(len);
        self.total_len += len;

        token_spans
            .sort_unstable_by(|&(a0, a1), &(b0, b1)| lower_buf[a0..a1].cmp(&lower_buf[b0..b1]));
        let mut i = 0;
        while i < len {
            let (s, e) = token_spans[i];
            let term = &lower_buf[s..e];
            let mut j = i + 1;
            while j < len && &lower_buf[token_spans[j].0..token_spans[j].1] == term {
                j += 1;
            }
            let count = (j - i) as u32;
            if let Some(postings) = self.inverted.get_mut(term) {
                postings.push((doc_idx, count));
            } else {
                self.inverted
                    .insert(term.to_owned(), vec![(doc_idx, count)]);
            }
            i = j;
        }
        doc_idx
    }

    /// Insert a document with optional embedding.
    pub(crate) fn insert(&mut self, episode_id: &str, text: &str, embedding: Option<&[f32]>) {
        if self.id_to_slot.contains_key(episode_id) {
            return;
        }
        let hnsw_points = self.live_vector_points();
        let at_capacity = hnsw_points >= HNSW_CAPACITY;
        if embedding.is_some() {
            if at_capacity {
                tracing::warn!(
                    "HNSW index at capacity ({HNSW_CAPACITY}), indexing {episode_id} in BM25 only — consider rebuilding with a larger capacity"
                );
            } else if hnsw_points >= HNSW_CAPACITY * 80 / 100 {
                tracing::warn!(
                    "HNSW index at {}% capacity ({}/{}) — consider rebuilding with a larger capacity",
                    hnsw_points * 100 / HNSW_CAPACITY,
                    hnsw_points,
                    HNSW_CAPACITY
                );
            }
        }

        let mut lower_buf = String::new();
        let mut token_spans = Vec::new();
        let doc_idx = self.index_bm25_doc(episode_id, text, &mut lower_buf, &mut token_spans);
        self.recompute_avg_dl();

        if let Some(e) = embedding
            && e.len() != self.dimension
        {
            self.dimension_mismatches += 1;
            if !self.mismatch_logged {
                self.mismatch_logged = true;
                tracing::warn!(
                    "embedding dimension mismatch for {episode_id}: got {}, index expects {} — \
                     vector dropped, episode indexed BM25-only (check embedding model vs index \
                     dimension). Further mismatches are counted, not logged; see vector_coverage()",
                    e.len(),
                    self.dimension
                );
            }
        }
        let normalized = embedding
            .filter(|e| e.len() == self.dimension)
            .and_then(l2_normalize)
            .filter(|_| !at_capacity);
        self.has_embedding.push(normalized.is_some());
        if let Some(normalized) = normalized {
            self.ensure_hnsw().insert((&normalized, doc_idx));
        }
    }

    pub(crate) fn contains(&self, id: &str) -> bool {
        self.id_to_slot.contains_key(id)
    }

    /// Graph points that still belong to a live (non-tombstoned) entry.
    pub(crate) fn live_vector_points(&self) -> usize {
        self.hnsw
            .as_ref()
            .map_or(0, Hnsw::get_nb_point)
            .saturating_sub(self.tombstoned_vectors)
    }

    /// Vector-bearing entries removed since this index was built.
    pub(crate) fn tombstoned_vectors(&self) -> usize {
        self.tombstoned_vectors
    }

    /// Entries removed since this index was built (BM25 postings retained).
    pub(crate) fn tombstoned_docs(&self) -> usize {
        self.tombstoned_docs
    }

    /// Entries that are not tombstoned.
    pub(crate) fn live_docs(&self) -> usize {
        self.ids.len().saturating_sub(self.tombstoned_docs)
    }

    /// Live document IDs in slot order (skips tombstones).
    pub(crate) fn live_ids(&self) -> impl Iterator<Item = &str> {
        self.ids
            .iter()
            .filter(|id| !id.is_empty())
            .map(String::as_str)
    }

    /// Snapshot the BM25 inverted index and slot layout for persistence.
    pub(crate) fn snapshot_bm25(&self) -> Option<Bm25Snapshot> {
        let _ = u32::try_from(self.ids.len()).ok()?;
        let doc_lengths = self
            .doc_lengths
            .iter()
            .map(|&l| u32::try_from(l).ok())
            .collect::<Option<Vec<_>>>()?;
        let inverted = self
            .inverted
            .iter()
            .map(|(term, postings)| {
                let posts = postings
                    .iter()
                    .map(|&(idx, count)| (idx as u32, count))
                    .collect();
                (term.clone(), posts)
            })
            .collect();
        Some(Bm25Snapshot {
            ids: self.ids.clone(),
            doc_lengths,
            has_embedding: self.has_embedding.clone(),
            inverted,
        })
    }

    /// Reconstruct a [`HybridIndex`] from a persisted [`Bm25Snapshot`] and
    /// optional reloaded HNSW graph without re-tokenizing documents.
    pub(crate) fn from_snapshot(
        dimension: usize,
        snapshot: Bm25Snapshot,
        hnsw: Option<Hnsw<'static, f32, DistCosine>>,
    ) -> eyre::Result<Self> {
        let n = snapshot.ids.len();
        if snapshot.doc_lengths.len() != n || snapshot.has_embedding.len() != n {
            eyre::bail!("hybrid index snapshot length mismatch");
        }
        let mut id_to_slot = HashMap::with_capacity(n);
        let mut doc_lengths = Vec::with_capacity(n);
        let mut total_len = 0usize;
        let mut tombstoned_docs = 0usize;
        let mut tombstoned_vectors = 0usize;
        for (slot, ((id, &len), &has_vec)) in snapshot
            .ids
            .iter()
            .zip(&snapshot.doc_lengths)
            .zip(&snapshot.has_embedding)
            .enumerate()
        {
            let len = len as usize;
            doc_lengths.push(len);
            if id.is_empty() {
                tombstoned_docs += 1;
                if has_vec {
                    tombstoned_vectors += 1;
                }
            } else {
                if id_to_slot.insert(id.clone(), slot).is_some() {
                    eyre::bail!("hybrid index snapshot contains duplicate live id");
                }
                total_len = total_len
                    .checked_add(len)
                    .ok_or_else(|| eyre::eyre!("hybrid index snapshot total_len overflow"))?;
            }
        }
        let mut inverted = HashMap::with_capacity(snapshot.inverted.len());
        for (term, postings) in snapshot.inverted {
            let mut decoded = Vec::with_capacity(postings.len());
            for (doc_idx, count) in postings {
                let idx = doc_idx as usize;
                if idx >= n {
                    eyre::bail!("hybrid index snapshot posting out of bounds");
                }
                decoded.push((idx, count));
            }
            inverted.insert(term, decoded);
        }
        let mut index = Self {
            inverted,
            doc_lengths,
            total_len,
            avg_dl: 0.0,
            ids: snapshot.ids,
            id_to_slot,
            hnsw,
            has_embedding: snapshot.has_embedding,
            dimension,
            dimension_mismatches: 0,
            mismatch_logged: false,
            tombstoned_vectors,
            tombstoned_docs,
        };
        index.recompute_avg_dl();
        Ok(index)
    }

    pub(crate) fn set_hnsw(&mut self, hnsw: Hnsw<'static, f32, DistCosine>) {
        self.hnsw = Some(hnsw);
    }

    pub(crate) fn has_live_embeddings(&self) -> bool {
        self.ids
            .iter()
            .zip(&self.has_embedding)
            .any(|(id, &has)| !id.is_empty() && has)
    }

    /// Insertion-ordered `(id, has_vector)` pairs, tombstones as empty ids.
    /// This is the manifest a persisted graph needs: HNSW point ids are the
    /// positions in this list.
    pub(crate) fn layout(&self) -> Vec<(String, bool)> {
        self.ids
            .iter()
            .cloned()
            .zip(self.has_embedding.iter().copied())
            .collect()
    }

    /// Write the HNSW graph and its vectors to `dir/<basename>.hnsw.{graph,data}`.
    /// Returns `false` when the index holds no vectors (nothing written).
    pub(crate) fn dump_hnsw(&self, dir: &std::path::Path, basename: &str) -> eyre::Result<bool> {
        let Some(hnsw) = &self.hnsw else {
            return Ok(false);
        };
        std::fs::create_dir_all(dir)?;
        hnsw.file_dump(dir, basename)
            .map_err(|e| eyre::eyre!("hnsw dump failed: {e}"))?;
        Ok(true)
    }

    /// Reload a graph written by [`Self::dump_hnsw`].
    ///
    /// `hnsw_rs` ties the reloaded graph's lifetime to its loader, so the
    /// loader is leaked once per open; a store opens once per process.
    pub(crate) fn load_hnsw(
        dir: &std::path::Path,
        basename: &str,
    ) -> eyre::Result<Hnsw<'static, f32, DistCosine>> {
        let io: &'static mut hnsw_rs::hnswio::HnswIo =
            Box::leak(Box::new(hnsw_rs::hnswio::HnswIo::new(dir, basename)));
        io.load_hnsw::<f32, DistCosine>()
            .map_err(|e| eyre::eyre!("hnsw reload failed: {e}"))
    }

    /// Adopt a reloaded graph for an index rebuilt (BM25 side) in the same
    /// layout: `layout` must be the exact `(id, has_vector)` sequence the
    /// graph was dumped with, so point ids line up with positions. The index
    /// must be empty.
    pub(crate) fn attach_hnsw_with(
        &mut self,
        hnsw: Hnsw<'static, f32, DistCosine>,
        layout: &[(String, bool)],
        mut write_text: impl FnMut(&str, &mut String),
    ) -> eyre::Result<()> {
        if !self.ids.is_empty() {
            eyre::bail!("attach_hnsw requires an empty index");
        }
        let n = layout.len();
        self.ids.reserve(n);
        self.doc_lengths.reserve(n);
        self.has_embedding.reserve(n);
        self.id_to_slot.reserve(n);
        self.inverted.reserve(n.saturating_mul(4));
        let mut text_buf = String::with_capacity(256);
        let mut lower_buf = String::with_capacity(256);
        let mut token_spans = Vec::with_capacity(64);
        for (id, has_vector) in layout {
            let has_vector = *has_vector;
            if id.is_empty() {
                self.ids.push(String::new());
                self.doc_lengths.push(0);
                self.has_embedding.push(has_vector);
                self.tombstoned_docs += 1;
                if has_vector {
                    self.tombstoned_vectors += 1;
                }
                continue;
            }
            if !self.id_to_slot.contains_key(id.as_str()) {
                write_text(id, &mut text_buf);
                self.index_bm25_doc(id, &text_buf, &mut lower_buf, &mut token_spans);
                self.has_embedding.push(has_vector);
            } else if let Some(&idx) = self.id_to_slot.get(id.as_str()) {
                self.has_embedding[idx] = has_vector;
            }
        }
        self.recompute_avg_dl();
        self.hnsw = Some(hnsw);
        Ok(())
    }

    /// Tombstone an entry by clearing its ID so search skips it, and update
    /// BM25 `doc_lengths`/`total_len`/`avg_dl` over the remaining live docs.
    /// Returns true if the episode was found and removed.
    pub(crate) fn remove(&mut self, episode_id: &str) -> bool {
        let Some(pos) = self.id_to_slot.remove(episode_id) else {
            return false;
        };
        self.ids[pos].clear();
        self.total_len = self.total_len.saturating_sub(self.doc_lengths[pos]);
        self.doc_lengths[pos] = 0;
        self.tombstoned_docs += 1;
        if self.has_embedding[pos] {
            self.tombstoned_vectors += 1;
        }
        self.recompute_avg_dl();
        true
    }

    /// Add an embedding to an existing document (by episode_id).
    /// Returns false if the episode_id is not found or dimension mismatches.
    pub(crate) fn add_embedding(&mut self, episode_id: &str, embedding: &[f32]) -> bool {
        if embedding.len() != self.dimension {
            tracing::warn!(
                "embedding dimension mismatch for {episode_id}: got {}, index expects {} — \
                 vector dropped (check embedding model vs index dimension)",
                embedding.len(),
                self.dimension
            );
            return false;
        }
        let Some(&doc_idx) = self.id_to_slot.get(episode_id) else {
            return false;
        };
        if self.has_embedding[doc_idx] {
            return true;
        }
        let Some(normalized) = l2_normalize(embedding) else {
            return false;
        };
        if self.live_vector_points() >= HNSW_CAPACITY {
            tracing::warn!(
                "HNSW index at capacity ({HNSW_CAPACITY}), skipping vector insert for {episode_id} (BM25 retained)"
            );
            return false;
        }
        self.has_embedding[doc_idx] = true;
        self.ensure_hnsw().insert((&normalized, doc_idx));
        true
    }

    /// Search the index and return per-modality score breakdowns.
    ///
    /// Exposes the underlying BM25 and vector similarity scores separately so
    /// downstream gates can be modality-aware. This lets callers admit a strong
    /// single-modality match (e.g. an older episode without a stored embedding,
    /// scoring 1.0 on BM25 but 0.0 on vector similarity) that would otherwise
    /// be down-weighted by `DEFAULT_BM25_WEIGHT` / `DEFAULT_VECTOR_WEIGHT` —
    /// useful for the agent loop's "Relevant Past Experiences" similarity gate
    /// that must not strand keyword-perfect matches (NEW-06 follow-up).
    pub(crate) fn search_scored(
        &self,
        query_text: &str,
        query_embedding: Option<&[f32]>,
        limit: usize,
    ) -> Vec<(String, HybridScore)> {
        self.search_scored_filtered(query_text, query_embedding, limit, None)
    }

    /// Like [`Self::search_scored`] but applies a `min_best_modality`
    /// floor on every candidate's [`HybridScore::best_modality`] BEFORE
    /// the `combined`-rank truncation to `limit`.
    ///
    /// Without this pre-truncation floor, a memory store containing
    /// `limit` or more sub-threshold vector-only matches will crowd out
    /// a high-`best_modality` low-`combined` candidate (e.g. a
    /// keyword-perfect older episode where `combined = bm25_weight *
    /// 1.0 ≈ 0.30` falls below a mid-tier `combined = vector_weight *
    /// 0.54 ≈ 0.378`). Codex P2 (PR #1195 review round 2) flagged that
    /// the agent's previous over-fetch-by-4× workaround was just a
    /// numeric band-aid: any store large enough to hold 4× sub-threshold
    /// vector hits would still strand the BM25 winner.
    ///
    /// The floor is applied INSIDE the index where the full per-modality
    /// breakdown is available for ALL candidates that contributed in
    /// either modality (not just the top-`limit`-by-combined). This
    /// guarantees that if ANY candidate in the index clears the floor,
    /// it survives into the returned set (subject to `limit`).
    ///
    /// `min_best_modality == None` matches [`Self::search_scored`]
    /// semantics exactly.
    pub(crate) fn search_scored_filtered(
        &self,
        query_text: &str,
        query_embedding: Option<&[f32]>,
        limit: usize,
        min_best_modality: Option<f32>,
    ) -> Vec<(String, HybridScore)> {
        if self.ids.is_empty() {
            return Vec::new();
        }
        let bm25_pool = bm25_fetch_count(limit, min_best_modality);
        let vector_pool = bm25_pool.min(HNSW_CAPACITY);
        let bm25_scores = self.bm25_score(query_text, bm25_pool);

        let valid_query_emb = query_embedding
            .filter(|e| e.len() == self.dimension)
            .and_then(l2_normalize);
        let mut vector_scores: HashMap<usize, f32> = match (&valid_query_emb, &self.hnsw) {
            (Some(normalized), Some(hnsw)) => {
                let ef = hnsw_ef_search(vector_pool, self.live_vector_points());
                hnsw.search(normalized, vector_pool, ef)
                    .into_iter()
                    .map(|n| (n.d_id, (1.0 - n.distance).max(0.0)))
                    .collect()
            }
            _ => HashMap::new(),
        };

        let has_vectors = !vector_scores.is_empty();
        let make_score = |bm25: f32, vector: f32| HybridScore {
            combined: if has_vectors {
                DEFAULT_VECTOR_WEIGHT * vector + DEFAULT_BM25_WEIGHT * bm25
            } else {
                bm25
            },
            bm25,
            vector,
        };
        let mut scored = Vec::with_capacity(bm25_scores.len() + vector_scores.len());
        let mut push_if_ok = |idx: usize, score: HybridScore| {
            if !self.ids[idx].is_empty()
                && min_best_modality.is_none_or(|floor| score.best_modality() >= floor)
            {
                scored.push((idx, score));
            }
        };
        for (idx, bm25) in bm25_scores {
            let vector = if has_vectors {
                vector_scores.remove(&idx).unwrap_or(0.0)
            } else {
                0.0
            };
            push_if_ok(idx, make_score(bm25, vector));
        }
        for (idx, vector) in vector_scores {
            push_if_ok(idx, make_score(0.0, vector));
        }

        scored.sort_by(|a, b| {
            b.1.combined
                .partial_cmp(&a.1.combined)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        scored.truncate(limit);
        scored
            .into_iter()
            .map(|(idx, score)| (self.ids[idx].clone(), score))
            .collect()
    }

    /// Compute BM25 scores for a query, returning top candidates.
    fn bm25_score(&self, query: &str, limit: usize) -> Vec<(usize, f32)> {
        let live_docs = self.live_docs();
        if limit == 0 || live_docs == 0 || self.avg_dl <= 0.0 {
            return Vec::new();
        }
        let mut lower_buf = String::new();
        lowercase_into(query, &mut lower_buf);
        let mut postings_list: Vec<&[(usize, u32)]> = Vec::new();
        let mut matched_postings = 0usize;
        for_each_bm25_token(&lower_buf, |s, e| {
            let token = &lower_buf[s..e];
            if let Some(postings) = self.inverted.get(token) {
                matched_postings += postings.len();
                postings_list.push(postings.as_slice());
            }
        });
        if matched_postings == 0 {
            return Vec::new();
        }
        let n = live_docs as f64;
        let n_docs = self.doc_lengths.len();
        let mut result: Vec<(usize, f64)> = if matched_postings >= n_docs / DENSE_ACCUM_DIVISOR {
            let mut acc = vec![0.0f64; n_docs];
            let mut touched = Vec::with_capacity(matched_postings.min(n_docs));
            self.walk_bm25_postings(&postings_list, n, |idx, delta| {
                if acc[idx] == 0.0 {
                    touched.push(idx);
                }
                acc[idx] += delta;
            });
            touched.into_iter().map(|idx| (idx, acc[idx])).collect()
        } else {
            let mut scores = HashMap::with_capacity(matched_postings.min(n_docs));
            self.walk_bm25_postings(&postings_list, n, |idx, delta| {
                *scores.entry(idx).or_default() += delta;
            });
            scores.into_iter().collect()
        };

        let max_score = result.iter().map(|&(_, s)| s).fold(0.0f64, f64::max);
        if max_score < 1e-10 {
            return Vec::new();
        }
        if result.len() > limit {
            result.select_nth_unstable_by(limit - 1, |a, b| {
                b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal)
            });
            result.truncate(limit);
        }
        let inv_max = 1.0 / max_score;
        result
            .into_iter()
            .map(|(idx, score)| (idx, (score * inv_max) as f32))
            .collect()
    }

    #[inline(always)]
    fn walk_bm25_postings(
        &self,
        postings_list: &[&[(usize, u32)]],
        n: f64,
        mut add: impl FnMut(usize, f64),
    ) {
        let no_tombstones = self.tombstoned_docs == 0;
        let k1_one_minus_b = BM25_K1 * (1.0 - BM25_B);
        let k1_b_inv_avg = BM25_K1 * BM25_B / self.avg_dl;
        for &postings in postings_list {
            let df = if no_tombstones {
                postings.len()
            } else {
                postings
                    .iter()
                    .filter(|&&(idx, _)| !self.ids[idx].is_empty())
                    .count()
            } as f64;
            if df == 0.0 {
                continue;
            }
            let idf_k = ((n - df + 0.5) / (df + 0.5) + 1.0).ln() * (BM25_K1 + 1.0);
            for &(doc_idx, raw_tf) in postings {
                if !no_tombstones && self.ids[doc_idx].is_empty() {
                    continue;
                }
                let tf_d = raw_tf as f64;
                let denom = tf_d + k1_one_minus_b + k1_b_inv_avg * self.doc_lengths[doc_idx] as f64;
                add(doc_idx, idf_k * tf_d / denom);
            }
        }
    }
}

fn lowercase_into(text: &str, buf: &mut String) {
    buf.clear();
    if text.is_ascii() {
        buf.push_str(text);
        buf.make_ascii_lowercase();
    } else {
        for c in text.chars() {
            buf.extend(c.to_lowercase());
        }
    }
}

#[inline]
fn is_cjk_char(c: char) -> bool {
    matches!(
        c as u32,
        0x3040..=0x30FF // Hiragana & Katakana
            | 0x3400..=0x4DBF // CJK Unified Ideographs Extension A
            | 0x4E00..=0x9FFF // CJK Unified Ideographs
            | 0xAC00..=0xD7AF // Hangul Syllables
            | 0xF900..=0xFAFF // CJK Compatibility Ideographs
    )
}

/// Tokenize already-lowercased text into `(start_byte, end_byte)` spans for BM25:
/// - Non-CJK alphanumeric runs emit whole words of at least 2 bytes.
/// - CJK runs emit overlapping 2-char bigrams (or the single char for a 1-char run)
///   so unsegmented Chinese/Japanese/Korean phrases match natural sub-queries.
fn for_each_bm25_token(lower: &str, mut emit: impl FnMut(usize, usize)) {
    let mut word_start: Option<usize> = None;
    let mut cjk_starts: Vec<usize> = Vec::new();
    let flush_word = |start: &mut Option<usize>, end: usize, emit: &mut dyn FnMut(usize, usize)| {
        if let Some(s) = start.take()
            && end - s >= 2
        {
            emit(s, end);
        }
    };
    let flush_cjk = |starts: &mut Vec<usize>, end: usize, emit: &mut dyn FnMut(usize, usize)| {
        match starts.len() {
            0 => {}
            1 => emit(starts[0], end),
            n => {
                for i in 0..(n - 1) {
                    let b_end = if i + 2 < n { starts[i + 2] } else { end };
                    emit(starts[i], b_end);
                }
            }
        }
        starts.clear();
    };
    for (i, ch) in lower.char_indices() {
        if !ch.is_alphanumeric() {
            flush_word(&mut word_start, i, &mut emit);
            flush_cjk(&mut cjk_starts, i, &mut emit);
        } else if is_cjk_char(ch) {
            flush_word(&mut word_start, i, &mut emit);
            cjk_starts.push(i);
        } else {
            flush_cjk(&mut cjk_starts, i, &mut emit);
            if word_start.is_none() {
                word_start = Some(i);
            }
        }
    }
    let end = lower.len();
    flush_word(&mut word_start, end, &mut emit);
    flush_cjk(&mut cjk_starts, end, &mut emit);
}

/// L2-normalize a vector (required for cosine distance).
/// Returns `None` for zero/near-zero vectors that cannot be meaningfully normalized.
fn l2_normalize(v: &[f32]) -> Option<Vec<f32>> {
    let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    (norm >= f32::EPSILON).then(|| v.iter().map(|x| x / norm).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bm25_matches_cjk_subqueries_and_mixed_ascii() {
        let mut idx = HybridIndex::new(0);
        idx.insert(
            "ep:oasp",
            "2026-12-12 OASP 长尾超时排查\n根因是 Nginx proxy_read_timeout 60s",
            None,
        );
        idx.insert(
            "bank:dr-lin",
            "Dr. Lin (林博士)\n华为昇腾集群排错专用端口 18443",
            None,
        );
        idx.insert(
            "bank:xinglan",
            "星澜出版 (Xinglan Press)\n强制印刷标准 PDF/X-4 出血 3.5mm",
            None,
        );

        let hits_timeout = idx.search_scored("长尾超时", None, 5);
        assert_eq!(
            hits_timeout.first().map(|(id, _)| id.as_str()),
            Some("ep:oasp")
        );

        let hits_lin = idx.search_scored("林博士 昇腾", None, 5);
        assert_eq!(
            hits_lin.first().map(|(id, _)| id.as_str()),
            Some("bank:dr-lin")
        );

        let hits_xinglan = idx.search_scored("星澜出版", None, 5);
        assert_eq!(
            hits_xinglan.first().map(|(id, _)| id.as_str()),
            Some("bank:xinglan")
        );

        let hits_port = idx.search_scored("18443", None, 5);
        assert_eq!(
            hits_port.first().map(|(id, _)| id.as_str()),
            Some("bank:dr-lin")
        );
    }
}
