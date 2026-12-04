//! Review and publish the exact file images recorded by the Code turn writer.
//! Callers authenticate the session again for each operation, and supply a
//! private state directory unique to its principal, profile, session and turn.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::progress::FileImage;

pub type Images = BTreeMap<PathBuf, (FileImage, FileImage)>;
type Result<T> = std::result::Result<T, &'static str>;

const UNAVAILABLE: &str = "turn_commit_unavailable";
#[cfg(unix)]
mod config;
#[cfg(unix)]
mod files;
#[cfg(unix)]
mod repository;
#[cfg(unix)]
mod transaction;

/// Reopens any durable publication before offering another review.
pub fn prepare(workspace: &Path, state_dir: &Path, images: &Images) -> Result<Value> {
    #[cfg(unix)]
    return transaction::prepare(workspace, state_dir, images);
    #[cfg(not(unix))]
    {
        let _ = (workspace, state_dir, images);
        Err(UNAVAILABLE)
    }
}

/// Publishes one confirmed review and returns its durable receipt on retries.
pub fn apply(
    workspace: &Path,
    state_dir: &Path,
    images: &Images,
    review_id: &str,
    message: &str,
    new_branch: Option<&str>,
) -> Result<Value> {
    #[cfg(unix)]
    return transaction::apply(workspace, state_dir, images, review_id, message, new_branch);
    #[cfg(not(unix))]
    {
        let _ = (workspace, state_dir, images, review_id, message, new_branch);
        Err(UNAVAILABLE)
    }
}
