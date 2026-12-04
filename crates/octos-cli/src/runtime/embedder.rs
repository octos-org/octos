//! Embedding provider construction shared across runtime bootstrap and CLI commands.
//!
//! Extracted out of `commands/chat.rs` so `runtime/` never depends upward on
//! `crate::commands::`.

use std::sync::Arc;

use octos_llm::{EmbeddingProvider, OpenAIEmbedder};

use crate::config::Config;

/// Create an embedding provider from config using the default resolved `data_dir`.
pub(crate) fn create_embedder(config: &Config) -> Option<Arc<dyn EmbeddingProvider>> {
    let data_dir = octos_services::config_context::resolve_config_context(None).data_dir;
    create_embedder_in(config, &data_dir)
}

/// Async-runtime wrapper for provider construction. The bundled model is lazy,
/// but an explicit custom GGUF still needs eager native-dimension discovery;
/// keep that llama load/context creation off Tokio's async workers.
pub(crate) async fn create_embedder_async(config: &Config) -> Option<Arc<dyn EmbeddingProvider>> {
    let config = config.clone();
    match tokio::task::spawn_blocking(move || create_embedder(&config)).await {
        Ok(provider) => provider,
        Err(error) => {
            tracing::error!(%error, "failed to join embedding provider construction");
            None
        }
    }
}

/// [`create_embedder`] for an explicit data dir (where the default model lives).
pub(crate) fn create_embedder_in(
    config: &Config,
    data_dir: &std::path::Path,
) -> Option<Arc<dyn EmbeddingProvider>> {
    let bundled_default;
    let cfg = match config.embedding.as_ref() {
        Some(cfg) => cfg,
        None => {
            if !cfg!(feature = "embed-llama") {
                return None;
            }
            bundled_default = crate::config::EmbeddingConfig {
                provider: "llamacpp".to_string(),
                api_key_env: None,
                base_url: None,
                model: None,
                dimensions: None,
                model_path: None,
                auto_download: None,
            };
            &bundled_default
        }
    };

    // In-process llama.cpp GGUF provider (every platform, feature `embed-llama`).
    // `provider = "llamacpp"` + `model_path = "<file.gguf>"`; `dimensions`
    // truncates the output via Matryoshka (MRL). Unlike the MLX provider below
    // this is NOT Apple-only, and it runs any GGUF embedding model rather than
    // one hand-ported architecture — with a CPU backend that is a legitimate
    // choice, not a fallback.
    if cfg.provider.eq_ignore_ascii_case("llamacpp") || cfg.provider.eq_ignore_ascii_case("llama") {
        #[cfg(feature = "embed-llama")]
        {
            // Explicit path wins; otherwise the bundled default model,
            // provisioned under the data dir on first use.
            let configured = cfg.model_path.as_deref().or(cfg.model.as_deref());
            let resolved: String = match configured {
                Some(p) => p.to_string(),
                None => {
                    let download = crate::embed_model::downloads_allowed(cfg.auto_download);
                    let status = crate::embed_model::model_status(data_dir);
                    if status.complete {
                        status.path.to_string_lossy().into_owned()
                    } else if download {
                        // Session/profile bootstrap must not wait for the 334 MB
                        // model. Recall starts keyword-only and backfills when ready.
                        crate::embed_model::spawn_default_model_download(data_dir, true);
                        return Some(Arc::new(
                            crate::embed_model::DeferredEmbeddingProvider::new(
                                data_dir.to_path_buf(),
                            ),
                        ));
                    } else {
                        tracing::warn!(
                            path = %status.path.display(),
                            "default embedding model unavailable; memory search runs keyword-only"
                        );
                        return None;
                    }
                }
            };
            let path = resolved.as_str();
            // Offload everything when built with an accelerator; the CPU build
            // ignores this.
            let n_gpu_layers = if cfg!(any(
                feature = "embed-llama-metal",
                feature = "embed-llama-cuda"
            )) {
                99
            } else {
                0
            };
            // The bundled model has a known native width, so profile bootstrap
            // can size its index without loading 334 MiB of weights. Explicit
            // custom GGUFs retain eager construction because their native width
            // is not knowable from this config; both paths share cached weights.
            let mut e = if configured.is_none() {
                octos_embed_llama::LlamaEmbedder::from_model_file_lazy(
                    path,
                    n_gpu_layers,
                    crate::embed_model::DEFAULT_MODEL_NATIVE_DIM,
                )
            } else {
                match octos_embed_llama::LlamaEmbedder::from_model_file(path, n_gpu_layers) {
                    Ok(e) => e,
                    Err(err) => {
                        tracing::error!(%err, model_path = %path, "failed to load llama.cpp embedder");
                        return None;
                    }
                }
            };
            if let Some(d) = cfg.dimensions {
                e = e.with_output_dim(d as usize);
            }
            tracing::info!(
                model_path = %path,
                dimension = e.dimension(),
                n_gpu_layers,
                initialized = e.is_initialized(),
                "configured in-process llama.cpp embedder"
            );
            return Some(Arc::new(e));
        }
        #[cfg(not(feature = "embed-llama"))]
        {
            let _ = data_dir;
            tracing::warn!(
                "embedding.provider=\"llamacpp\" needs a build with `--features embed-llama`; \
                 ignoring and disabling embeddings"
            );
            return None;
        }
    }

    // `provider = "mlx"` was the Apple-Silicon-only in-process backend. It has
    // been replaced by `"llamacpp"` above, which is cross-platform and measured
    // at parity or better. Fail LOUDLY rather than falling through to the
    // remote-provider path below, where "mlx" would be treated as an API
    // provider name and produce a baffling credential error.
    if cfg.provider.eq_ignore_ascii_case("mlx") {
        tracing::error!(
            "embedding.provider=\"mlx\" has been removed — use \"llamacpp\" with a \
             .gguf `model_path`. NOTE: the two backends' vectors are not \
             interchangeable (~0.96-0.99 cosine), so stored episode embeddings \
             must be regenerated after switching; until then recall degrades to \
             BM25-only for those episodes."
        );
        return None;
    }

    // `api_key_env` was declared on EmbeddingConfig but never honored —
    // it wins over the provider-default var name, resolving through the
    // SAME credential chain as every other key (auth store, env_vars +
    // keychain, process env), so `octos auth login` / config-stored keys
    // keep working (codex P2).
    let key = config
        .get_api_key_with_env(&cfg.provider, cfg.api_key_env.as_deref())
        .ok()?;
    let mut e = OpenAIEmbedder::new(key);
    if let Some(ref url) = cfg.base_url {
        e = e.with_base_url(url);
    } else if !cfg.provider.eq_ignore_ascii_case("openai") {
        // A non-openai provider without an explicit base_url falls back to
        // the registry's default endpoint — otherwise the request goes to
        // api.openai.com with the other provider's key/model (codex R8).
        if let Some(url) =
            octos_llm::registry::lookup(&cfg.provider).and_then(|e| e.default_base_url)
        {
            e = e.with_base_url(url);
        }
    }
    if let Some(ref model) = cfg.model {
        e = e.with_model(model);
    }
    if let Some(dimensions) = cfg.dimensions {
        if dimensions as usize != octos_memory::EPISODIC_INDEX_DIMENSION {
            tracing::warn!(
                dimensions,
                index = octos_memory::EPISODIC_INDEX_DIMENSION,
                "embedding.dimensions differs from the episodic index dimension — \
                 vectors will be dropped to BM25-only"
            );
        }
        e = e.with_dimensions(dimensions);
    } else if let Some(model) = cfg.model.as_deref() {
        // Auto-pin to the index dimension ONLY for families known to
        // accept the OpenAI-standard `dimensions` field (OpenAI 3-series;
        // DashScope text-embedding-v3/v4, natively 1024-d). Models that
        // reject the field (ada-002) keep the legacy request shape; for
        // families we can't classify, warn loudly instead of degrading
        // silently — the native size is unknown and non-1536 vectors are
        // dropped to BM25-only.
        // Exactly the families verified to accept `dimensions: 1536`:
        // OpenAI 3-series (native 1536/3072, truncation supported) and
        // DashScope text-embedding-v4 (64–2048, verified live). v3 caps
        // below 1536 and would error — it falls to the warn path.
        let supports_dimensions =
            model.starts_with("text-embedding-3") || model == "text-embedding-v4";
        if supports_dimensions {
            tracing::info!(
                model = %e.model(),
                pinned = octos_memory::EPISODIC_INDEX_DIMENSION,
                "pinning custom embedding model to the episodic index dimension"
            );
            e = e.with_dimensions(octos_memory::EPISODIC_INDEX_DIMENSION as u32);
        } else {
            tracing::warn!(
                model = %e.model(),
                index = octos_memory::EPISODIC_INDEX_DIMENSION,
                "custom embedding model without `dimensions`: native size unknown — \
                 vectors that are not index-sized will be dropped to BM25-only; set \
                 embedding.dimensions if the provider supports it"
            );
        }
    }
    Some(Arc::new(e))
}
