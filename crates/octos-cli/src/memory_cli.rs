//! CLI subcommand (`octos memory`) for inspecting, searching, staging, and consolidating core memory.

use std::path::Path;
use std::sync::Arc;

use clap::Subcommand;
use eyre::{Result, bail};
use octos_embed::default_embedder;
use octos_harness::MemoryHandle;
use octos_llm::{HttpProvider, LlmProvider, Protocol};
use octos_memory::{NoteKind, NoteOrigin, RecordKind, consolidate};
use octos_server::harness_backend::parse_protocol;
use octos_server::memory::profile_memory_data_dir;
use octos_store::Store;

#[derive(Debug, Subcommand)]
pub enum MemoryCommands {
    /// Show memory counts, bank entities, staging queue, and recall index stats.
    Status,
    /// List long-term MEMORY.md entries and knowledge-bank entities.
    List,
    /// Search across knowledge-bank pages, past episodes, and indexed records.
    Search {
        /// Search query text.
        query: String,
        /// Optional tier filter (episode, document, knowledge).
        #[arg(long)]
        kind: Vec<String>,
        /// Optional source filter (e.g. bank, episodes).
        #[arg(long)]
        source: Vec<String>,
        /// Maximum number of hits to print.
        #[arg(short, long, default_value_t = 10)]
        limit: usize,
    },
    /// Load full content for a record id, bank entity slug, or "MEMORY".
    Load {
        /// Record id (e.g. bank:alice, episode:...), entity slug, or "MEMORY".
        id: String,
    },
    /// Stage an append-only memory note for the next consolidation pass.
    Note {
        /// Plain-text observation, preference, or user request.
        content: String,
        /// Note kind: user_request, correction, fact, or forget.
        #[arg(long, default_value = "user_request")]
        kind: String,
        /// Optional `^m...` entry id contradicted by a correction.
        #[arg(long)]
        replaces_id: Option<String>,
    },
    /// Run a locked consolidation pass merging staging notes into MEMORY.md.
    Consolidate {
        /// Optional model override (defaults to the profile's configured default model).
        #[arg(short, long)]
        model: Option<String>,
    },
    /// Backfill missing semantic vectors for indexed bank pages, episodes, and records.
    Reindex {
        /// Maximum number of records to vectorize in this pass.
        #[arg(short, long, default_value_t = 500)]
        limit: usize,
    },
}

pub async fn run_memory(data_dir: &Path, profile: &str, action: MemoryCommands) -> Result<()> {
    let mem_data_dir = profile_memory_data_dir(data_dir, profile)?;
    let embedder = default_embedder(data_dir);
    let handle = MemoryHandle::open(&mem_data_dir, embedder)?;

    match action {
        MemoryCommands::Status => {
            let entries = consolidate::direct::list_entries(handle.memory_dir())?;
            let entities = handle.store().list_entities().await?;
            let staging = handle.store().count_staging_notes().await;
            let stats = handle.recall().stats();
            println!("Memory dir:      {}", handle.memory_dir().display());
            println!("MEMORY.md items: {}", entries.len());
            println!("Bank entities:   {}", entities.len());
            println!("Staging notes:   {staging}");
            println!(
                "Recall index:    {} records ({} vectors, {} bytes)",
                stats.records, stats.vectors_stored, stats.disk_bytes
            );
            println!(
                "Embedder:        {}",
                match handle.embedder() {
                    Some(emb) => format!("{} ({}d)", emb.provider_id(), emb.dimension()),
                    None => "none (BM25-only)".to_string(),
                }
            );
            Ok(())
        }

        MemoryCommands::List => {
            let entries = consolidate::direct::list_entries(handle.memory_dir())?;
            if entries.is_empty() {
                println!("No id-addressed MEMORY.md entries.");
            } else {
                println!("MEMORY.md entries ({}):", entries.len());
                for entry in &entries {
                    println!("  {}  {}", entry.id, entry.text.replace('\n', " "));
                }
            }
            let entities = handle.store().list_entities().await?;
            if !entities.is_empty() {
                println!("\nBank entities ({}):", entities.len());
                for (slug, abstract_) in &entities {
                    println!("  bank:{slug}\t{abstract_}");
                }
            }
            Ok(())
        }

        MemoryCommands::Search {
            query,
            kind,
            source,
            limit,
        } => {
            let mut kinds = Vec::new();
            for raw in &kind {
                let Some(parsed) = RecordKind::parse(raw) else {
                    bail!("unknown memory kind `{raw}` (expected: episode, document, knowledge)");
                };
                kinds.push(parsed);
            }
            let hits = handle
                .search(&query, kinds, source, None, None, limit)
                .await?;
            if hits.is_empty() {
                println!("No matching memory records found.");
                return Ok(());
            }
            for (idx, hit) in hits.iter().enumerate() {
                println!(
                    "{}. [{}] ({} · {} · {} · {:.2}) {}\n   {}",
                    idx + 1,
                    hit.id,
                    hit.kind.as_str(),
                    hit.source,
                    hit.timestamp.format("%Y-%m-%d"),
                    hit.score,
                    hit.title,
                    hit.abstract_
                );
            }
            Ok(())
        }

        MemoryCommands::Load { id } => {
            let Some(loaded) = handle.load(&id).await? else {
                bail!("no memory record or bank entity found for `{id}`");
            };
            println!(
                "# {} ({} · {})\n\n{}",
                loaded.title, loaded.kind, loaded.source, loaded.content
            );
            Ok(())
        }

        MemoryCommands::Note {
            content,
            kind,
            replaces_id,
        } => {
            let parsed_kind = match kind.trim().to_ascii_lowercase().as_str() {
                "user_request" | "remember" => NoteKind::UserRequest,
                "correction" => NoteKind::Correction,
                "fact" => NoteKind::Fact,
                "forget" => NoteKind::Forget,
                other => {
                    bail!(
                        "invalid note kind `{other}` (expected: user_request, correction, fact, forget)"
                    );
                }
            };
            let path = handle
                .record_note(
                    parsed_kind,
                    content,
                    replaces_id,
                    None,
                    NoteOrigin::Host,
                    false,
                )
                .await?;
            println!("Staged memory note: {}", path.display());
            Ok(())
        }

        MemoryCommands::Consolidate { model } => {
            let provider = resolve_cli_provider(data_dir, profile, model.as_deref())?;
            let outcome = handle.consolidate(provider).await?;
            if outcome.skipped_clean {
                println!("Nothing to consolidate (staging queue is clean).");
                return Ok(());
            }
            println!(
                "Consolidation {} (consumed {} staging file(s): +{} added, ~{} updated, ↻{} superseded, -{} archived, !{} deleted)",
                if outcome.merge_applied {
                    "applied"
                } else {
                    "failed"
                },
                outcome.consumed_staging_files,
                outcome.added.len(),
                outcome.updated.len(),
                outcome.superseded.len(),
                outcome.archived.len(),
                outcome.hard_deleted.len(),
            );
            for err in &outcome.errors {
                eprintln!("  error: {err}");
            }
            Ok(())
        }

        MemoryCommands::Reindex { limit } => {
            let Some(emb) = handle.embedder() else {
                bail!(
                    "no embedder configured (install ~/.octos/models/embeddinggemma-300M-Q8_0.gguf or set OCTOS_EMBEDDING_API_KEY)"
                );
            };
            let stored = handle.backfill_vectors(limit).await?;
            println!(
                "Reindexed {stored} record(s) with {} ({}d).",
                emb.provider_id(),
                emb.dimension()
            );
            Ok(())
        }
    }
}

fn resolve_cli_provider(
    data_dir: &Path,
    profile: &str,
    model_override: Option<&str>,
) -> Result<Arc<dyn LlmProvider>> {
    let store = Store::open(data_dir)?;
    let routes = store.list_llm_routes(profile)?;
    let stored_profile = store.get_profile(profile)?;

    if let Some(route) = routes.first() {
        let (protocol, default_url, env_keys) = parse_protocol(&route.config.provider);
        let base_url = if route.config.base_url.trim().is_empty() {
            default_url
        } else {
            route.config.base_url.trim()
        };
        let model = model_override
            .filter(|m| !m.trim().is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| stored_profile.and_then(|p| p.default_model))
            .or_else(|| route.config.models.first().cloned())
            .ok_or_else(|| eyre::eyre!("no model configured for profile `{profile}`"))?;
        let api_key = memory_route_key(
            &route.config.provider,
            base_url,
            protocol,
            env_keys,
            route.api_key.as_deref(),
            |k| std::env::var(k).ok(),
        );
        let api_key = match api_key {
            Some(raw) if matches!(protocol, Protocol::VertexGemini | Protocol::VertexAnthropic) => {
                Some(octos_llm::vertex::load_credential_json(&raw)?)
            }
            other => other,
        };
        return Ok(Arc::new(HttpProvider::new(
            protocol, base_url, api_key, model,
        )?));
    }

    let prov = std::env::var("OCTOS_PROVIDER").unwrap_or_else(|_| "openai".into());
    let (protocol, default_url, env_keys) = parse_protocol(&prov);
    let base_url = std::env::var("OCTOS_BASE_URL")
        .ok()
        .or_else(|| match protocol {
            Protocol::Oasp => None,
            _ => std::env::var("OPENAI_BASE_URL").ok(),
        })
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| default_url.to_string());
    let model = model_override
        .filter(|m| !m.trim().is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| {
            std::env::var("OCTOS_MODEL")
                .ok()
                .filter(|s| !s.trim().is_empty())
        })
        .ok_or_else(|| {
            eyre::eyre!("no LLM route configured; run `octos init` or pass --model with API key")
        })?;
    let api_key = memory_route_key(&prov, &base_url, protocol, env_keys, None, |k| {
        std::env::var(k).ok()
    });
    Ok(Arc::new(HttpProvider::new(
        protocol, &base_url, api_key, model,
    )?))
}

fn memory_route_key(
    provider: &str,
    url: &str,
    protocol: Protocol,
    keys: &[&str],
    saved: Option<&str>,
    env: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    saved
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| {
            super::resolve_cli_primary_api_key_with(provider, url, protocol, keys, None, None, env)
        })
}

#[test]
fn memory_route_prefers_saved_key_and_scopes_gaac_env() {
    let env = |name: &str| Some(name.to_owned());
    let custom = "https://example.org/v1";
    let (protocol, url, keys) = parse_protocol("gaac");
    assert_eq!(
        memory_route_key(
            "openai",
            custom,
            Protocol::OpenAi,
            &["OPENAI_API_KEY"],
            Some("saved"),
            env
        )
        .as_deref(),
        Some("saved")
    );
    assert_eq!(
        memory_route_key("gaac", url, protocol, keys, Some("saved"), env).as_deref(),
        Some("saved")
    );
    assert_eq!(
        memory_route_key("gaac", url, protocol, keys, None, env).as_deref(),
        Some("GAAC_API_KEY")
    );
    assert!(memory_route_key("gaac", custom, protocol, keys, None, env).is_none());
}

#[test]
fn memory_oasp_uses_only_the_gateway_key() {
    let (protocol, url, keys) = parse_protocol("oasp");
    let key = |saved, gateway: Option<&str>| {
        memory_route_key("oasp", url, protocol, keys, saved, |k| match k {
            "OCTOS_API_KEY" | "OPENAI_API_KEY" => Some(k.into()),
            "OASP_API_KEY" => gateway.map(str::to_owned),
            _ => None,
        })
    };
    assert_eq!(key(None, None), None);
    assert_eq!(key(None, Some("env")).as_deref(), Some("env"));
    assert_eq!(key(Some("stored"), Some("env")).as_deref(), Some("stored"));
}
