//! A finished task kept as an episode: stored in memory, mirrored into the
//! recall index and embedded in the background. Without this step a task
//! leaves nothing for later tasks to recall.

use std::path::PathBuf;

use octos_core::Task;
use octos_llm::{ChatResponse, EmbeddingPriority};
use octos_memory::{Episode, EpisodeOutcome};
use tracing::warn;

use super::Agent;

impl Agent {
    /// Keep `task`, answered by `final_response`, as an episode, when the
    /// agent is configured to.
    pub(super) async fn save_episode(
        &self,
        task: &Task,
        final_response: &ChatResponse,
        files_modified: &[PathBuf],
    ) {
        if !self.config.save_episodes {
            return;
        }
        let summary = final_response.content.clone().unwrap_or_default();
        let summary_truncated = octos_core::truncated_utf8(&summary, 500, "...");

        let mut episode = Episode::new(
            task.id.clone(),
            self.id.clone(),
            task.context.working_dir.clone(),
            summary_truncated.clone(),
            EpisodeOutcome::Success,
        );
        episode.files_modified = files_modified.to_vec();
        let ep_id = episode.id.clone();
        let mirror = octos_memory::record_from_episode(&episode);

        if let Err(e) = self.memory.store(episode).await {
            warn!(error = %e, "failed to save episode to memory");
        }
        if let Some(recall) = &self.recall {
            if let Err(e) = recall.upsert(vec![mirror], vec![None]) {
                warn!(error = %e, "failed to mirror episode into the recall index");
            }
        }

        // Fire-and-forget: embed summary and store embedding
        if let Some(ref embedder) = self.embedder {
            let embedder = embedder.clone();
            let memory = self.memory.clone();
            let recall = self.recall.clone();
            let summary_text = summary_truncated;
            let episode_id = ep_id;
            tokio::spawn(async move {
                match embedder
                    .embed_with_priority(&[&summary_text], EmbeddingPriority::Background)
                    .await
                {
                    Ok(vecs) => {
                        if let Some(vec) = vecs.into_iter().next() {
                            if let Some(recall) = &recall {
                                let _ = recall.store_vector(&format!("episode:{episode_id}"), &vec);
                            }
                            if let Err(e) = memory.store_embedding(&episode_id, vec).await {
                                warn!(error = %e, "failed to store embedding");
                            }
                        }
                    }
                    Err(e) => {
                        warn!(
                            error = %e,
                            episode_id = %episode_id,
                            "failed to generate embedding for episode"
                        );
                    }
                }
            });
        }
    }
}
