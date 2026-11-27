//! Temporary output files, always cleaned up on failure.

use std::path::{Path, PathBuf};

use anyhow::{anyhow, Result};

pub struct TempPath(PathBuf);

impl TempPath {
    pub fn as_path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempPath {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

pub fn temp_output(output: &Path) -> Result<TempPath> {
    if output.extension().is_none() {
        return Err(anyhow!(
            "output {} needs an extension so the muxer can be inferred",
            output.display()
        ));
    }
    let parent = output.parent().unwrap_or_else(|| Path::new(""));
    let stem = output
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| "output".into());
    let extension = output
        .extension()
        .map(|ext| ext.to_string_lossy().into_owned())
        .unwrap();
    Ok(TempPath(parent.join(format!(
        ".{stem}.{}.partial.{extension}",
        std::process::id()
    ))))
}

pub fn temp_concat_list(output: &Path) -> Result<TempPath> {
    let parent = output.parent().unwrap_or_else(|| Path::new(""));
    let stem = output
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| "output".into());
    Ok(TempPath(parent.join(format!(
        ".{stem}.{}.concat.ffcat",
        std::process::id()
    ))))
}
