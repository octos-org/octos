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
use eyre::{Result, WrapErr, eyre};
use octos_llm::{EmbeddingPriority, EmbeddingProvider, OpenAIEmbedder};
use serde::{Deserialize, Serialize};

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

/// Embedding provider selection in `<data_dir>/config.json` (`"embedding.provider"`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EmbeddingMode {
    /// Use remote/local HTTP if configured, else auto-discover local GGUF, else BM25-only.
    #[default]
    Auto,
    /// Force in-process pure-Rust GGUF inference (`EmbeddingGemma`).
    Local,
    /// Force OpenAI-compatible HTTP `/v1/embeddings` (OpenAI, DashScope, Ollama, vLLM).
    Openai,
    /// Explicitly disable semantic vectors (BM25-only).
    #[serde(alias = "off", alias = "disabled")]
    None,
}

impl EmbeddingMode {
    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "local" => Some(Self::Local),
            "openai" | "http" | "remote" => Some(Self::Openai),
            "none" | "off" | "disabled" => Some(Self::None),
            _ => None,
        }
    }
}

/// Optional `"embedding"` section in `<data_dir>/config.json`.
///
/// Environment variables (`OCTOS_EMBEDDING_*`) override values loaded from `config.json`.
/// Plaintext API keys are intentionally not accepted in `config.json`; set `api_key_env`
/// to the environment variable name holding the key instead.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct EmbeddingConfig {
    pub provider: EmbeddingMode,
    pub model_path: Option<String>,
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub api_key_env: Option<String>,
    pub dimensions: Option<u32>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ConfigFileWrapper {
    embedding: EmbeddingConfig,
}

/// Read the optional `"embedding"` section from `<data_dir>/config.json`.
/// Returns `EmbeddingConfig::default()` when `config.json` does not exist.
pub fn load_embedding_config(data_dir: &Path) -> Result<EmbeddingConfig> {
    let path = data_dir.join("config.json");
    let raw = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(EmbeddingConfig::default());
        }
        Err(err) => {
            return Err(err).wrap_err_with(|| format!("failed to read {}", path.display()));
        }
    };
    let wrapper: ConfigFileWrapper = serde_json::from_slice(&raw)
        .wrap_err_with(|| format!("invalid embedding config in {}", path.display()))?;
    Ok(wrapper.embedding)
}

fn expand_tilde(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\"))
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(raw)
}

fn non_empty(opt: Option<String>) -> Option<String> {
    opt.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn resolve_local_path(
    data_dir: &Path,
    env_path: Option<String>,
    cfg_path: Option<&str>,
) -> Option<PathBuf> {
    if let Some(raw) = env_path {
        if raw.eq_ignore_ascii_case("none") || raw.eq_ignore_ascii_case("off") {
            return None;
        }
        let p = expand_tilde(&raw);
        return p.is_file().then_some(p);
    }
    if let Some(raw) = cfg_path.map(str::trim).filter(|s| !s.is_empty()) {
        if raw.eq_ignore_ascii_case("none") || raw.eq_ignore_ascii_case("off") {
            return None;
        }
        let p = expand_tilde(raw);
        return p.is_file().then_some(p);
    }
    let local = data_dir.join("models").join(DEFAULT_MODEL_FILENAME);
    if local.is_file() {
        return Some(local);
    }
    if let Some(home) = dirs::home_dir() {
        let global = home
            .join(".octos")
            .join("models")
            .join(DEFAULT_MODEL_FILENAME);
        if global.is_file() {
            return Some(global);
        }
    }
    None
}

fn build_openai_embedder(
    cfg: &EmbeddingConfig,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<Arc<dyn EmbeddingProvider>> {
    let env_key = non_empty(env("OCTOS_EMBEDDING_API_KEY"));
    let cfg_key = cfg
        .api_key_env
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|var| non_empty(env(var)));
    let api_key = env_key.or(cfg_key);

    let base_url =
        non_empty(env("OCTOS_EMBEDDING_BASE_URL")).or_else(|| non_empty(cfg.base_url.clone()));

    if api_key.is_none() && base_url.is_none() {
        return None;
    }

    let mut embedder = OpenAIEmbedder::new(api_key.unwrap_or_default());
    if let Some(url) = base_url {
        embedder = embedder.with_base_url(url);
    }
    if let Some(model) =
        non_empty(env("OCTOS_EMBEDDING_MODEL")).or_else(|| non_empty(cfg.model.clone()))
    {
        embedder = embedder.with_model(model);
    }
    let dims = non_empty(env("OCTOS_EMBEDDING_DIMENSIONS"))
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|&d| d > 0)
        .or_else(|| cfg.dimensions.filter(|&d| d > 0));
    if let Some(d) = dims {
        embedder = embedder.with_dimensions(d);
    }
    Some(Arc::new(embedder))
}

fn build_local_embedder(
    data_dir: &Path,
    cfg: &EmbeddingConfig,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<Arc<dyn EmbeddingProvider>> {
    let env_path = non_empty(env("OCTOS_EMBEDDING_MODEL_PATH"));
    let path = resolve_local_path(data_dir, env_path, cfg.model_path.as_deref())?;
    let dim = non_empty(env("OCTOS_EMBEDDING_DIMENSIONS"))
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|&d| d > 0)
        .or_else(|| cfg.dimensions.map(|d| d as usize).filter(|&d| d > 0))
        .unwrap_or(DEFAULT_OUTPUT_DIM);
    Some(Arc::new(LocalEmbedder::new(path).with_dimension(dim)))
}

fn resolve_embedder_with_env(
    data_dir: &Path,
    cfg: &EmbeddingConfig,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<Arc<dyn EmbeddingProvider>> {
    let env_mode = match non_empty(env("OCTOS_EMBEDDING_PROVIDER")) {
        Some(raw) => {
            let Some(mode) = EmbeddingMode::parse(&raw) else {
                tracing::warn!("invalid OCTOS_EMBEDDING_PROVIDER, using lexical search");
                return None;
            };
            Some(mode)
        }
        None => None,
    };
    // A configured HTTP credential alone must not override a local or disabled route.
    let path_set = non_empty(env("OCTOS_EMBEDDING_MODEL_PATH")).is_some();
    let mode = match env_mode {
        Some(mode) => mode,
        None if path_set && cfg.provider != EmbeddingMode::None => EmbeddingMode::Local,
        None => cfg.provider,
    };
    match mode {
        EmbeddingMode::None => None,
        EmbeddingMode::Openai => build_openai_embedder(cfg, env),
        EmbeddingMode::Local => build_local_embedder(data_dir, cfg, env),
        EmbeddingMode::Auto if path_set || non_empty(cfg.model_path.clone()).is_some() => {
            build_local_embedder(data_dir, cfg, env)
        }
        EmbeddingMode::Auto => {
            build_openai_embedder(cfg, env).or_else(|| build_local_embedder(data_dir, cfg, env))
        }
    }
}

/// Resolve the active embedding provider from `OCTOS_EMBEDDING_*` env vars and
/// `<data_dir>/config.json`'s `"embedding"` section (env overrides file config).
pub fn resolve_embedder(data_dir: &Path) -> Result<Option<Arc<dyn EmbeddingProvider>>> {
    let cfg = load_embedding_config(data_dir)?;
    if ["OCTOS_EMBEDDING_PROVIDER", "OCTOS_EMBEDDING_MODEL_PATH"]
        .iter()
        .any(|key| std::env::var_os(key).is_some_and(|s| s.to_str().is_none()))
    {
        tracing::warn!("invalid embedding route encoding, using lexical search");
        return Ok(None);
    }
    Ok(resolve_embedder_with_env(data_dir, &cfg, &|k| {
        std::env::var(k).ok()
    }))
}

/// Use lexical search if the configured embedding route cannot be read.
pub fn default_embedder(data_dir: &Path) -> Option<Arc<dyn EmbeddingProvider>> {
    resolve_embedder(data_dir).unwrap_or_else(|_| {
        tracing::warn!("cannot read embedding configuration, using lexical search");
        None
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn invalid_provider_never_selects_http() {
        for provider in [EmbeddingMode::Auto, EmbeddingMode::Openai] {
            let cfg = EmbeddingConfig {
                provider,
                ..Default::default()
            };
            for (value, http) in [
                ("locla", false),
                ("non", false),
                ("  ", true),
                (" HTTP ", true),
                ("off", false),
            ] {
                let env = |key: &str| match key {
                    "OCTOS_EMBEDDING_PROVIDER" => Some(value.into()),
                    "OCTOS_EMBEDDING_BASE_URL" => Some("http://127.0.0.1:1".into()),
                    _ => None,
                };
                let selected = resolve_embedder_with_env(Path::new("."), &cfg, &env);
                assert_eq!(selected.is_some(), http, "{provider:?} / {value:?}");
            }
        }
    }

    #[test]
    fn config_json_modes_and_env_overrides_resolve_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let fake_gguf = dir.path().join("models").join("custom-gemma.gguf");
        std::fs::create_dir_all(fake_gguf.parent().unwrap()).unwrap();
        std::fs::write(&fake_gguf, b"GGUF").unwrap();

        let no_env = |_k: &str| None;

        // 1. provider = "none" disables vectors even if a local GGUF exists.
        std::fs::write(
            dir.path().join("config.json"),
            r#"{"embedding": {"provider": "none"}}"#,
        )
        .unwrap();
        let cfg = load_embedding_config(dir.path()).unwrap();
        assert!(resolve_embedder_with_env(dir.path(), &cfg, &no_env).is_none());

        // 2. provider = "local" honors custom model_path and dimensions.
        std::fs::write(
            dir.path().join("config.json"),
            serde_json::json!({
                "embedding": {
                    "provider": "local",
                    "model_path": fake_gguf.display().to_string(),
                    "dimensions": 512
                }
            })
            .to_string(),
        )
        .unwrap();
        let cfg = load_embedding_config(dir.path()).unwrap();
        let emb = resolve_embedder_with_env(dir.path(), &cfg, &no_env).unwrap();
        assert_eq!(emb.provider_id(), "local/custom-gemma");
        assert_eq!(emb.dimension(), 512);

        // 3. Env var OCTOS_EMBEDDING_PROVIDER=none overrides file provider="local".
        let env_none = |k: &str| (k == "OCTOS_EMBEDDING_PROVIDER").then(|| "none".to_string());
        assert!(resolve_embedder_with_env(dir.path(), &cfg, &env_none).is_none());

        // Only an explicit provider override switches a pinned local route to HTTP.
        let env_http = |k: &str| match k {
            "OCTOS_EMBEDDING_BASE_URL" => Some("http://127.0.0.1:11434/v1".into()),
            "OCTOS_EMBEDDING_MODEL" => Some("bge-m3".into()),
            "OCTOS_EMBEDDING_DIMENSIONS" => Some("1024".into()),
            _ => None,
        };
        assert!(
            resolve_embedder_with_env(dir.path(), &cfg, &env_http)
                .unwrap()
                .is_in_process()
        );
        let disabled = EmbeddingConfig {
            provider: EmbeddingMode::None,
            ..Default::default()
        };
        assert!(resolve_embedder_with_env(dir.path(), &disabled, &env_http).is_none());
        let override_http = |k: &str| {
            if k == "OCTOS_EMBEDDING_PROVIDER" {
                Some("http".into())
            } else {
                env_http(k)
            }
        };
        let emb = resolve_embedder_with_env(dir.path(), &cfg, &override_http).unwrap();
        assert_eq!(emb.provider_id(), "openai/bge-m3");
        assert_eq!(emb.dimension(), 1024);

        // 5. provider = "openai" in config.json reads api_key_env without plaintext keys.
        std::fs::write(
            dir.path().join("config.json"),
            r#"{
                "embedding": {
                    "provider": "openai",
                    "base_url": "https://dashscope.example/v1",
                    "model": "text-embedding-v4",
                    "api_key_env": "MY_EMBED_KEY",
                    "dimensions": 256
                }
            }"#,
        )
        .unwrap();
        let cfg = load_embedding_config(dir.path()).unwrap();
        let env_key = |k: &str| (k == "MY_EMBED_KEY").then(|| "secret-from-env".to_string());
        let emb = resolve_embedder_with_env(dir.path(), &cfg, &env_key).unwrap();
        assert_eq!(emb.provider_id(), "openai/text-embedding-v4");
        assert_eq!(emb.dimension(), 256);

        for path in [
            "off",
            "none",
            "missing-embed-model-test.gguf",
            fake_gguf.to_str().unwrap(),
        ] {
            let path_env = |k: &str| match k {
                "OCTOS_EMBEDDING_MODEL_PATH" => Some(path.to_owned()),
                "OCTOS_EMBEDDING_API_KEY" => Some("test-only".into()),
                _ => env_http(k),
            };
            let provider = resolve_embedder_with_env(dir.path(), &cfg, &path_env);
            if Path::new(path).is_file() {
                assert!(provider.unwrap().is_in_process());
            } else {
                assert!(provider.is_none());
            }
        }

        // 6. Env OCTOS_EMBEDDING_PROVIDER=local overrides file provider="openai".
        let env_force_local = |k: &str| match k {
            "OCTOS_EMBEDDING_PROVIDER" => Some("local".into()),
            "OCTOS_EMBEDDING_MODEL_PATH" => Some(fake_gguf.display().to_string()),
            _ => None,
        };
        let emb = resolve_embedder_with_env(dir.path(), &cfg, &env_force_local).unwrap();
        assert_eq!(emb.provider_id(), "local/custom-gemma");
        assert_eq!(emb.dimension(), 256);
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
