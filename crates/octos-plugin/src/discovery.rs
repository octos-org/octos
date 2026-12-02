use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use eyre::Result;
use tracing::{debug, warn};

use crate::gating::{self, GatingResult};
use crate::manifest::PluginManifest;
use crate::types::{DiscoveredPlugin, PluginOrigin, PluginStatus};

/// A directory to scan for plugins, paired with its origin.
#[derive(Debug, Clone)]
pub struct PluginSource {
    /// Absolute path to the directory containing plugin subdirectories.
    pub path: PathBuf,
    /// Where this source came from (determines priority).
    pub origin: PluginOrigin,
}

/// Discovery output preserving both accepted plugins and rejected manifests.
#[derive(Debug, Default)]
pub struct PluginDiscoveryResult {
    /// Plugins that passed discovery and precedence checks.
    pub plugins: Vec<DiscoveredPlugin>,
    /// Per-plugin manifest or same-root duplicate rejections.
    pub errors: Vec<PluginDiscoveryError>,
}

/// A plugin directory rejected during discovery.
#[derive(Debug, Clone)]
pub struct PluginDiscoveryError {
    /// Directory containing the rejected manifest.
    pub plugin_dir: PathBuf,
    /// Canonical manifest identity when it can be recovered safely.
    pub plugin_id: Option<String>,
    /// Sanitized diagnostic suitable for aggregating callers.
    pub message: String,
}

/// Discover plugins from a list of sources.
///
/// Sources are listed in priority order (highest first). If the same plugin
/// `id` appears in multiple sources, the first occurrence wins.
///
/// `extra_env` contains additional environment variables (e.g. from profile
/// config) that should be considered when checking `requires.env`.
pub fn discover_plugins(
    sources: &[PluginSource],
    extra_env: &HashMap<String, String>,
) -> Vec<DiscoveredPlugin> {
    discover_plugins_with_errors(sources, extra_env).plugins
}

/// Discover plugins while retaining manifest rejections for strict callers.
///
/// The legacy [`discover_plugins`] API continues to expose only accepted
/// plugins. Hosts that rebuild an already-published runtime can use this
/// result to reject a partial replacement rather than silently publishing it.
pub fn discover_plugins_with_errors(
    sources: &[PluginSource],
    extra_env: &HashMap<String, String>,
) -> PluginDiscoveryResult {
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut plugins: Vec<DiscoveredPlugin> = Vec::new();
    let mut errors = Vec::new();

    // Collect real env + extra env for gating.
    let mut env_vars: HashMap<String, String> = std::env::vars().collect();
    env_vars.extend(extra_env.iter().map(|(k, v)| (k.clone(), v.clone())));

    for source in sources {
        let (discovered, mut rejected) = scan_directory(&source.path, &source.origin, &env_vars);
        let mut id_counts: HashMap<String, usize> = HashMap::new();
        for plugin in &discovered {
            *id_counts.entry(plugin.manifest.id.clone()).or_default() += 1;
        }
        for error in &rejected {
            if let Some(id) = &error.plugin_id {
                *id_counts.entry(id.clone()).or_default() += 1;
            }
        }
        let duplicate_ids: HashSet<String> = id_counts
            .into_iter()
            .filter_map(|(id, count)| (count > 1).then_some(id))
            .collect();

        for id in &duplicate_ids {
            warn!(
                id = %id,
                root = %source.path.display(),
                "rejecting same-root duplicate plugin id"
            );
            // This source has already claimed the precedence slot for the ID,
            // but ambiguously. Fail closed instead of falling through to a
            // lower-priority root whose copy was meant to be shadowed.
            seen_ids.insert(id.clone());
        }

        for plugin in discovered {
            if duplicate_ids.contains(plugin.manifest.id.as_str()) {
                rejected.push(PluginDiscoveryError {
                    plugin_dir: plugin.path,
                    plugin_id: Some(plugin.manifest.id.clone()),
                    message: format!(
                        "same-root duplicate plugin id '{}' is ambiguous",
                        plugin.manifest.id
                    ),
                });
                continue;
            }
            if seen_ids.contains(&plugin.manifest.id) {
                debug!(
                    id = %plugin.manifest.id,
                    path = %plugin.path.display(),
                    origin = ?plugin.origin,
                    "skipping duplicate plugin (higher-priority copy already loaded)"
                );
                continue;
            }
            seen_ids.insert(plugin.manifest.id.clone());
            plugins.push(plugin);
        }
        errors.extend(rejected);
    }

    PluginDiscoveryResult { plugins, errors }
}

/// Scan a single directory for plugin subdirectories.
///
/// Each immediate child directory that contains a `manifest.json` is treated
/// as a plugin.
fn scan_directory(
    dir: &Path,
    origin: &PluginOrigin,
    env_vars: &HashMap<String, String>,
) -> (Vec<DiscoveredPlugin>, Vec<PluginDiscoveryError>) {
    let mut results = Vec::new();
    let mut errors = Vec::new();

    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) => {
            debug!(
                path = %dir.display(),
                error = %err,
                "could not read plugin source directory"
            );
            return (results, errors);
        }
    };

    let mut entries = entries.filter_map(Result::ok).collect::<Vec<_>>();
    entries.sort_by_key(|entry| entry.path());

    for entry in entries {
        let child_path = entry.path();
        if !child_path.is_dir() {
            continue;
        }

        let manifest_path = child_path.join("manifest.json");
        if !manifest_path.exists() {
            continue;
        }

        match load_plugin_entry(&child_path, &manifest_path, origin, env_vars) {
            Ok(plugin) => results.push(plugin),
            Err(err) => {
                let plugin_id = recover_manifest_id(&manifest_path);
                warn!(
                    path = %manifest_path.display(),
                    error = %err,
                    "failed to load plugin manifest"
                );
                errors.push(PluginDiscoveryError {
                    plugin_dir: child_path,
                    plugin_id,
                    message: err.to_string(),
                });
            }
        }
    }

    (results, errors)
}

/// Recover only the manifest ID from a rejected manifest so precedence
/// accounting can fail closed on same-root duplicates. This intentionally
/// does not make an invalid manifest discoverable; it only prevents a valid
/// sibling or lower-priority root from being selected ambiguously.
fn recover_manifest_id(manifest_path: &Path) -> Option<String> {
    let content = std::fs::read_to_string(manifest_path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&content).ok()?;
    ["id", "name"].into_iter().find_map(|field| {
        value
            .get(field)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(ToOwned::to_owned)
    })
}

/// Load a single plugin from its directory.
fn load_plugin_entry(
    plugin_dir: &Path,
    manifest_path: &Path,
    origin: &PluginOrigin,
    env_vars: &HashMap<String, String>,
) -> Result<DiscoveredPlugin> {
    let manifest = PluginManifest::from_file(manifest_path)?;

    // Run gating checks.
    let gating_result = match &manifest.requires {
        Some(reqs) => gating::check_requirements(reqs, env_vars),
        None => GatingResult::all_passed(),
    };

    let status = if gating_result.passed {
        PluginStatus::Available
    } else {
        PluginStatus::Unavailable {
            reason: gating_result.summary,
        }
    };

    Ok(DiscoveredPlugin {
        manifest,
        path: plugin_dir.to_path_buf(),
        origin: origin.clone(),
        status,
    })
}
