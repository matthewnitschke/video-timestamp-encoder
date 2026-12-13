//! Temporary output files, always cleaned up on failure.

use std::path::{Path, PathBuf};

use anyhow::{anyhow, Result};
use ffmpeg::{format, Dictionary};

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

/// True for containers that accept the `use_metadata_tags` movflag.
pub fn is_mp4_family(path: &Path) -> bool {
    matches!(
        path.extension()
            .map(|ext| ext.to_string_lossy().to_ascii_lowercase())
            .as_deref(),
        Some("mp4" | "m4v" | "mov" | "3gp")
    )
}

/// Copy `--metadata` tags into the output context. Call before `write_header`.
pub fn set_metadata(output: &mut format::context::Output, tags: &[(String, String)]) {
    if tags.is_empty() {
        return;
    }
    let mut metadata = Dictionary::new();
    for (key, value) in tags {
        metadata.set(key, value);
    }
    output.set_metadata(metadata);
}

/// Header options that keep custom metadata keys in the MP4 `mdta` box.
pub fn header_options(output: &Path, tags: &[(String, String)]) -> Dictionary<'static> {
    let mut options = Dictionary::new();
    if !tags.is_empty() && is_mp4_family(output) {
        options.set("movflags", "+use_metadata_tags");
    }
    options
}
