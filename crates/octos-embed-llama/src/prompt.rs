//! Prompt prefixes and post-pooling vector math.
//!
//! Kept outside the `embed-llama` feature gate: this is plain arithmetic and
//! string handling with no llama.cpp dependency, so a normal
//! `cargo test --workspace` exercises it everywhere.

/// EmbeddingGemma's task prefixes, from `config_sentence_transformers.json`.
/// They are prepended as PLAIN TEXT before tokenization, and the model was
/// trained with them — dropping them measurably degrades retrieval, so they are
/// not optional decoration.
///
/// Asymmetric by design: a query and the document it should match get different
/// prefixes.
pub const QUERY_PROMPT: &str = "task: search result | query: ";
pub const DOC_PROMPT: &str = "title: none | text: ";

/// Truncate an embedding to `out` dims and renormalize — Matryoshka (MRL).
///
/// EmbeddingGemma is trained so that a prefix of the vector is itself a valid
/// (weaker) embedding, which lets the index trade recall for memory. A no-op
/// when `out >= len`.
pub fn mrl_truncate(v: Vec<f32>, out: usize) -> Vec<f32> {
    if out >= v.len() {
        return v;
    }
    let head = &v[..out];
    let norm = head.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-9);
    head.iter().map(|x| x / norm).collect()
}

/// L2-normalize in place-ish, returning a unit vector.
///
/// llama.cpp's mean pooling does NOT normalize — `llama_get_embeddings_seq`
/// hands back the raw pooled vector. EmbeddingGemma's SentenceTransformers
/// pipeline ends in a `Normalize` module, so skipping this would leave cosine
/// similarity subtly wrong against a normalized index.
pub fn l2_normalize(v: &mut [f32]) {
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm < f32::EPSILON {
        return;
    }
    for x in v.iter_mut() {
        *x /= norm;
    }
}

/// Apply the task prefix for the role being embedded.
pub fn with_prompt(text: &str, is_query: bool) -> String {
    if is_query {
        format!("{QUERY_PROMPT}{text}")
    } else {
        format!("{DOC_PROMPT}{text}")
    }
}

/// Group sequence indices into batches bounded by BOTH a sequence count and a
/// total-token budget.
///
/// The token budget is the load-bearing one: llama.cpp decodes a batch into a
/// single context, so the batch's combined token count must fit `n_ctx`. Sizing
/// the context for `max_batch` full-length sequences instead would allocate a KV
/// cache for tens of thousands of tokens that real inputs never use.
///
/// Indices are ordered by length first, so each batch packs texts of similar
/// size and a lone long document does not drag short ones into a big padded
/// batch. A sequence longer than `token_budget` still gets its own group rather
/// than being dropped — the caller truncates to the model limit beforehand.
pub fn batch_plan(lens: &[usize], max_batch: usize, token_budget: usize) -> Vec<Vec<usize>> {
    let max_batch = max_batch.max(1);
    let token_budget = token_budget.max(1);

    let mut order: Vec<usize> = (0..lens.len()).collect();
    order.sort_by_key(|&i| (lens[i], i));

    let mut groups: Vec<Vec<usize>> = Vec::new();
    let mut current: Vec<usize> = Vec::new();
    let mut current_tokens = 0usize;

    for i in order {
        let would_exceed = current_tokens + lens[i] > token_budget;
        if !current.is_empty() && (current.len() >= max_batch || would_exceed) {
            groups.push(std::mem::take(&mut current));
            current_tokens = 0;
        }
        current_tokens += lens[i];
        current.push(i);
    }
    if !current.is_empty() {
        groups.push(current);
    }
    groups
}
