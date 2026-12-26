//! Pure-Rust local embedding inference engine for Octos (zero C++/CMake, `deny(unsafe_code)`).
//!
//! Runs `EmbeddingGemma-300M` GGUF weights directly in-process via a compact
//! pure-Rust bidirectional Transformer (`gguf.rs` + `tokenizer.rs` + `gemma.rs`),
//! replacing the heavyweight `llama.cpp` CMake dependency from 2.x while remaining
//! file-compatible with `~/.octos/models/embeddinggemma-300M-Q8_0.gguf`.

mod gemma;
mod gguf;
mod tokenizer;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use async_trait::async_trait;
use eyre::{Result, eyre};
use octos_llm::{EmbeddingPriority, EmbeddingProvider, OpenAIEmbedder};

use crate::gemma::GemmaEmbeddingModel;

/// Asymmetric task prefixes trained into EmbeddingGemma (`config_sentence_transformers.json`).
pub const QUERY_PROMPT: &str = "task: search result | query: ";
pub const DOC_PROMPT: &str = "title: none | text: ";

/// Default GGUF filename discovered under `<data_dir>/models/` or `~/.octos/models/`.
pub const DEFAULT_MODEL_FILENAME: &str = "embeddinggemma-300M-Q8_0.gguf";

/// Default Matryoshka output dimension matching `octos_memory::DEFAULT_RECALL_DIMENSION`.
pub const DEFAULT_OUTPUT_DIM: usize = 256;

/// L2-normalize a vector in place.
pub fn l2_normalize(v: &mut [f32]) {
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm < f32::EPSILON {
        return;
    }
    for x in v.iter_mut() {
        *x /= norm;
    }
}

/// Truncate an embedding to `out` Matryoshka dimensions and re-normalize.
pub fn mrl_truncate(v: Vec<f32>, out: usize) -> Vec<f32> {
    if out == 0 || out >= v.len() {
        return v;
    }
    let head = &v[..out];
    let norm = head.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-9);
    head.iter().map(|x| x / norm).collect()
}

/// Apply EmbeddingGemma's asymmetric query/document task prefix.
pub fn with_prompt(text: &str, is_query: bool) -> String {
    if is_query {
        format!("{QUERY_PROMPT}{text}")
    } else {
        format!("{DOC_PROMPT}{text}")
    }
}

/// Process-wide single-flight cache so multiple profiles / sessions share one loaded model.
fn shared_model(path: &Path) -> Result<Arc<GemmaEmbeddingModel>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, Arc<GemmaEmbeddingModel>>>> = OnceLock::new();
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let mut map = CACHE
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = map.get(&canonical) {
        return Ok(existing.clone());
    }
    tracing::info!(path = %canonical.display(), "loading pure-Rust EmbeddingGemma model");
    let model = Arc::new(GemmaEmbeddingModel::load(&canonical)?);
    map.insert(canonical, model.clone());
    Ok(model)
}

/// Pure-Rust in-process GGUF embedder implementing [`EmbeddingProvider`].
///
/// Loads weights lazily on the first embedding call so short-lived CLI commands
/// that never touch semantic recall pay zero load time or RAM.
#[derive(Clone, Debug)]
pub struct LocalEmbedder {
    model_path: PathBuf,
    output_dim: usize,
}

impl LocalEmbedder {
    /// Create a lazy embedder pointing at `model_path` with [`DEFAULT_OUTPUT_DIM`] (256).
    pub fn new(model_path: impl Into<PathBuf>) -> Self {
        let output_dim = std::env::var("OCTOS_EMBEDDING_DIMENSIONS")
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .filter(|&d| d > 0)
            .unwrap_or(DEFAULT_OUTPUT_DIM);
        Self {
            model_path: model_path.into(),
            output_dim,
        }
    }

    /// Override the Matryoshka output dimension (e.g. `256`, `512`, or `768`).
    pub fn with_dimension(mut self, dim: usize) -> Self {
        if dim > 0 {
            self.output_dim = dim;
        }
        self
    }

    /// Discover a local EmbeddingGemma GGUF from:
    /// 1. `OCTOS_EMBEDDING_MODEL_PATH` (explicit override; set to `"none"` / `"off"` to disable)
    /// 2. `<data_dir>/models/embeddinggemma-300M-Q8_0.gguf`
    /// 3. `~/.octos/models/embeddinggemma-300M-Q8_0.gguf`
    pub fn discover(data_dir: &Path) -> Option<Self> {
        if let Ok(raw) = std::env::var("OCTOS_EMBEDDING_MODEL_PATH") {
            let trimmed = raw.trim();
            if trimmed.eq_ignore_ascii_case("none") || trimmed.eq_ignore_ascii_case("off") {
                return None;
            }
            if !trimmed.is_empty() {
                let p = PathBuf::from(trimmed);
                return p.is_file().then(|| Self::new(p));
            }
        }
        let local = data_dir.join("models").join(DEFAULT_MODEL_FILENAME);
        if local.is_file() {
            return Some(Self::new(local));
        }
        if let Some(home) = dirs::home_dir() {
            let global = home
                .join(".octos")
                .join("models")
                .join(DEFAULT_MODEL_FILENAME);
            if global.is_file() {
                return Some(Self::new(global));
            }
        }
        None
    }

    pub fn model_path(&self) -> &Path {
        &self.model_path
    }

    /// Synchronous embedding helper for direct callers and tests.
    pub fn embed_texts_blocking(&self, texts: &[&str], is_query: bool) -> Result<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let model = shared_model(&self.model_path)?;
        let out_dim = self.output_dim.min(model.native_dim());
        let mut results = Vec::with_capacity(texts.len());
        for &text in texts {
            let prompted = with_prompt(text, is_query);
            results.push(model.embed_one(&prompted, out_dim)?);
        }
        Ok(results)
    }
}

#[async_trait]
impl EmbeddingProvider for LocalEmbedder {
    async fn embed(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
        self.embed_with_priority(texts, EmbeddingPriority::Foreground)
            .await
    }

    async fn embed_with_priority(
        &self,
        texts: &[&str],
        priority: EmbeddingPriority,
    ) -> Result<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        // Foreground = search query; Background = document/episode ingest.
        let is_query = matches!(priority, EmbeddingPriority::Foreground);
        let owned: Vec<String> = texts.iter().map(|t| (*t).to_owned()).collect();
        let this = self.clone();
        tokio::task::spawn_blocking(move || {
            let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
            this.embed_texts_blocking(&refs, is_query)
        })
        .await
        .map_err(|e| eyre!("local embedding task failed: {e}"))?
    }

    fn dimension(&self) -> usize {
        self.output_dim
    }

    fn provider_id(&self) -> String {
        let stem = self
            .model_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("embeddinggemma");
        format!("local/{stem}")
    }

    fn is_in_process(&self) -> bool {
        true
    }

    fn is_ready(&self) -> bool {
        self.model_path.is_file()
    }
}

/// Resolve the active embedding provider for `data_dir`:
/// Explicit model paths take priority, including a disabled or missing model.
/// Without an override, prefer configured HTTP embeddings over auto-discovery.
pub fn default_embedder(data_dir: &Path) -> Option<Arc<dyn EmbeddingProvider>> {
    if let Some(path) = std::env::var_os("OCTOS_EMBEDDING_MODEL_PATH") {
        let path = path.to_str()?.trim();
        if !path.is_empty() {
            return LocalEmbedder::discover(data_dir)
                .map(|e| Arc::new(e) as Arc<dyn EmbeddingProvider>);
        }
    }
    if let Some(remote) = OpenAIEmbedder::from_env() {
        return Some(Arc::new(remote));
    }
    LocalEmbedder::discover(data_dir).map(|local| Arc::new(local) as Arc<dyn EmbeddingProvider>)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_model_path_never_falls_back_to_http() {
        const CHILD: &str = "OCTOS_TEST_EMBED_ROUTE";
        if let Ok(case) = std::env::var(CHILD) {
            let provider = default_embedder(Path::new("."));
            match case.as_str() {
                "local" => assert!(provider.unwrap().is_in_process()),
                "http" => assert!(!provider.unwrap().is_in_process()),
                _ => assert!(provider.is_none()),
            }
            return;
        }
        let exe = std::env::current_exe().unwrap();
        for (case, path) in [
            ("local", exe.as_path()),
            ("missing", Path::new("missing-test-model.gguf")),
            ("disabled", Path::new("off")),
            ("http", Path::new("")),
        ] {
            let status = std::process::Command::new(&exe)
                .args([
                    "--exact",
                    "tests::explicit_model_path_never_falls_back_to_http",
                ])
                .env(CHILD, case)
                .env("OCTOS_EMBEDDING_MODEL_PATH", path)
                .env("OCTOS_EMBEDDING_API_KEY", "test-only")
                .env("OCTOS_EMBEDDING_BASE_URL", "http://127.0.0.1:1")
                .status()
                .unwrap();
            assert!(status.success(), "{case}");
        }
    }

    fn cosine(a: &[f32], b: &[f32]) -> f32 {
        a.iter().zip(b.iter()).map(|(x, y)| x * y).sum()
    }

    #[test]
    fn prompt_and_mrl_helpers_behave_as_expected() {
        assert_eq!(
            with_prompt("hello", true),
            "task: search result | query: hello"
        );
        assert_eq!(with_prompt("hello", false), "title: none | text: hello");
        let mut v = vec![3.0f32, 4.0, 0.0, 0.0];
        l2_normalize(&mut v);
        assert!((v[0] - 0.6).abs() < 1e-6);
        assert!((v[1] - 0.8).abs() < 1e-6);
        let t = mrl_truncate(vec![3.0, 4.0, 10.0, 20.0], 2);
        assert_eq!(t.len(), 2);
        assert!((t[0] - 0.6).abs() < 1e-6);
    }

    /// Runs against the real local `embeddinggemma-300M-Q8_0.gguf` when present.
    #[test]
    #[ignore = "requires local ~/.octos/models/embeddinggemma-300M-Q8_0.gguf"]
    fn real_embeddinggemma_semantic_similarity_and_speed() {
        let home = dirs::home_dir().unwrap();
        let path = home.join(".octos/models").join(DEFAULT_MODEL_FILENAME);
        assert!(path.is_file(), "missing {}", path.display());

        let embedder = LocalEmbedder::new(&path).with_dimension(256);
        let t_load = std::time::Instant::now();
        let docs = [
            "2026-12-12 OASP 长尾超时排查\n根因是 Nginx 反向代理 proxy_read_timeout 60s 截断长尾推理流；修复方案改为 600s 并开启 15s SSE 心跳。",
            "2026-12-14 CJK 字体嵌入体积优化\n开启 krilla 子集化后 6 版报纸 PDF 从 42MB 降到 2.1MB。",
            "星澜出版 VIP print publishing client: PDF/X-4, 3.5mm bleed, JapanColor2001Coated.icc",
            "Dr. Lin (林博士): Ascend 910B cluster architect, port 18443, quantization oQ4e-mtp-v2",
        ];
        let doc_vecs = embedder.embed_texts_blocking(&docs, false).unwrap();
        let load_and_4docs = t_load.elapsed();

        let t_q = std::time::Instant::now();
        // Zero-keyword-overlap Chinese semantic queries!
        let queries = [
            "上次线上网关长请求断链是怎么修好的？",
            "印刷文件体积太大怎么压缩变小的？",
            "Who manages the Huawei NPU quantization setup?",
        ];
        let q_vecs = embedder.embed_texts_blocking(&queries, true).unwrap();
        let q_elapsed = t_q.elapsed();

        println!(
            "Load + 4 docs: {:?} | 3 queries: {:?} ({:?}/query)",
            load_and_4docs,
            q_elapsed,
            q_elapsed / 3
        );
        for (qi, q) in queries.iter().enumerate() {
            let sims: Vec<f32> = doc_vecs.iter().map(|d| cosine(&q_vecs[qi], d)).collect();
            println!("Query `{q}` -> sims = {:?}", sims);
        }

        // Query 0 (gateway disconnect) MUST rank Doc 0 (Nginx proxy_read_timeout) #1!
        let s0: Vec<f32> = doc_vecs.iter().map(|d| cosine(&q_vecs[0], d)).collect();
        assert!(s0[0] > s0[1] && s0[0] > s0[2] && s0[0] > s0[3], "s0={s0:?}");

        // Query 1 (compressing large print files) MUST rank Doc 1 (PDF 42MB -> 2.1MB) #1!
        let s1: Vec<f32> = doc_vecs.iter().map(|d| cosine(&q_vecs[1], d)).collect();
        assert!(s1[1] > s1[0] && s1[1] > s1[2] && s1[1] > s1[3], "s1={s1:?}");

        // Query 2 (English cross-lingual query for Huawei NPU) MUST rank Doc 3 (Dr. Lin) #1!
        let s2: Vec<f32> = doc_vecs.iter().map(|d| cosine(&q_vecs[2], d)).collect();
        assert!(s2[3] > s2[0] && s2[3] > s2[1] && s2[3] > s2[2], "s2={s2:?}");
    }
}
