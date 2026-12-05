//! Hybrid search index: BM25 text search + HNSW vector similarity.

use std::collections::HashMap;

use hnsw_rs::prelude::*;

/// Hybrid search index combining BM25 keyword search with HNSW vector similarity.
pub struct HybridIndex {
    /// BM25 inverted index: term -> [(doc_idx, raw_term_count)]
    inverted: HashMap<String, Vec<(usize, u32)>>,
    /// Document lengths (number of tokens per doc)
    doc_lengths: Vec<usize>,
    /// Running total of all document lengths (avoids O(n) recomputation)
    total_len: usize,
    /// Average document length
    avg_dl: f64,
    /// Episode IDs in insertion order
    ids: Vec<String>,
    /// O(1) lookup from live episode ID -> slot index in `ids`/`doc_lengths`/`has_embedding`.
    id_to_slot: HashMap<String, usize>,
    /// HNSW vector index (None when no embeddings stored)
    hnsw: Option<Hnsw<'static, f32, DistCosine>>,
    /// Which docs have embeddings (by index)
    has_embedding: Vec<bool>,
    /// Expected vector dimension.
    dimension: usize,
    /// Weight for vector similarity in hybrid scoring (0.0-1.0).
    vector_weight: f32,
    /// Weight for BM25 text relevance in hybrid scoring (0.0-1.0).
    bm25_weight: f32,
    /// Vectors rejected because their width did not match [`Self::dimension`].
    ///
    /// Counted rather than logged per occurrence: the store's open path
    /// re-inserts EVERY persisted episode, so after an embedding-model change a
    /// per-episode warning meant one line per episode at boot. Thousands of
    /// identical warnings are easier to miss than one, and log truncation can
    /// eat the lot. [`Self::insert`] warns once, then counts.
    dimension_mismatches: usize,
    /// Whether the first mismatch has already been logged.
    mismatch_logged: bool,
    /// Vector-bearing entries tombstoned by [`Self::remove`]. Their HNSW
    /// points stay in the graph (hnsw_rs cannot delete), so capacity checks
    /// count `hnsw_points - tombstoned_vectors` and the owner compacts by
    /// rebuilding once tombstones pile up.
    tombstoned_vectors: usize,
    /// All entries tombstoned by [`Self::remove`] (with or without a vector);
    /// their BM25 postings stay until a rebuild.
    tombstoned_docs: usize,
}

/// How much of the index is actually reachable by vector search.
///
/// The failure this exists to surface is invisible at query time: a vector
/// whose width does not match the index is dropped and that episode silently
/// falls back to BM25-only recall. Nothing about the search result says so — it
/// is just quietly worse. This makes the state queryable so a health check can
/// report it instead of leaving it to be inferred from log archaeology.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VectorCoverage {
    /// Documents in the index (including BM25-only ones).
    pub total: usize,
    /// Documents that made it into the HNSW vector index.
    pub vectorized: usize,
    /// Vectors rejected for a width mismatch since this index was built.
    pub dimension_mismatches: usize,
    /// The width this index accepts.
    pub dimension: usize,
}

impl VectorCoverage {
    /// Fraction of documents reachable by vector search, `0.0..=1.0`.
    /// An empty index reports `1.0` — nothing is missing.
    pub fn ratio(&self) -> f64 {
        if self.total == 0 {
            return 1.0;
        }
        self.vectorized as f64 / self.total as f64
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

/// Per-modality score breakdown returned by [`HybridIndex::search_scored`].
///
/// `combined` is the same weighted-sum score [`HybridIndex::search`] would
/// return — preserved here so the caller can keep using the existing
/// ranking semantics (operator-configured `with_weights` still controls
/// ranking). `bm25` and `vector` expose the underlying per-modality
/// similarity in `[0, 1]` so downstream gates can be modality-aware,
/// admitting a strong single-modality match (e.g. a keyword-perfect
/// episode without a stored embedding) that the combined score would
/// down-weight below the gate.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HybridScore {
    /// Weighted-sum score in `[0, 1]`, matching the documented
    /// semantics of [`HybridIndex::search`].
    pub combined: f32,
    /// Normalized BM25 score in `[0, 1]`. `0.0` means the document did
    /// not match any query keyword.
    pub bm25: f32,
    /// Cosine similarity in `[0, 1]`. `0.0` means either the document
    /// has no embedding, the query has no embedding, or the embeddings
    /// are orthogonal.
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
pub(crate) const FLOOR_PREFILTER_POOL: usize = HNSW_CAPACITY;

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

/// Compute the vector per-modality candidate pool size for a single
/// `search_scored_filtered` call. Always saturated at `HNSW_CAPACITY`
/// because the HNSW index can never hold more docs than that —
/// asking for more is wasted work (codex P2 round 5).
fn vector_fetch_count(limit: usize, min_best_modality: Option<f32>) -> usize {
    bm25_fetch_count(limit, min_best_modality).min(HNSW_CAPACITY)
}

/// Minimum tombstones before automatic index compaction is recommended.
const COMPACT_MIN_TOMBSTONES: usize = 64;
/// Minimum HNSW `ef_search` floor for small candidate pools.
const HNSW_MIN_EF_SEARCH: usize = 30;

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
    pub fn new(dimension: usize) -> Self {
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
            vector_weight: DEFAULT_VECTOR_WEIGHT,
            bm25_weight: DEFAULT_BM25_WEIGHT,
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

    /// True when tombstones have accumulated past the compaction threshold
    /// (at least 64 tombstones and >25% of live vectors or live docs).
    pub fn needs_compaction(&self) -> bool {
        let vectors_bloated = self.tombstoned_vectors >= COMPACT_MIN_TOMBSTONES
            && self.tombstoned_vectors * 4 > self.live_vector_points().max(1);
        let postings_bloated = self.tombstoned_docs >= COMPACT_MIN_TOMBSTONES
            && self.tombstoned_docs * 4 > self.live_docs().max(1);
        vectors_bloated || postings_bloated
    }

    /// Returns true if no documents have been indexed.
    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    /// Total number of documents inserted into the index (including
    /// tombstoned ones — the BM25 inverted index still has them).
    ///
    /// Returned to callers like
    /// [`crate::store::EpisodeStore::find_relevant_filtered`] that need
    /// to size an inner-fetch pool exhaustively. Because BM25-only
    /// inserts continue beyond `HNSW_CAPACITY` (HNSW gracefully
    /// degrades to BM25-only insertion), the BM25 inverted index can
    /// outgrow the HNSW graph; callers MUST NOT assume the corpus
    /// size is capped at `HNSW_CAPACITY`.
    /// Snapshot of how much of this index is reachable by vector search.
    ///
    /// `len()` counts DOCUMENTS; this counts how many of them actually carry a
    /// vector, which is the number that degrades silently when the embedding
    /// model and the index disagree.
    pub fn vector_coverage(&self) -> VectorCoverage {
        VectorCoverage {
            total: self.ids.iter().filter(|id| !id.is_empty()).count(),
            vectorized: self
                .has_embedding
                .iter()
                .zip(&self.ids)
                .filter(|(has, id)| **has && !id.is_empty())
                .count(),
            dimension_mismatches: self.dimension_mismatches,
            dimension: self.dimension,
        }
    }

    pub fn len(&self) -> usize {
        self.ids.len()
    }

    /// Set custom hybrid scoring weights. Weights should sum to 1.0.
    pub fn with_weights(mut self, vector_weight: f32, bm25_weight: f32) -> Self {
        self.vector_weight = vector_weight;
        self.bm25_weight = bm25_weight;
        self
    }

    /// Insert a document with optional embedding.
    pub fn insert(&mut self, episode_id: &str, text: &str, embedding: Option<&[f32]>) {
        // O(1) dedup: skip if already indexed (#110)
        if self.id_to_slot.contains_key(episode_id) {
            return; // Already indexed
        }

        // HNSW capacity gate. Count actual HNSW points (parity with
        // `add_embedding`), not total indexed docs: BM25-only and tombstoned
        // docs occupy `ids` without occupying HNSW slots, so a doc-count gate
        // would silently stop vectorizing every new episode once the store
        // passes 10k docs even with an empty vector index.
        // Live points only: a tombstoned entry's point stays in the graph
        // but must not count against the budget, or every update of an
        // existing record would burn a slot for good.
        let hnsw_points = self.live_vector_points();
        let at_capacity = hnsw_points >= HNSW_CAPACITY;
        // Capacity warnings only concern inserts that would actually touch
        // HNSW — a BM25-only insert neither consumes nor is affected by
        // vector-slot pressure.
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

        let doc_idx = self.ids.len();
        self.ids.push(episode_id.to_string());
        self.id_to_slot.insert(episode_id.to_string(), doc_idx);

        // Tokenize and build inverted index
        let tokens = tokenize(text);
        self.doc_lengths.push(tokens.len());

        // Update avg_dl incrementally over live documents only (O(1))
        self.total_len += tokens.len();
        self.recompute_avg_dl();

        // Count term frequencies (store raw counts for BM25, #101)
        let mut tf_map: HashMap<&str, u32> = HashMap::new();
        for token in &tokens {
            *tf_map.entry(token.as_str()).or_default() += 1;
        }

        for (term, count) in tf_map {
            self.inverted
                .entry(term.to_string())
                .or_default()
                .push((doc_idx, count));
        }

        // Insert embedding into HNSW if provided, dimension matches, and not at capacity
        if let Some(e) = embedding
            && e.len() != self.dimension
        {
            // Warn on the FIRST mismatch only, then count. The store's open
            // path re-inserts every persisted episode, so warning per
            // occurrence produced one line per episode after a model change.
            // `vector_coverage()` reports the total; the store logs a summary
            // once its rebuild finishes.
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
        let valid_emb = embedding.filter(|e| e.len() == self.dimension);
        let normalized = valid_emb.and_then(l2_normalize);
        let can_insert_hnsw = normalized.is_some() && !at_capacity;
        self.has_embedding.push(can_insert_hnsw);
        if can_insert_hnsw {
            let normalized = normalized.unwrap();
            let hnsw = self.hnsw.get_or_insert_with(|| {
                Hnsw::new(
                    HNSW_MAX_NB_CONNECTION,
                    HNSW_CAPACITY,
                    HNSW_MAX_LAYER,
                    HNSW_EF_CONSTRUCTION,
                    DistCosine,
                )
            });
            hnsw.insert((&normalized, doc_idx));
        }
    }

    /// Whether `id` is indexed (not tombstoned) and carries a vector.
    pub(crate) fn has_vector(&self, id: &str) -> bool {
        self.id_to_slot
            .get(id)
            .is_some_and(|&i| self.has_embedding[i])
    }

    /// Points currently held by the HNSW graph (tombstones included).
    pub(crate) fn hnsw_points(&self) -> usize {
        self.hnsw.as_ref().map(|h| h.get_nb_point()).unwrap_or(0)
    }

    /// Graph points that still belong to a live (non-tombstoned) entry.
    pub(crate) fn live_vector_points(&self) -> usize {
        self.hnsw_points().saturating_sub(self.tombstoned_vectors)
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

    /// Insertion-ordered `(id, has_vector)` pairs, tombstones as empty ids.
    /// This is the manifest a persisted graph needs: HNSW point ids are the
    /// positions in this list.
    pub fn layout(&self) -> Vec<(String, bool)> {
        self.ids
            .iter()
            .cloned()
            .zip(self.has_embedding.iter().copied())
            .collect()
    }

    /// Write the HNSW graph and its vectors to `dir/<basename>.hnsw.{graph,data}`.
    /// Returns `false` when the index holds no vectors (nothing written).
    pub fn dump_hnsw(&self, dir: &std::path::Path, basename: &str) -> eyre::Result<bool> {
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
    pub fn load_hnsw(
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
    pub fn attach_hnsw(
        &mut self,
        hnsw: Hnsw<'static, f32, DistCosine>,
        layout: &[(String, bool)],
        text_of: impl Fn(&str) -> Option<String>,
    ) -> eyre::Result<()> {
        if !self.ids.is_empty() {
            eyre::bail!("attach_hnsw requires an empty index");
        }
        for (id, has_vector) in layout {
            if id.is_empty() {
                // Tombstone: keep the slot so later positions still line up,
                // and keep counting its graph point as dead capacity.
                self.ids.push(String::new());
                self.doc_lengths.push(0);
                self.has_embedding.push(*has_vector);
                self.tombstoned_docs += 1;
                if *has_vector {
                    self.tombstoned_vectors += 1;
                }
                continue;
            }
            let text = text_of(id).unwrap_or_default();
            self.insert(id, &text, None);
            let idx = self.ids.len() - 1;
            self.has_embedding[idx] = *has_vector;
        }
        self.recompute_avg_dl();
        self.hnsw = Some(hnsw);
        Ok(())
    }

    /// Tombstone an entry by clearing its ID so search skips it, and update
    /// BM25 `doc_lengths`/`total_len`/`avg_dl` over the remaining live docs.
    /// Returns true if the episode was found and removed.
    pub fn remove(&mut self, episode_id: &str) -> bool {
        if let Some(pos) = self.id_to_slot.remove(episode_id) {
            self.ids[pos].clear(); // tombstone — HNSW indices stay stable
            self.total_len = self.total_len.saturating_sub(self.doc_lengths[pos]);
            self.doc_lengths[pos] = 0;
            self.tombstoned_docs += 1;
            if self.has_embedding[pos] {
                self.tombstoned_vectors += 1;
            }
            self.recompute_avg_dl();
            true
        } else {
            false
        }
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
            return true; // already has one
        }

        let Some(normalized) = l2_normalize(embedding) else {
            return false; // zero vector cannot be indexed
        };

        // Enforce HNSW_CAPACITY here too (parity with `insert`).
        // Without this, `add_embedding` could grow the HNSW past its
        // nominal capacity (the underlying `hnsw_rs` treats
        // max_elements as a reservation hint, not a hard cap), which
        // codex P2 round 6 flagged as a regression vector for the new
        // `vector_fetch_count.min(HNSW_CAPACITY)` saturation: if HNSW
        // contained more than HNSW_CAPACITY points, the saturated
        // fetch would silently omit them. The strict cap restores the
        // invariant `hnsw.get_nb_point() <= HNSW_CAPACITY` so the
        // saturation rule is correct.
        let hnsw_full = self.live_vector_points() >= HNSW_CAPACITY;
        if hnsw_full {
            tracing::warn!(
                "HNSW index at capacity ({HNSW_CAPACITY}), skipping vector insert for {episode_id} (BM25 retained)"
            );
            // Leave `has_embedding[doc_idx]` as false so BM25-only
            // recall still works and a future rebuild can pick this
            // doc up.
            return false;
        }

        self.has_embedding[doc_idx] = true;
        let hnsw = self.hnsw.get_or_insert_with(|| {
            Hnsw::new(
                HNSW_MAX_NB_CONNECTION,
                HNSW_CAPACITY,
                HNSW_MAX_LAYER,
                HNSW_EF_CONSTRUCTION,
                DistCosine,
            )
        });
        hnsw.insert((&normalized, doc_idx));
        true
    }

    /// Search the index, returning (episode_id, score) pairs sorted by descending score.
    pub fn search(
        &self,
        query_text: &str,
        query_embedding: Option<&[f32]>,
        limit: usize,
    ) -> Vec<(String, f32)> {
        if self.ids.is_empty() {
            return Vec::new();
        }

        let fetch_count = limit * 4;

        // BM25 scores
        let bm25_scores = self.bm25_score(query_text, fetch_count);

        // Vector scores (skip if dimension mismatches)
        let valid_query_emb = query_embedding
            .filter(|e| e.len() == self.dimension)
            .and_then(l2_normalize);
        let vector_scores: HashMap<usize, f32> = match (&valid_query_emb, &self.hnsw) {
            (Some(normalized), Some(hnsw)) => {
                let ef = hnsw_ef_search(fetch_count, self.live_vector_points());
                let neighbors = hnsw.search(normalized, fetch_count, ef);
                let mut scores: HashMap<usize, f32> = HashMap::new();
                for n in neighbors {
                    // DistCosine returns 1 - cos_sim, so similarity = 1 - distance
                    let sim: f32 = 1.0 - n.distance;
                    scores.insert(n.d_id, sim.max(0.0));
                }
                scores
            }
            _ => HashMap::new(),
        };

        // Merge scores
        let has_vectors = !vector_scores.is_empty();
        let mut combined: HashMap<usize, f32> = HashMap::new();

        if has_vectors {
            for (&idx, &score) in &vector_scores {
                *combined.entry(idx).or_default() += self.vector_weight * score;
            }
            for (&idx, &score) in &bm25_scores {
                *combined.entry(idx).or_default() += self.bm25_weight * score;
            }
        } else {
            // BM25 only
            for (&idx, &score) in &bm25_scores {
                combined.insert(idx, score);
            }
        }

        let mut results: Vec<(String, f32)> = combined
            .into_iter()
            .filter(|(idx, _)| !self.ids[*idx].is_empty()) // skip tombstoned
            .map(|(idx, score)| (self.ids[idx].clone(), score))
            .collect();

        results.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        results.truncate(limit);
        results
    }

    /// Search the index and return per-modality score breakdowns.
    ///
    /// Like [`Self::search`] but exposes the underlying BM25 and vector
    /// similarity scores separately so downstream gates can be
    /// modality-aware. This lets callers admit a strong single-modality
    /// match (e.g. an older episode without a stored embedding, scoring
    /// 1.0 on BM25 but 0.0 on vector similarity) that would otherwise be
    /// down-weighted by the configured `bm25_weight` / `vector_weight`
    /// — useful for the agent loop's "Relevant Past Experiences"
    /// similarity gate that must not strand keyword-perfect matches
    /// (NEW-06 follow-up).
    ///
    /// Ranking still uses the same configured weighted sum as
    /// [`Self::search`] — this method only adds the per-modality
    /// breakdown so callers can gate independently from ranking.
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

        // When a floor is supplied, decouple the per-modality
        // candidate pool from `limit` so the floor isn't restricted
        // to the top-`limit*4` of either modality. Codex P2 round 3
        // flagged that the standard `limit * 4` pool can still hide a
        // hybrid-strong candidate (moderate-but-floor-passing in both
        // BM25 and vector) outside both per-modality top-N pools.
        // See `FLOOR_PREFILTER_POOL` for the structural rationale.
        //
        // Per-modality candidate pool sizes — see free helpers above
        // for the per-channel rationale (BM25 may need >10_000 for
        // large-`limit` floored exports; HNSW is always saturated at
        // HNSW_CAPACITY because it cannot hold more docs).
        let bm25_pool = bm25_fetch_count(limit, min_best_modality);
        let vector_pool = vector_fetch_count(limit, min_best_modality);

        let bm25_scores = self.bm25_score(query_text, bm25_pool);

        let valid_query_emb = query_embedding
            .filter(|e| e.len() == self.dimension)
            .and_then(l2_normalize);
        let vector_scores: HashMap<usize, f32> = match (&valid_query_emb, &self.hnsw) {
            (Some(normalized), Some(hnsw)) => {
                let ef = hnsw_ef_search(vector_pool, self.live_vector_points());
                let neighbors = hnsw.search(normalized, vector_pool, ef);
                let mut scores: HashMap<usize, f32> = HashMap::new();
                for n in neighbors {
                    let sim: f32 = 1.0 - n.distance;
                    scores.insert(n.d_id, sim.max(0.0));
                }
                scores
            }
            _ => HashMap::new(),
        };

        let has_vectors = !vector_scores.is_empty();
        // Collect every doc that contributed in either modality.
        let mut docs: std::collections::HashSet<usize> = std::collections::HashSet::new();
        docs.extend(bm25_scores.keys().copied());
        docs.extend(vector_scores.keys().copied());

        let mut results: Vec<(String, HybridScore)> = docs
            .into_iter()
            .filter(|idx| !self.ids[*idx].is_empty()) // skip tombstoned
            .map(|idx| {
                let bm25 = bm25_scores.get(&idx).copied().unwrap_or(0.0);
                let vector = vector_scores.get(&idx).copied().unwrap_or(0.0);
                // The "combined" score below preserves the documented
                // weighted-sum ranking semantics from `search()` so
                // operator-configured `with_weights` still controls
                // ranking. BM25-only candidates are skipped from the
                // combined score when no vector results exist so the
                // BM25-only branch (`has_vectors == false`) matches
                // `search()` exactly.
                let combined = if has_vectors {
                    self.vector_weight * vector + self.bm25_weight * bm25
                } else {
                    bm25
                };
                (
                    self.ids[idx].clone(),
                    HybridScore {
                        combined,
                        bm25,
                        vector,
                    },
                )
            })
            // Modality-aware floor — applied BEFORE truncation so a
            // high-`best_modality` low-`combined` candidate isn't
            // crowded out by sub-threshold combined-rank hits.
            .filter(|(_, score)| match min_best_modality {
                Some(floor) => score.best_modality() >= floor,
                None => true,
            })
            .collect();

        results.sort_by(|a, b| {
            b.1.combined
                .partial_cmp(&a.1.combined)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        results.truncate(limit);
        results
    }

    /// Compute BM25 scores for a query, returning top candidates.
    fn bm25_score(&self, query: &str, limit: usize) -> HashMap<usize, f32> {
        let live_docs = self.live_docs();
        if limit == 0 || live_docs == 0 || self.avg_dl <= 0.0 {
            return HashMap::new();
        }
        let query_tokens = tokenize(query);
        let n = live_docs as f64;

        // How many postings this query will walk. Drives both the accumulator
        // strategy below and its pre-sizing.
        let matched_postings: usize = query_tokens
            .iter()
            .filter_map(|t| self.inverted.get(t.as_str()))
            .map(Vec::len)
            .sum();
        let n_docs = self.doc_lengths.len();

        // Per-posting BM25 term contribution. Always strictly positive: the idf
        // log argument exceeds 1 for every df <= n, and tf >= 1. The dense path
        // relies on that to detect first touch.
        let contribution = |doc_idx: usize, raw_tf: u32, idf: f64| -> f64 {
            let dl = self.doc_lengths[doc_idx] as f64;
            let tf_d = raw_tf as f64;
            let numerator = tf_d * (BM25_K1 + 1.0);
            let denominator = tf_d + BM25_K1 * (1.0 - BM25_B + BM25_B * dl / self.avg_dl);
            idf * numerator / denominator
        };

        // Choose the accumulator by how much of the corpus the query touches.
        //
        // Hashing every posting dominates once a query hits a large share of the
        // corpus — which this tokenizer makes routine, since it strips no
        // stopwords and so `the` carries df ~= n. A dense buffer removes hashing
        // entirely at the cost of one O(n) clear. For a selective query that
        // clear would be pure overhead (it can exceed the whole search), so
        // sparse queries stay on the map.
        let mut result: Vec<(usize, f64)> = if matched_postings >= n_docs / DENSE_ACCUM_DIVISOR {
            let mut acc = vec![0.0f64; n_docs];
            let mut touched: Vec<usize> = Vec::with_capacity(matched_postings.min(n_docs));
            for token in &query_tokens {
                if let Some(postings) = self.inverted.get(token.as_str()) {
                    let df = postings
                        .iter()
                        .filter(|&&(idx, _)| !self.ids[idx].is_empty())
                        .count() as f64;
                    if df == 0.0 {
                        continue;
                    }
                    let idf = ((n - df + 0.5) / (df + 0.5) + 1.0).ln();
                    for &(doc_idx, raw_tf) in postings {
                        if self.ids[doc_idx].is_empty() {
                            continue;
                        }
                        if acc[doc_idx] == 0.0 {
                            touched.push(doc_idx);
                        }
                        acc[doc_idx] += contribution(doc_idx, raw_tf, idf);
                    }
                }
            }
            touched.into_iter().map(|idx| (idx, acc[idx])).collect()
        } else {
            let mut scores: HashMap<usize, f64> =
                HashMap::with_capacity(matched_postings.min(n_docs));
            for token in &query_tokens {
                if let Some(postings) = self.inverted.get(token.as_str()) {
                    let df = postings
                        .iter()
                        .filter(|&&(idx, _)| !self.ids[idx].is_empty())
                        .count() as f64;
                    if df == 0.0 {
                        continue;
                    }
                    let idf = ((n - df + 0.5) / (df + 0.5) + 1.0).ln();
                    for &(doc_idx, raw_tf) in postings {
                        if self.ids[doc_idx].is_empty() {
                            continue;
                        }
                        *scores.entry(doc_idx).or_default() += contribution(doc_idx, raw_tf, idf);
                    }
                }
            }
            scores.into_iter().collect()
        };

        // Normalize to [0, 1]. Use epsilon to avoid amplifying noise from near-zero scores.
        let max_score = result.iter().map(|&(_, s)| s).fold(0.0f64, f64::max);
        if max_score < 1e-10 {
            return HashMap::new();
        }

        // Partition the top `limit` in O(matches) instead of sorting every matched
        // document. A single high-df term can match the whole corpus, which made
        // the old full sort the dominant cost of a lexical query. The return type
        // is a `HashMap`, so ordering within the retained set is not part of the
        // contract — only *which* candidates survive — and no sort is needed.
        if result.len() > limit {
            result.select_nth_unstable_by(limit - 1, by_score_desc);
            result.truncate(limit);
        }

        result
            .into_iter()
            .map(|(idx, score)| (idx, (score / max_score) as f32))
            .collect()
    }
}

/// Descending order by BM25 score, with NaN treated as equal.
fn by_score_desc(a: &(usize, f64), b: &(usize, f64)) -> std::cmp::Ordering {
    b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal)
}

/// Tokenize text: lowercase, split on non-alphanumeric, filter tokens < 2 chars.
fn tokenize(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| s.len() >= 2)
        .map(String::from)
        .collect()
}

/// L2-normalize a vector (required for cosine distance).
/// Returns `None` for zero/near-zero vectors that cannot be meaningfully normalized.
fn l2_normalize(v: &[f32]) -> Option<Vec<f32>> {
    let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm < f32::EPSILON {
        return None;
    }
    Some(v.iter().map(|x| x / norm).collect())
}

#[cfg(test)]
mod t14_hybrid_index_tests {
    use super::*;

    #[test]
    fn t14_remove_restores_exact_bm25_avg_dl_and_excludes_tombstones() {
        let mut idx = HybridIndex::new(4);
        idx.insert("doc-a", "alpha beta", None);
        idx.insert("doc-b", "gamma delta epsilon zeta eta theta", None);
        assert!(
            (idx.avg_dl - 4.0).abs() < 1e-9,
            "initial avg_dl={}",
            idx.avg_dl
        );

        assert!(idx.remove("doc-b"));
        assert_eq!(idx.live_docs(), 1);
        assert!(
            (idx.avg_dl - 2.0).abs() < 1e-9,
            "avg_dl must reflect only live docs after remove, got {}",
            idx.avg_dl
        );
        assert_eq!(idx.total_len, 2);

        // Removing the last doc must yield avg_dl == 0.0 and safe empty search.
        assert!(idx.remove("doc-a"));
        assert_eq!(idx.live_docs(), 0);
        assert_eq!(idx.avg_dl, 0.0);
        assert!(idx.search("alpha", None, 5).is_empty());
    }

    #[test]
    fn t14_linear_insert_2000_docs_dedups_and_flags_compaction() {
        let mut idx = HybridIndex::new(4);
        for i in 0..2000 {
            idx.insert(
                &format!("ep-{i}"),
                &format!("episode body number {i}"),
                None,
            );
        }
        // Duplicate inserts are ignored in O(1) via id_to_slot.
        for i in 0..500 {
            idx.insert(&format!("ep-{i}"), "duplicate body ignored", None);
        }
        assert_eq!(idx.len(), 2000);
        assert_eq!(idx.live_docs(), 2000);
        assert!(!idx.needs_compaction());

        // Tombstone >25% of live docs (>= 64) and verify needs_compaction trips.
        for i in 0..500 {
            assert!(idx.remove(&format!("ep-{i}")));
        }
        assert_eq!(idx.live_docs(), 1500);
        assert!(idx.needs_compaction());
    }

    #[test]
    fn t14_hnsw_ef_search_scales_with_candidate_pool() {
        assert_eq!(hnsw_ef_search(12, 100), 30);
        assert_eq!(hnsw_ef_search(200, 500), 200);
        assert_eq!(hnsw_ef_search(10_000, 120), 120);
        assert_eq!(hnsw_ef_search(50_000, 10_000), HNSW_CAPACITY);
    }
}
