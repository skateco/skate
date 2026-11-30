use crate::errors::SkateError;
use crate::skatelet::skatelet::VAR_PATH;
use anyhow::anyhow;
use clap::Args;
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Args)]
pub struct CordonArgs {}

pub fn cordon(_args: CordonArgs) -> Result<(), SkateError> {
    cordon_at(Path::new(VAR_PATH))
}

/// Marks the node as cordoned by creating `<var_path>/CORDON`.
pub(crate) fn cordon_at(var_path: &Path) -> Result<(), SkateError> {
    let path = var_path.join("CORDON");
    let _ = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(path)
        .map_err(|e| anyhow!(e).context("failed to create cordon file"))?;
    Ok(())
}

#[derive(Clone, Debug, Args)]
pub struct UncordonArgs {}

pub fn uncordon(_args: UncordonArgs) -> Result<(), SkateError> {
    uncordon_at(Path::new(VAR_PATH))
}

/// Removes `<var_path>/CORDON` if present.
pub(crate) fn uncordon_at(var_path: &Path) -> Result<(), SkateError> {
    let path = var_path.join("CORDON");
    if path.exists() {
        std::fs::remove_file(path)?;
    }
    Ok(())
}

pub fn is_cordoned() -> bool {
    let path = PathBuf::from(VAR_PATH).join("CORDON");
    path.exists()
}
