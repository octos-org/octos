//! Compare redacted provider cache-input manifests captured from a soak run.
//!
//! Input may be legacy JSONL with one `PromptCacheInputManifest` per line or
//! the runtime observer JSONL selected by `OCTOS_PROMPT_CACHE_MANIFEST_JSONL`.
//! Runtime comparisons come from the observer's per-stream predecessor, even
//! across interleaved requests and daemon restarts. Usage rows are skipped.
//! Only legacy raw manifests use adjacent-row comparison. The output contains
//! hashes, epoch identifiers, counts, and byte estimates; prompt bodies are neither
//! accepted by the schema nor emitted.

use std::{env, fs, process};

use octos_llm::{PromptCacheInputManifest, PromptCacheObservation};
use serde_json::{Value, json};

fn main() {
    let Some(path) = env::args().nth(1) else {
        eprintln!("usage: prompt_cache_manifest_diff <manifests.jsonl>");
        process::exit(2);
    };
    let input = fs::read_to_string(&path).unwrap_or_else(|error| {
        eprintln!("failed to read {path}: {error}");
        process::exit(2);
    });
    let comparisons = compare_jsonl(&input).unwrap_or_else(|error| {
        eprintln!("{error}");
        process::exit(2);
    });
    for comparison in comparisons {
        println!("{comparison}");
    }
}

fn compare_jsonl(input: &str) -> Result<Vec<Value>, String> {
    let mut comparisons = Vec::new();
    let mut legacy_previous: Option<(usize, PromptCacheInputManifest)> = None;
    for (index, line) in input
        .lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
    {
        // Serde type errors can quote malformed input values. Report the row
        // only so a corrupted/raw prompt field cannot leak through stderr.
        let invalid = |_| format!("invalid manifest at line {}", index + 1);
        let value: Value = serde_json::from_str(line).map_err(invalid)?;
        if let Some(kind) = value.get("event_kind") {
            legacy_previous = None;
            match kind.as_str() {
                Some("usage" | "usage_unmatched") => continue,
                Some("manifest") => {}
                _ => return Err(format!("invalid event_kind at line {}", index + 1)),
            }
            let observation: PromptCacheObservation =
                serde_json::from_value(value).map_err(invalid)?;
            // The observer already computed this against its own lane's
            // previous_sequence. Sequence numbers restart with the daemon:
            // never resolve them globally or infer a predecessor from line order.
            if let (Some(previous), Some(comparison)) =
                (observation.previous_sequence, observation.comparison)
            {
                comparisons.push(json!({
                    "from_sequence": previous,
                    "to_sequence": observation.sequence,
                    "to_index": index,
                    "to_input_hash": observation.manifest.input_hash,
                    "to_epoch_id": observation.manifest.epoch_id,
                    "session_hash": observation.session_hash,
                    "affinity_hash": observation.affinity_hash,
                    "request_key_hash": observation.request_key_hash,
                    "provider": observation.manifest.provider,
                    "model": observation.manifest.model,
                    "comparison": comparison,
                }));
            }
        } else {
            let next: PromptCacheInputManifest = serde_json::from_value(value).map_err(invalid)?;
            if let Some((previous_index, previous)) = legacy_previous.as_ref() {
                comparisons.push(json!({
                    "from_index": previous_index, "to_index": index,
                    "from_input_hash": previous.input_hash, "to_input_hash": next.input_hash,
                    "from_epoch_id": previous.epoch_id, "to_epoch_id": next.epoch_id,
                    "comparison": previous.compare_prefix(&next),
                }));
            }
            legacy_previous = Some((index, next));
        }
    }
    Ok(comparisons)
}
