//! Sequential per-file XDelta3 patches and forward patch chains.
//!
//! A delta patch archive transitions one archived build (`from_archive`) to the
//! next (`to_archive`). Unchanged files are skipped, added files are stored
//! under `added/`, modified files are diffed with `xdelta3` under `deltas/`
//! (falling back to `replaced/` when the delta is not smaller than the new
//! file), and removals/symlinks are recorded in `xdelta-manifest.json`.
//!
//! Alongside the compressed archive (`<stem>.7z` / `<stem>.rar` / `<stem>/`),
//! a tiny unencrypted `<stem>.json` sidecar stores the manifest metadata so the
//! library, verifier, and restorer can resolve patch chains without unpacking
//! anything first.

use crate::acf;
use crate::archive;
use crate::check::{self, Staging};
use crate::compressor::Compressor;
use crate::config::{Paths, Settings};
use crate::diff;
use crate::events::{CancellationToken, EventSink, PackEvent};
use crate::library;
use crate::naming;
use crate::pack::{compress_directory, CompressOutcome, PipelineError};
use crate::platform::Platform;
use crate::template::{self, TemplateData, TemplateDepot};
use crate::tooling;
use crate::verify::{self, VerifyError};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

/// Format version of `xdelta-manifest.json`.
pub const DELTA_FORMAT_VERSION: u32 = 1;
/// Manifest stored inside every delta patch archive.
pub const MANIFEST_FILE: &str = "xdelta-manifest.json";
/// Human-readable instructions stored inside every delta patch archive.
pub const README_FILE: &str = "README-XDELTA.txt";

/// Locates `xdelta3` from settings or `PATH`.
pub fn xdelta_binary(settings: &Settings) -> Result<PathBuf, String> {
    tooling::find_executable(settings.xdelta_path.as_deref(), &["xdelta3", "xdelta3.exe"])
        .ok_or_else(|| {
            "xdelta3 not found: install xdelta3 or set xdeltapath in the settings".to_string()
        })
}

/// Probes the `xdelta3` version string (e.g. `3.1.0`).
pub fn xdelta_version(path: &Path) -> Option<String> {
    tooling::probe_version(path, &["-V"])
}

/// Whether an archive stem denotes a delta patch archive.
pub fn is_delta_stem(stem: &str) -> bool {
    stem.ends_with(".xdelta")
}

/// Path to the unencrypted metadata sidecar for a delta patch stem.
pub fn sidecar_path(directory: &Path, stem: &str) -> PathBuf {
    directory.join(format!("{stem}.json"))
}

/// Reads the sidecar manifest for a delta archive, if present and valid.
pub fn read_sidecar(directory: &Path, stem: &str) -> Option<DeltaManifest> {
    let text = fs::read_to_string(sidecar_path(directory, stem)).ok()?;
    serde_json::from_str(&text).ok()
}

/// Writes the sidecar manifest next to a delta archive.
pub fn write_sidecar(
    directory: &Path,
    stem: &str,
    manifest: &DeltaManifest,
) -> io::Result<PathBuf> {
    let path = sidecar_path(directory, stem);
    let text = serde_json::to_string_pretty(manifest)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    fs::write(&path, text)?;
    Ok(path)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeltaAction {
    Delta,
    Add,
    Replace,
    Remove,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeltaEntry {
    pub path: String,
    pub action: DeltaAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch_size: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SymlinkAction {
    Set,
    Remove,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SymlinkChange {
    pub path: String,
    pub action: SymlinkAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeltaManifest {
    pub format_version: u32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub app_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub game_name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub os: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub branch: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub from_build: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub to_build: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub from_archive: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub to_archive: String,
    pub created_at: i64,
    #[serde(default)]
    pub entries: Vec<DeltaEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub symlinks: Vec<SymlinkChange>,
    pub unchanged_count: usize,
    pub unchanged_bytes: u64,
}

#[derive(Debug, Clone, Default)]
pub struct DeltaMetadata {
    pub app_id: String,
    pub game_name: String,
    pub os: String,
    pub branch: String,
    pub from_build: String,
    pub to_build: String,
    pub from_archive: String,
    pub to_archive: String,
}

#[derive(Debug, Clone)]
pub struct DeltaCreateResult {
    pub stem: String,
    pub output: PathBuf,
    pub sidecar: PathBuf,
    pub manifest: DeltaManifest,
    pub delta_files: usize,
    pub added_files: usize,
    pub replaced_files: usize,
    pub removed_files: usize,
    pub unchanged_files: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeltaApplyResult {
    pub applied_deltas: usize,
    pub added_files: usize,
    pub replaced_files: usize,
    pub removed_files: usize,
    pub symlinks_updated: usize,
}

#[derive(Debug, Clone)]
pub struct PatchLink {
    pub stem: String,
    pub manifest: DeltaManifest,
}

/// Forward patch chain: unpack `base`, then apply each patch in `patches` in order.
#[derive(Debug, Clone)]
pub struct PatchChain {
    pub directory: PathBuf,
    pub base: String,
    pub patches: Vec<PatchLink>,
}

impl PatchChain {
    pub fn is_delta(&self) -> bool {
        !self.patches.is_empty()
    }

    pub fn target_stem(&self) -> &str {
        self.patches
            .last()
            .map(|link| link.stem.as_str())
            .unwrap_or(&self.base)
    }

    pub fn all_stems(&self) -> Vec<&str> {
        std::iter::once(self.base.as_str())
            .chain(self.patches.iter().map(|link| link.stem.as_str()))
            .collect()
    }

    pub fn total_size(&self) -> u64 {
        self.all_stems()
            .into_iter()
            .map(|stem| archive::output_size(&self.directory, stem))
            .sum()
    }
}

/// Validates a relative forward-slash path from a manifest to prevent traversal.
pub fn validate_relative_path(raw: &str) -> Result<PathBuf, String> {
    if raw.is_empty() || raw.contains('\\') || raw.contains('\0') {
        return Err(format!("unsafe manifest path {raw:?}"));
    }
    let mut path = PathBuf::new();
    for segment in raw.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(format!("unsafe manifest path {raw:?}"));
        }
        let part = Path::new(segment);
        match part.components().next() {
            Some(Component::Normal(_)) if part.components().count() == 1 => path.push(segment),
            _ => return Err(format!("unsafe manifest path {raw:?}")),
        }
    }
    Ok(path)
}

#[derive(Debug)]
struct TreeInventory {
    files: BTreeMap<String, FileDigest>,
    symlinks: BTreeMap<String, String>,
}

#[derive(Debug)]
struct FileDigest {
    size: u64,
    sha256: String,
}

fn scan_tree(root: &Path, cancel: &CancellationToken) -> io::Result<TreeInventory> {
    let mut inventory = TreeInventory {
        files: BTreeMap::new(),
        symlinks: BTreeMap::new(),
    };
    walk_tree(root, root, cancel, &mut inventory)?;
    Ok(inventory)
}

fn walk_tree(
    root: &Path,
    dir: &Path,
    cancel: &CancellationToken,
    inventory: &mut TreeInventory,
) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        if cancel.is_cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        let entry = entry?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        let relative = path
            .strip_prefix(root)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?
            .to_string_lossy()
            .replace('\\', "/");
        if meta.file_type().is_symlink() {
            let target = fs::read_link(&path)?.to_string_lossy().into_owned();
            inventory.symlinks.insert(relative, target);
        } else if meta.is_dir() {
            walk_tree(root, &path, cancel, inventory)?;
        } else if meta.is_file() {
            let sha256 = archive::sha256_file(&path)?;
            inventory.files.insert(
                relative,
                FileDigest {
                    size: meta.len(),
                    sha256,
                },
            );
        }
    }
    Ok(())
}

fn run_xdelta3(binary: &Path, args: &[&std::ffi::OsStr]) -> Result<(), String> {
    let output = Command::new(binary)
        .args(args)
        .output()
        .map_err(|error| format!("running {}: {error}", binary.display()))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let detail = stderr.trim();
    Err(if detail.is_empty() {
        format!("xdelta3 failed with exit code {}", output.status)
    } else {
        format!("xdelta3 failed: {detail}")
    })
}

/// Creates a per-file XDelta3 patch archive transitioning `old_dir` to `new_dir`.
#[allow(clippy::too_many_arguments)]
pub fn create_delta(
    settings: &Settings,
    paths: &Paths,
    old_dir: &Path,
    new_dir: &Path,
    output_dir: &Path,
    stem: &str,
    metadata: &DeltaMetadata,
    cancel: &CancellationToken,
    sink: &EventSink,
) -> Result<DeltaCreateResult, PipelineError> {
    if !old_dir.is_dir() {
        return Err(PipelineError::Io(format!(
            "{} is not a directory",
            old_dir.display()
        )));
    }
    if !new_dir.is_dir() {
        return Err(PipelineError::Io(format!(
            "{} is not a directory",
            new_dir.display()
        )));
    }
    let xdelta = xdelta_binary(settings).map_err(PipelineError::Invalid)?;
    fs::create_dir_all(output_dir).map_err(|error| PipelineError::Io(error.to_string()))?;

    sink.emit(PackEvent::Log(format!(
        "Scanning files for XDelta patch {stem}..."
    )));
    let old_tree =
        scan_tree(old_dir, cancel).map_err(|error| PipelineError::Io(error.to_string()))?;
    let new_tree =
        scan_tree(new_dir, cancel).map_err(|error| PipelineError::Io(error.to_string()))?;

    let staging = Staging::new(&paths.work_dir)
        .map_err(|error| PipelineError::Io(format!("staging dir: {error}")))?;
    let added_root = staging.0.join("added");
    let replaced_root = staging.0.join("replaced");
    let deltas_root = staging.0.join("deltas");

    let mut entries = Vec::new();
    let mut unchanged_count = 0usize;
    let mut unchanged_bytes = 0u64;
    let mut delta_files = 0usize;
    let mut added_files = 0usize;
    let mut replaced_files = 0usize;
    let mut removed_files = 0usize;
    let mut removed_paths = Vec::new();

    for (rel, new_digest) in &new_tree.files {
        if cancel.is_cancelled() {
            return Err(PipelineError::Invalid(
                "delta creation cancelled".to_string(),
            ));
        }
        let rel_path = validate_relative_path(rel).map_err(PipelineError::Invalid)?;
        let new_file = new_dir.join(&rel_path);
        match old_tree.files.get(rel) {
            None => {
                let target = added_root.join(&rel_path);
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|error| PipelineError::Io(error.to_string()))?;
                }
                fs::copy(&new_file, &target)
                    .map_err(|error| PipelineError::Io(format!("copy {rel}: {error}")))?;
                added_files += 1;
                entries.push(DeltaEntry {
                    path: rel.clone(),
                    action: DeltaAction::Add,
                    old_sha256: None,
                    new_sha256: Some(new_digest.sha256.clone()),
                    old_size: None,
                    new_size: Some(new_digest.size),
                    patch_size: None,
                });
            }
            Some(old_digest)
                if old_digest.size == new_digest.size && old_digest.sha256 == new_digest.sha256 =>
            {
                unchanged_count += 1;
                unchanged_bytes = unchanged_bytes.saturating_add(new_digest.size);
            }
            Some(old_digest) => {
                let old_file = old_dir.join(&rel_path);
                let mut used_delta = false;
                let mut patch_size = None;

                if old_digest.size > 0 && new_digest.size > 0 {
                    let mut vcdiff_rel = rel_path.as_os_str().to_owned();
                    vcdiff_rel.push(".vcdiff");
                    let vcdiff_path = deltas_root.join(PathBuf::from(vcdiff_rel));
                    if let Some(parent) = vcdiff_path.parent() {
                        fs::create_dir_all(parent)
                            .map_err(|error| PipelineError::Io(error.to_string()))?;
                    }
                    let encode = run_xdelta3(
                        &xdelta,
                        &[
                            "-e".as_ref(),
                            "-f".as_ref(),
                            "-s".as_ref(),
                            old_file.as_os_str(),
                            new_file.as_os_str(),
                            vcdiff_path.as_os_str(),
                        ],
                    );
                    if let Ok(()) = encode {
                        let size = fs::metadata(&vcdiff_path)
                            .map(|meta| meta.len())
                            .unwrap_or(u64::MAX);
                        if size < new_digest.size {
                            used_delta = true;
                            patch_size = Some(size);
                        } else {
                            let _ = fs::remove_file(&vcdiff_path);
                        }
                    } else {
                        let _ = fs::remove_file(&vcdiff_path);
                    }
                }

                if used_delta {
                    delta_files += 1;
                    entries.push(DeltaEntry {
                        path: rel.clone(),
                        action: DeltaAction::Delta,
                        old_sha256: Some(old_digest.sha256.clone()),
                        new_sha256: Some(new_digest.sha256.clone()),
                        old_size: Some(old_digest.size),
                        new_size: Some(new_digest.size),
                        patch_size,
                    });
                } else {
                    let target = replaced_root.join(&rel_path);
                    if let Some(parent) = target.parent() {
                        fs::create_dir_all(parent)
                            .map_err(|error| PipelineError::Io(error.to_string()))?;
                    }
                    fs::copy(&new_file, &target)
                        .map_err(|error| PipelineError::Io(format!("copy {rel}: {error}")))?;
                    replaced_files += 1;
                    entries.push(DeltaEntry {
                        path: rel.clone(),
                        action: DeltaAction::Replace,
                        old_sha256: Some(old_digest.sha256.clone()),
                        new_sha256: Some(new_digest.sha256.clone()),
                        old_size: Some(old_digest.size),
                        new_size: Some(new_digest.size),
                        patch_size: None,
                    });
                }
            }
        }
    }

    for (rel, old_digest) in &old_tree.files {
        if !new_tree.files.contains_key(rel) {
            removed_files += 1;
            removed_paths.push(rel.clone());
            entries.push(DeltaEntry {
                path: rel.clone(),
                action: DeltaAction::Remove,
                old_sha256: Some(old_digest.sha256.clone()),
                new_sha256: None,
                old_size: Some(old_digest.size),
                new_size: None,
                patch_size: None,
            });
        }
    }

    let mut symlinks = Vec::new();
    for (rel, target) in &new_tree.symlinks {
        if old_tree.symlinks.get(rel) != Some(target) {
            symlinks.push(SymlinkChange {
                path: rel.clone(),
                action: SymlinkAction::Set,
                target: Some(target.clone()),
            });
        }
    }
    for rel in old_tree.symlinks.keys() {
        if !new_tree.symlinks.contains_key(rel) {
            symlinks.push(SymlinkChange {
                path: rel.clone(),
                action: SymlinkAction::Remove,
                target: None,
            });
        }
    }

    if !removed_paths.is_empty() {
        let mut deleted =
            String::from("# Files present in the old build and absent from the new build.\n");
        for path in &removed_paths {
            deleted.push_str(path);
            deleted.push('\n');
        }
        fs::write(staging.0.join(diff::DELETED_MANIFEST), deleted)
            .map_err(|error| PipelineError::Io(error.to_string()))?;
    }

    let manifest = DeltaManifest {
        format_version: DELTA_FORMAT_VERSION,
        app_id: metadata.app_id.clone(),
        game_name: metadata.game_name.clone(),
        os: metadata.os.clone(),
        branch: metadata.branch.clone(),
        from_build: metadata.from_build.clone(),
        to_build: metadata.to_build.clone(),
        from_archive: metadata.from_archive.clone(),
        to_archive: metadata.to_archive.clone(),
        created_at: Utc::now().timestamp(),
        entries,
        symlinks,
        unchanged_count,
        unchanged_bytes,
    };

    let manifest_json = serde_json::to_string_pretty(&manifest)
        .map_err(|error| PipelineError::Invalid(format!("delta manifest JSON: {error}")))?;
    fs::write(staging.0.join(MANIFEST_FILE), &manifest_json)
        .map_err(|error| PipelineError::Io(error.to_string()))?;
    fs::write(staging.0.join(README_FILE), render_readme(stem, &manifest))
        .map_err(|error| PipelineError::Io(error.to_string()))?;

    sink.emit(PackEvent::Log(format!(
        "Delta staged: {delta_files} xdelta, {added_files} added, {replaced_files} replaced, {removed_files} removed, {unchanged_count} unchanged"
    )));

    let output = match compress_directory(settings, output_dir, stem, &staging.0, cancel, sink)? {
        CompressOutcome::Done(path) => path,
        CompressOutcome::Cancelled => {
            return Err(PipelineError::Invalid(
                "delta archive cancelled".to_string(),
            ))
        }
    };

    let sidecar = write_sidecar(output_dir, stem, &manifest)
        .map_err(|error| PipelineError::Io(format!("delta sidecar: {error}")))?;

    Ok(DeltaCreateResult {
        stem: stem.to_string(),
        output,
        sidecar,
        manifest,
        delta_files,
        added_files,
        replaced_files,
        removed_files,
        unchanged_files: unchanged_count,
    })
}

/// Applies an unpacked delta patch directory in-place onto `target_dir`.
pub fn apply_delta_dir(
    settings: &Settings,
    target_dir: &Path,
    patch_dir: &Path,
    cancel: &CancellationToken,
    sink: &EventSink,
) -> Result<DeltaApplyResult, String> {
    let manifest_path = patch_dir.join(MANIFEST_FILE);
    let text = fs::read_to_string(&manifest_path)
        .map_err(|error| format!("reading {}: {error}", manifest_path.display()))?;
    let manifest: DeltaManifest =
        serde_json::from_str(&text).map_err(|error| format!("parsing {MANIFEST_FILE}: {error}"))?;
    if manifest.format_version != DELTA_FORMAT_VERSION {
        return Err(format!(
            "unsupported delta manifest format version {}",
            manifest.format_version
        ));
    }

    let needs_xdelta = manifest
        .entries
        .iter()
        .any(|entry| entry.action == DeltaAction::Delta);
    let xdelta = if needs_xdelta {
        Some(xdelta_binary(settings)?)
    } else {
        None
    };

    // Validate all paths before modifying anything.
    for entry in &manifest.entries {
        validate_relative_path(&entry.path)?;
    }
    for link in &manifest.symlinks {
        validate_relative_path(&link.path)?;
    }

    let mut result = DeltaApplyResult::default();
    let added_root = patch_dir.join("added");
    let replaced_root = patch_dir.join("replaced");
    let deltas_root = patch_dir.join("deltas");

    // 1. Removals first (avoids file/dir collisions if a file becomes a dir).
    for entry in manifest
        .entries
        .iter()
        .filter(|entry| entry.action == DeltaAction::Remove)
    {
        if cancel.is_cancelled() {
            return Err("patch application cancelled".to_string());
        }
        let rel = validate_relative_path(&entry.path)?;
        let target = target_dir.join(&rel);
        if !target.exists() {
            return Err(format!(
                "expected file to remove is missing: {}",
                entry.path
            ));
        }
        if let Some(expected) = &entry.old_sha256 {
            let actual = archive::sha256_file(&target)
                .map_err(|error| format!("hashing {}: {error}", entry.path))?;
            if !actual.eq_ignore_ascii_case(expected) {
                return Err(format!(
                    "{} does not match expected base build hash (wrong base version?)",
                    entry.path
                ));
            }
        }
        fs::remove_file(&target).map_err(|error| format!("removing {}: {error}", entry.path))?;
        prune_empty_parents(target.parent(), target_dir);
        result.removed_files += 1;
    }

    // 2. Delta patches, replacements, and additions.
    for entry in manifest
        .entries
        .iter()
        .filter(|entry| entry.action != DeltaAction::Remove)
    {
        if cancel.is_cancelled() {
            return Err("patch application cancelled".to_string());
        }
        let rel = validate_relative_path(&entry.path)?;
        let target = target_dir.join(&rel);
        ensure_no_symlink_ancestors(target_dir, &rel)?;

        match entry.action {
            DeltaAction::Delta => {
                if !target.is_file() {
                    return Err(format!("base file missing for delta: {}", entry.path));
                }
                if let Some(expected) = &entry.old_sha256 {
                    let actual = archive::sha256_file(&target)
                        .map_err(|error| format!("hashing {}: {error}", entry.path))?;
                    if !actual.eq_ignore_ascii_case(expected) {
                        return Err(format!(
                            "{} does not match expected base build hash (wrong base version?)",
                            entry.path
                        ));
                    }
                }
                let mut vcdiff_rel = rel.as_os_str().to_owned();
                vcdiff_rel.push(".vcdiff");
                let vcdiff_path = deltas_root.join(PathBuf::from(vcdiff_rel));
                if !vcdiff_path.is_file() {
                    return Err(format!("missing patch file for {}", entry.path));
                }
                let temp = temp_sibling(&target);
                let xdelta = xdelta.as_ref().expect("xdelta checked");
                run_xdelta3(
                    xdelta,
                    &[
                        "-d".as_ref(),
                        "-f".as_ref(),
                        "-s".as_ref(),
                        target.as_os_str(),
                        vcdiff_path.as_os_str(),
                        temp.as_os_str(),
                    ],
                )
                .inspect_err(|_| {
                    let _ = fs::remove_file(&temp);
                })?;
                if let Some(expected) = &entry.new_sha256 {
                    let actual = archive::sha256_file(&temp)
                        .map_err(|error| format!("hashing patched {}: {error}", entry.path))?;
                    if !actual.eq_ignore_ascii_case(expected) {
                        let _ = fs::remove_file(&temp);
                        return Err(format!(
                            "patched {} failed SHA-256 verification",
                            entry.path
                        ));
                    }
                }
                if let Ok(meta) = fs::metadata(&target) {
                    let _ = fs::set_permissions(&temp, meta.permissions());
                }
                fs::rename(&temp, &target)
                    .map_err(|error| format!("replacing {}: {error}", entry.path))?;
                result.applied_deltas += 1;
            }
            DeltaAction::Replace => {
                if let Some(expected) = &entry.old_sha256 {
                    if !target.is_file() {
                        return Err(format!("base file missing for replace: {}", entry.path));
                    }
                    let actual = archive::sha256_file(&target)
                        .map_err(|error| format!("hashing {}: {error}", entry.path))?;
                    if !actual.eq_ignore_ascii_case(expected) {
                        return Err(format!(
                            "{} does not match expected base build hash (wrong base version?)",
                            entry.path
                        ));
                    }
                }
                let source = replaced_root.join(&rel);
                if !source.is_file() {
                    return Err(format!("missing replacement file for {}", entry.path));
                }
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent).map_err(|error| error.to_string())?;
                }
                let temp = temp_sibling(&target);
                fs::copy(&source, &temp)
                    .map_err(|error| format!("copying {}: {error}", entry.path))?;
                if let Some(expected) = &entry.new_sha256 {
                    let actual = archive::sha256_file(&temp)
                        .map_err(|error| format!("hashing {}: {error}", entry.path))?;
                    if !actual.eq_ignore_ascii_case(expected) {
                        let _ = fs::remove_file(&temp);
                        return Err(format!(
                            "replacement {} failed SHA-256 verification",
                            entry.path
                        ));
                    }
                }
                fs::rename(&temp, &target)
                    .map_err(|error| format!("replacing {}: {error}", entry.path))?;
                result.replaced_files += 1;
            }
            DeltaAction::Add => {
                let source = added_root.join(&rel);
                if !source.is_file() {
                    return Err(format!("missing added file for {}", entry.path));
                }
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent).map_err(|error| error.to_string())?;
                }
                let temp = temp_sibling(&target);
                fs::copy(&source, &temp)
                    .map_err(|error| format!("copying {}: {error}", entry.path))?;
                if let Some(expected) = &entry.new_sha256 {
                    let actual = archive::sha256_file(&temp)
                        .map_err(|error| format!("hashing {}: {error}", entry.path))?;
                    if !actual.eq_ignore_ascii_case(expected) {
                        let _ = fs::remove_file(&temp);
                        return Err(format!("added {} failed SHA-256 verification", entry.path));
                    }
                }
                fs::rename(&temp, &target)
                    .map_err(|error| format!("writing {}: {error}", entry.path))?;
                result.added_files += 1;
            }
            DeltaAction::Remove => unreachable!(),
        }
    }

    // 3. Symlinks.
    for link in &manifest.symlinks {
        if cancel.is_cancelled() {
            return Err("patch application cancelled".to_string());
        }
        let rel = validate_relative_path(&link.path)?;
        ensure_no_symlink_ancestors(target_dir, &rel)?;
        let target = target_dir.join(&rel);
        match link.action {
            SymlinkAction::Remove => {
                if fs::symlink_metadata(&target).is_ok() {
                    fs::remove_file(&target)
                        .map_err(|error| format!("removing symlink {}: {error}", link.path))?;
                }
                result.symlinks_updated += 1;
            }
            SymlinkAction::Set => {
                let dest = link
                    .target
                    .as_deref()
                    .ok_or_else(|| format!("symlink {} missing target", link.path))?;
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent).map_err(|error| error.to_string())?;
                }
                if fs::symlink_metadata(&target).is_ok() {
                    let _ = fs::remove_file(&target);
                }
                verify::make_link(dest, &target)
                    .map_err(|error| format!("creating symlink {}: {error}", link.path))?;
                result.symlinks_updated += 1;
            }
        }
    }

    sink.emit(PackEvent::Log(format!(
        "Applied patch ({} -> {}): {} deltas, {} added, {} replaced, {} removed",
        manifest.from_build,
        manifest.to_build,
        result.applied_deltas,
        result.added_files,
        result.replaced_files,
        result.removed_files
    )));
    Ok(result)
}

fn render_readme(stem: &str, manifest: &DeltaManifest) -> String {
    let deltas = manifest
        .entries
        .iter()
        .filter(|e| e.action == DeltaAction::Delta)
        .count();
    let added = manifest
        .entries
        .iter()
        .filter(|e| e.action == DeltaAction::Add)
        .count();
    let replaced = manifest
        .entries
        .iter()
        .filter(|e| e.action == DeltaAction::Replace)
        .count();
    let removed = manifest
        .entries
        .iter()
        .filter(|e| e.action == DeltaAction::Remove)
        .count();

    let title = if manifest.game_name.is_empty() {
        stem.to_string()
    } else {
        format!(
            "{} ({}, branch {})",
            manifest.game_name,
            if manifest.os.is_empty() {
                "unknown OS"
            } else {
                &manifest.os
            },
            if manifest.branch.is_empty() {
                "public"
            } else {
                &manifest.branch
            }
        )
    };
    let transition = if !manifest.from_build.is_empty() && !manifest.to_build.is_empty() {
        format!(
            "Build {} -> Build {}",
            manifest.from_build, manifest.to_build
        )
    } else {
        "Directory delta patch".to_string()
    };
    let base_hint = if manifest.from_archive.is_empty() {
        "<base-archive-or-folder>".to_string()
    } else {
        format!("{}.7z", manifest.from_archive)
    };

    format!(
        "XDelta3 Patch Archive\n\
         =====================\n\
         Patch      : {stem}\n\
         Game       : {title}\n\
         Transition : {transition}\n\
         Base needed: {base_hint}\n\
         Changes    : {deltas} xdelta, {added} added, {replaced} replaced, {removed} removed, {} unchanged\n\
         \n\
         HOW TO APPLY\n\
         ------------\n\
         Tools required: 7-Zip (or RAR) and `xdelta3`.\n\
         \n\
         1. Extract the base archive ({base_hint}) into a folder, e.g. `./build/`.\n\
            If this patch is part of a chain, apply earlier patches in order first.\n\
         2. Extract this patch archive into a separate folder, e.g. `./patch/`.\n\
         3. If `./patch/deleted_files.txt` exists, delete each listed relative path from `./build/`.\n\
         4. Copy all files from `./patch/added/` and `./patch/replaced/` into `./build/`,\n\
            preserving subdirectories and overwriting matching files.\n\
         5. For every `.vcdiff` file in `./patch/deltas/<path>.vcdiff`, run:\n\
            xdelta3 -d -f -s \"./build/<path>\" \"./patch/deltas/<path>.vcdiff\" \"./build/<path>.new\"\n\
            mv \"./build/<path>.new\" \"./build/<path>\"\n\
         6. Optional: verify the SHA-256 hashes in `./patch/xdelta-manifest.json`.\n",
        manifest.unchanged_count
    )
}

fn temp_sibling(target: &Path) -> PathBuf {
    let mut name = target.as_os_str().to_owned();
    name.push(".xdelta-tmp");
    PathBuf::from(name)
}

fn prune_empty_parents(mut current: Option<&Path>, stop: &Path) {
    while let Some(dir) = current {
        if dir == stop || !dir.starts_with(stop) {
            break;
        }
        if fs::remove_dir(dir).is_err() {
            break;
        }
        current = dir.parent();
    }
}

fn ensure_no_symlink_ancestors(root: &Path, rel: &Path) -> Result<(), String> {
    let mut current = root.to_path_buf();
    let Some(parent) = rel.parent() else {
        return Ok(());
    };
    for component in parent.components() {
        current.push(component);
        if let Ok(meta) = fs::symlink_metadata(&current) {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "refusing to write through symlink {}",
                    current.display()
                ));
            }
        }
    }
    Ok(())
}

/// Resolves the forward patch chain ending at `stem` in `directory`.
/// For a normal full archive, `chain.patches` is empty and `chain.base == stem`.
pub fn resolve_chain(directory: &Path, stem: &str) -> Result<PatchChain, String> {
    let mut visited = HashSet::new();
    let mut links = Vec::new();
    let mut current = stem.to_string();

    while let Some(manifest) = read_sidecar(directory, &current) {
        if !visited.insert(current.clone()) {
            return Err(format!("cycle detected in XDelta chain at {current}"));
        }
        if !archive::output_exists(directory, &current) {
            return Err(format!("delta patch archive is missing: {current}"));
        }
        let parent = manifest.from_archive.clone();
        if parent.is_empty() {
            return Err(format!(
                "delta patch {current} does not record its base archive (fromArchive)"
            ));
        }
        links.push(PatchLink {
            stem: current,
            manifest,
        });
        current = parent;
    }

    if !links.is_empty() && !archive::output_exists(directory, &current) {
        return Err(format!(
            "base archive {current} required by XDelta chain is missing in {}",
            directory.display()
        ));
    }

    links.reverse();
    Ok(PatchChain {
        directory: directory.to_path_buf(),
        base: current,
        patches: links,
    })
}

/// Applies every patch archive in `chain` sequentially onto `target_dir`.
pub(crate) fn apply_chain_archives(
    settings: &Settings,
    work_dir: &Path,
    chain: &PatchChain,
    target_dir: &Path,
    password: Option<&str>,
    cancel: &CancellationToken,
    sink: &EventSink,
) -> Result<usize, VerifyError> {
    for link in &chain.patches {
        if cancel.is_cancelled() {
            return Err(VerifyError::Cancelled);
        }
        let plain = chain.directory.join(&link.stem);
        if plain.is_dir() {
            apply_delta_dir(settings, target_dir, &plain, cancel, sink)
                .map_err(VerifyError::Failed)?;
        } else {
            let patch_staging = check::unpack_single(
                settings,
                work_dir,
                &chain.directory,
                &link.stem,
                password,
                cancel,
            )?;
            apply_delta_dir(settings, target_dir, &patch_staging.0, cancel, sink)
                .map_err(VerifyError::Failed)?;
        }
    }
    Ok(chain.patches.len())
}

/// Parsed fields from `<Game>.Build.<build>.<OS>.<branch>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedBuildStem {
    pub game_part: String,
    pub build_id: String,
    pub platform: Platform,
    pub branch: String,
}

/// Parses a standard Steam Press full-archive stem.
pub fn parse_build_stem(stem: &str) -> Option<ParsedBuildStem> {
    if is_delta_stem(stem) {
        return None;
    }
    let (game_part, rest) = stem.split_once(".Build.")?;
    let mut parts = rest.splitn(3, '.');
    let build_id = parts.next()?;
    let os_tag = parts.next()?;
    let branch = parts.next()?;
    if build_id.is_empty() || branch.is_empty() {
        return None;
    }
    let platform = Platform::all()
        .iter()
        .copied()
        .find(|platform| platform.os_tag() == os_tag)?;
    Some(ParsedBuildStem {
        game_part: game_part.to_string(),
        build_id: build_id.to_string(),
        platform,
        branch: branch.to_string(),
    })
}

/// A discovered archived build (full or delta) for one `(game, platform, branch)`.
#[derive(Debug, Clone)]
pub struct BuildVersion {
    pub build_id: String,
    pub stem: String,
    pub directory: PathBuf,
    pub platform: Platform,
    pub branch: String,
    pub game_name: String,
    pub app_id: String,
    pub is_delta: bool,
    pub delta_from: Option<String>,
    pub size: u64,
    pub packed_at: i64,
}

/// Extracts trailing numeric App ID from a `<Game>-<appid>` folder name.
fn appid_from_folder(directory: &Path) -> Option<String> {
    let name = directory.file_name()?.to_str()?;
    let (_, tail) = name.rsplit_once('-')?;
    (!tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit())).then(|| tail.to_string())
}

/// Scans `output_dir` and its immediate subdirectories for `.xdelta.json` sidecars
/// whose patch archive exists on disk, returning synthetic `Record`s for any not
/// already present in `existing`.
pub(crate) fn delta_archives(
    output_dir: &Path,
    existing: &BTreeMap<library::GameKey, Vec<library::Record>>,
) -> Vec<library::Record> {
    let entries = |directory: &Path| {
        fs::read_dir(directory)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .collect::<Vec<PathBuf>>()
    };
    let mut directories = vec![output_dir.to_path_buf()];
    directories.extend(entries(output_dir).into_iter().filter(|path| path.is_dir()));

    // Collect every sidecar on disk first, sorted chronologically so chained
    // patches can inherit depots from their earlier hop.
    let mut found: Vec<(PathBuf, String, DeltaManifest)> = Vec::new();
    for directory in directories {
        for path in entries(&directory) {
            if !path.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some(stem) = name.strip_suffix(".json") else {
                continue;
            };
            if !is_delta_stem(stem) || !archive::output_exists(&directory, stem) {
                continue;
            }
            if let Some(manifest) = read_sidecar(&directory, stem) {
                found.push((directory.clone(), stem.to_string(), manifest));
            }
        }
    }
    found.sort_by_key(|(_, _, manifest)| {
        (
            manifest.to_build.parse::<u64>().unwrap_or(0),
            manifest.created_at,
        )
    });

    // Index existing records so we can avoid duplicates and inherit metadata/depots.
    let mut all_records: Vec<library::Record> = existing.values().flatten().cloned().collect();
    let mut added = Vec::new();

    for (directory, stem, manifest) in found {
        let already_known = all_records.iter().any(|record| {
            record.directory.as_deref().unwrap_or(output_dir) == directory && record.archive == stem
        });
        if already_known {
            continue;
        }

        let parent_record = all_records.iter().find(|record| {
            record.directory.as_deref().unwrap_or(output_dir) == directory
                && (record.archive == manifest.from_archive
                    || (!manifest.from_build.is_empty()
                        && record.data.build_id == manifest.from_build
                        && record.data.os == manifest.os
                        && record.data.branch == manifest.branch))
        });
        let sibling_record = parent_record.or_else(|| {
            all_records
                .iter()
                .find(|record| record.directory.as_deref().unwrap_or(output_dir) == directory)
        });

        let app_id = if !manifest.app_id.is_empty() {
            manifest.app_id.clone()
        } else if let Some(rec) = sibling_record {
            rec.data.app_id.clone()
        } else if let Some(id) = appid_from_folder(&directory) {
            id
        } else {
            continue;
        };

        let game_name = if let Some(rec) = sibling_record {
            rec.data.game_name.clone()
        } else if !manifest.game_name.is_empty() {
            manifest.game_name.clone()
        } else {
            directory
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        };
        let branch = if !manifest.branch.is_empty() {
            manifest.branch.clone()
        } else if let Some(rec) = sibling_record {
            rec.data.branch.clone()
        } else {
            "public".to_string()
        };

        let mut depots: BTreeMap<String, TemplateDepot> = parent_record
            .map(|rec| {
                rec.data
                    .depots
                    .iter()
                    .map(|depot| (depot.depot_id.clone(), depot.clone()))
                    .collect()
            })
            .unwrap_or_default();

        // Apply depotcache/<depot>_<manifest>.manifest additions/removals from the delta manifest.
        for entry in &manifest.entries {
            let Some(file_name) = entry
                .path
                .strip_prefix("depotcache/")
                .or_else(|| entry.path.strip_prefix("metadata/depotcache/"))
            else {
                continue;
            };
            let Some((depot_id, manifest_id)) = verify::parse_manifest_file_name(file_name) else {
                continue;
            };
            match entry.action {
                DeltaAction::Remove => {
                    if depots
                        .get(&depot_id)
                        .is_some_and(|existing| existing.manifest_id == manifest_id)
                    {
                        depots.remove(&depot_id);
                    }
                }
                DeltaAction::Add | DeltaAction::Replace | DeltaAction::Delta => {
                    let depot_name = depots
                        .get(&depot_id)
                        .map(|d| d.depot_name.clone())
                        .unwrap_or_default();
                    depots.insert(
                        depot_id.clone(),
                        TemplateDepot {
                            depot_id,
                            depot_name,
                            manifest_id,
                        },
                    );
                }
            }
        }

        let record = library::Record {
            archive: stem,
            directory: Some(directory),
            packed_at: manifest.created_at,
            known_depots: parent_record
                .map(|rec| rec.known_depots.clone())
                .unwrap_or_default(),
            dlc_apps: parent_record
                .map(|rec| rec.dlc_apps.clone())
                .unwrap_or_default(),
            delta_from: (!manifest.from_archive.is_empty()).then_some(manifest.from_archive),
            from_script: false,
            data: TemplateData {
                game_name,
                os: manifest.os,
                branch,
                build_id: manifest.to_build,
                app_id,
                depots: depots.into_values().collect(),
                delta_from_build: (!manifest.from_build.is_empty()).then_some(manifest.from_build),
                ..Default::default()
            },
        };
        all_records.push(record.clone());
        added.push(record);
    }

    added
}

/// Lists every archived build (full and delta) for a game directory, optionally
/// filtered by `platform` and `branch`, sorted chronologically (oldest build first).
pub fn discover_builds(
    paths: &Paths,
    directory: &Path,
    appid: Option<&str>,
    platform: Option<Platform>,
    branch: Option<&str>,
) -> Vec<BuildVersion> {
    let mut by_build: BTreeMap<(&'static str, String, String), BuildVersion> = BTreeMap::new();

    // 1. Release records in `paths.releases_dir()`.
    for entry in fs::read_dir(paths.releases_dir())
        .into_iter()
        .flatten()
        .flatten()
    {
        for record in library::read_records(&entry.path()) {
            let rec_dir = record.directory.as_deref().unwrap_or(directory);
            if rec_dir != directory || !archive::output_exists(directory, &record.archive) {
                continue;
            }
            if appid.is_some_and(|id| id != record.data.app_id) {
                continue;
            }
            let Some(rec_platform) = Platform::all()
                .iter()
                .copied()
                .find(|p| p.os_tag() == record.data.os)
            else {
                continue;
            };
            if platform.is_some_and(|p| p != rec_platform) {
                continue;
            }
            if branch.is_some_and(|b| b != record.data.branch) {
                continue;
            }
            let is_delta = record.delta_from.is_some()
                || is_delta_stem(&record.archive)
                || read_sidecar(directory, &record.archive).is_some();
            let delta_from = record.delta_from.clone().or_else(|| {
                read_sidecar(directory, &record.archive).map(|manifest| manifest.from_archive)
            });
            let key = (
                rec_platform.os_tag(),
                record.data.branch.clone(),
                record.data.build_id.clone(),
            );
            by_build.insert(
                key,
                BuildVersion {
                    build_id: record.data.build_id,
                    size: archive::output_size(directory, &record.archive),
                    stem: record.archive,
                    directory: directory.to_path_buf(),
                    platform: rec_platform,
                    branch: record.data.branch,
                    game_name: record.data.game_name,
                    app_id: record.data.app_id,
                    is_delta,
                    delta_from,
                    packed_at: record.packed_at,
                },
            );
        }
    }

    // 2. Scan the directory itself so archives without release records are also found.
    let mut seen_stems = HashSet::new();
    for entry in fs::read_dir(directory).into_iter().flatten().flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let stem = if path.is_dir() {
            Some(name.as_str())
        } else {
            [".part1.rar", ".7z.001", ".rar", ".7z"]
                .iter()
                .find_map(|suffix| name.strip_suffix(suffix))
        };
        let Some(stem) = stem else {
            continue;
        };
        if !seen_stems.insert(stem.to_string()) {
            continue;
        }
        let modified = fs::metadata(&path)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs() as i64);

        if let Some(manifest) = read_sidecar(directory, stem) {
            let Some(rec_platform) = Platform::all()
                .iter()
                .copied()
                .find(|p| p.os_tag() == manifest.os)
            else {
                continue;
            };
            if platform.is_some_and(|p| p != rec_platform) {
                continue;
            }
            if branch.is_some_and(|b| b != manifest.branch) {
                continue;
            }
            if appid.is_some_and(|id| !manifest.app_id.is_empty() && id != manifest.app_id) {
                continue;
            }
            let key = (
                rec_platform.os_tag(),
                manifest.branch.clone(),
                manifest.to_build.clone(),
            );
            // Prefer a delta patch entry over a leftover full archive for the same build.
            by_build.insert(
                key,
                BuildVersion {
                    build_id: manifest.to_build,
                    size: archive::output_size(directory, stem),
                    stem: stem.to_string(),
                    directory: directory.to_path_buf(),
                    platform: rec_platform,
                    branch: manifest.branch,
                    game_name: manifest.game_name,
                    app_id: manifest.app_id,
                    is_delta: true,
                    delta_from: Some(manifest.from_archive),
                    packed_at: manifest.created_at,
                },
            );
        } else if let Some(parsed) = parse_build_stem(stem) {
            if platform.is_some_and(|p| p != parsed.platform) {
                continue;
            }
            if branch.is_some_and(|b| b != parsed.branch) {
                continue;
            }
            let key = (
                parsed.platform.os_tag(),
                parsed.branch.clone(),
                parsed.build_id.clone(),
            );
            by_build.entry(key).or_insert_with(|| BuildVersion {
                build_id: parsed.build_id,
                size: archive::output_size(directory, stem),
                stem: stem.to_string(),
                directory: directory.to_path_buf(),
                platform: parsed.platform,
                branch: parsed.branch,
                game_name: parsed.game_part.replace('.', " "),
                app_id: appid
                    .map(str::to_string)
                    .or_else(|| appid_from_folder(directory))
                    .unwrap_or_default(),
                is_delta: false,
                delta_from: None,
                packed_at: modified,
            });
        }
    }

    let mut builds: Vec<BuildVersion> = by_build.into_values().collect();
    builds.sort_by_key(|build| {
        let numeric = build.build_id.parse::<u64>().unwrap_or(0);
        (numeric, build.packed_at, build.build_id.clone())
    });
    builds
}

/// One step of progressive chain conversion.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChainConvertStep {
    pub from_build: String,
    pub to_build: String,
    pub delta_stem: String,
    pub old_archive: String,
    pub old_size: u64,
    pub delta_size: u64,
    pub skipped: bool,
    pub pruned: bool,
    pub verified: bool,
}

/// Summary of a progressive `convert_chain` run.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChainConvertReport {
    pub directory: PathBuf,
    pub base_build: String,
    pub base_archive: String,
    pub steps: Vec<ChainConvertStep>,
    pub total_old_bytes: u64,
    pub total_delta_bytes: u64,
}

pub struct ConvertChainOptions<'a> {
    pub settings: &'a Settings,
    pub paths: &'a Paths,
    pub directory: &'a Path,
    pub appid: Option<&'a str>,
    pub platform: Option<Platform>,
    pub branch: Option<&'a str>,
    /// Starting base build ID; defaults to the oldest full archive when `None`.
    pub base_build: Option<&'a str>,
    pub password: Option<&'a str>,
    /// Delete the replaced full archive after verifying the delta round-trip.
    pub prune: bool,
}

/// Progressively converts full archives starting from `base_build` (or the
/// oldest full archive) into sequential XDelta3 patches. Each patch is verified
/// by applying it onto the previous build and comparing byte-for-byte with the
/// target build (plus Steam depot manifest verification when available) before
/// any old archive is pruned.
pub fn convert_chain(
    options: &ConvertChainOptions<'_>,
    cancel: &CancellationToken,
    sink: &EventSink,
) -> Result<ChainConvertReport, PipelineError> {
    let builds = discover_builds(
        options.paths,
        options.directory,
        options.appid,
        options.platform,
        options.branch,
    );
    if builds.is_empty() {
        return Err(PipelineError::Invalid(format!(
            "no archived builds found in {}",
            options.directory.display()
        )));
    }

    // Ensure all discovered builds belong to a single (platform, branch).
    let first_platform = builds[0].platform;
    let first_branch = builds[0].branch.clone();
    if builds
        .iter()
        .any(|b| b.platform != first_platform || b.branch != first_branch)
    {
        return Err(PipelineError::Invalid(
            "multiple systems or branches found; specify --os and --branch".to_string(),
        ));
    }

    let base_index = match options.base_build {
        Some(wanted) => builds
            .iter()
            .position(|b| b.build_id == wanted)
            .ok_or_else(|| {
                let available: Vec<_> = builds.iter().map(|b| b.build_id.as_str()).collect();
                PipelineError::Invalid(format!(
                    "base build {wanted} not found (available: {})",
                    available.join(", ")
                ))
            })?,
        None => builds
            .iter()
            .position(|b| !b.is_delta)
            .ok_or_else(|| PipelineError::Invalid("no full base archive found".to_string()))?,
    };

    let base = &builds[base_index];
    let tail = &builds[base_index..];
    if tail.len() < 2 {
        return Ok(ChainConvertReport {
            directory: options.directory.to_path_buf(),
            base_build: base.build_id.clone(),
            base_archive: base.stem.clone(),
            steps: Vec::new(),
            total_old_bytes: 0,
            total_delta_bytes: 0,
        });
    }

    let mut steps = Vec::new();
    let mut total_old_bytes = 0u64;
    let mut total_delta_bytes = 0u64;

    // Lazily unpack the running previous build only when we hit a build to convert.
    let mut prev_staging: Option<Staging> = None;
    let mut prev_stem = base.stem.clone();
    let mut prev_build_id = base.build_id.clone();

    for target in &tail[1..] {
        if cancel.is_cancelled() {
            return Err(PipelineError::Invalid(
                "chain conversion cancelled".to_string(),
            ));
        }

        let delta_stem = naming::delta_stem(
            &target.game_name,
            &prev_build_id,
            &target.build_id,
            target.platform,
            &target.branch,
        );

        // Already converted to a delta from `prev_stem`?
        if target.is_delta && target.delta_from.as_deref() == Some(prev_stem.as_str()) {
            let size = target.size;
            let link = read_sidecar(options.directory, &target.stem).ok_or_else(|| {
                PipelineError::Invalid(format!("missing sidecar for {}", target.stem))
            })?;
            let mut pruned = false;
            let mut old_size = size;
            let mut old_archive = target.stem.clone();
            if options.prune
                && !link.to_archive.is_empty()
                && link.to_archive != target.stem
                && archive::output_exists(options.directory, &link.to_archive)
            {
                old_size = archive::output_size(options.directory, &link.to_archive);
                old_archive = link.to_archive.clone();
                remove_full_archive(options.directory, &link.to_archive).map_err(|error| {
                    PipelineError::Io(format!("pruning {}: {error}", link.to_archive))
                })?;
                update_release_record_to_delta(
                    options.paths,
                    options.directory,
                    &link.to_archive,
                    &target.stem,
                    &prev_stem,
                );
                pruned = true;
            }
            if let Some(staging) = &prev_staging {
                // Keep our running staging directory in sync by applying this existing patch.
                let mini_chain = PatchChain {
                    directory: options.directory.to_path_buf(),
                    base: prev_stem.clone(),
                    patches: vec![PatchLink {
                        stem: target.stem.clone(),
                        manifest: link,
                    }],
                };
                apply_chain_archives(
                    options.settings,
                    &options.paths.work_dir,
                    &mini_chain,
                    &staging.0,
                    options.password,
                    cancel,
                    sink,
                )
                .map_err(|error| PipelineError::Archive(error.to_string()))?;
            }
            steps.push(ChainConvertStep {
                from_build: prev_build_id.clone(),
                to_build: target.build_id.clone(),
                delta_stem: target.stem.clone(),
                old_archive,
                old_size,
                delta_size: size,
                skipped: true,
                pruned,
                verified: true,
            });
            prev_stem = target.stem.clone();
            prev_build_id = target.build_id.clone();
            continue;
        }

        // Ensure `prev_staging` holds the unpacked files of `prev_stem`.
        if prev_staging.is_none() {
            sink.emit(PackEvent::Log(format!(
                "Unpacking base build {prev_build_id} ({prev_stem})..."
            )));
            let unpacked = unpack_for_delta(
                options.settings,
                &options.paths.work_dir,
                options.directory,
                &prev_stem,
                options.password,
                cancel,
            )?;
            prev_staging = Some(unpacked);
        }

        sink.emit(PackEvent::Log(format!(
            "Unpacking target build {} ({})...",
            target.build_id, target.stem
        )));
        let target_staging = unpack_for_delta(
            options.settings,
            &options.paths.work_dir,
            options.directory,
            &target.stem,
            options.password,
            cancel,
        )?;

        let old_size = archive::output_size(options.directory, &target.stem);
        let metadata = DeltaMetadata {
            app_id: target.app_id.clone(),
            game_name: target.game_name.clone(),
            os: target.platform.os_tag().to_string(),
            branch: target.branch.clone(),
            from_build: prev_build_id.clone(),
            to_build: target.build_id.clone(),
            from_archive: prev_stem.clone(),
            to_archive: target.stem.clone(),
        };

        let created = create_delta(
            options.settings,
            options.paths,
            &prev_staging.as_ref().expect("unpacked above").0,
            &target_staging.0,
            options.directory,
            &delta_stem,
            &metadata,
            cancel,
            sink,
        )?;

        // Verify by applying the newly created delta onto `prev_staging` in-place.
        sink.emit(PackEvent::Log(format!(
            "Verifying XDelta patch {} -> {}...",
            prev_build_id, target.build_id
        )));
        let prev_dir = &prev_staging.as_ref().expect("unpacked above").0;
        let verify_chain = PatchChain {
            directory: options.directory.to_path_buf(),
            base: prev_stem.clone(),
            patches: vec![PatchLink {
                stem: delta_stem.clone(),
                manifest: created.manifest.clone(),
            }],
        };
        apply_chain_archives(
            options.settings,
            &options.paths.work_dir,
            &verify_chain,
            prev_dir,
            options.password,
            cancel,
            sink,
        )
        .map_err(|error| PipelineError::Archive(format!("round-trip apply failed: {error}")))?;

        let round_trip_diff = diff::diff_directories(prev_dir, &target_staging.0)
            .map_err(|error| PipelineError::Io(format!("round-trip diff: {error}")))?;
        if !round_trip_diff.is_empty() {
            return Err(PipelineError::Archive(format!(
                "round-trip verification failed for {} -> {}: {} added, {} modified, {} removed",
                prev_build_id,
                target.build_id,
                round_trip_diff.added.len(),
                round_trip_diff.modified.len(),
                round_trip_diff.removed.len()
            )));
        }

        // Also verify against Steam depot manifests if present in the build.
        if prev_dir.join("depotcache").is_dir() || prev_dir.join("metadata/backup.json").is_file() {
            check::verify_contents(prev_dir, cancel)
                .map_err(|error| PipelineError::Archive(format!("manifest verify: {error}")))?;
        }

        if let Err(error) = write_delta_info_file(
            options.settings,
            options.paths,
            options.directory,
            &target_staging.0,
            target,
            &prev_build_id,
            &prev_stem,
            &delta_stem,
        ) {
            sink.emit(PackEvent::Log(format!("Release info warning: {error}")));
        }

        drop(target_staging);

        let delta_size = archive::output_size(options.directory, &delta_stem);
        total_old_bytes = total_old_bytes.saturating_add(old_size);
        total_delta_bytes = total_delta_bytes.saturating_add(delta_size);

        let mut pruned = false;
        if options.prune && target.stem != delta_stem {
            remove_full_archive(options.directory, &target.stem)
                .map_err(|error| PipelineError::Io(format!("pruning {}: {error}", target.stem)))?;
            update_release_record_to_delta(
                options.paths,
                options.directory,
                &target.stem,
                &delta_stem,
                &prev_stem,
            );
            pruned = true;
        }

        steps.push(ChainConvertStep {
            from_build: prev_build_id.clone(),
            to_build: target.build_id.clone(),
            delta_stem: delta_stem.clone(),
            old_archive: target.stem.clone(),
            old_size,
            delta_size,
            skipped: false,
            pruned,
            verified: true,
        });

        // Advance the chain pointer: the next build patches from this delta (if pruned)
        // or still from `delta_stem` so the chain is contiguous.
        prev_stem = delta_stem;
        prev_build_id = target.build_id.clone();
    }

    Ok(ChainConvertReport {
        directory: options.directory.to_path_buf(),
        base_build: base.build_id.clone(),
        base_archive: base.stem.clone(),
        steps,
        total_old_bytes,
        total_delta_bytes,
    })
}

fn unpack_for_delta(
    settings: &Settings,
    work_dir: &Path,
    directory: &Path,
    stem: &str,
    password: Option<&str>,
    cancel: &CancellationToken,
) -> Result<Staging, PipelineError> {
    let plain = directory.join(stem);
    if plain.is_dir() && read_sidecar(directory, stem).is_none() {
        let staging = Staging::new(work_dir)
            .map_err(|error| PipelineError::Io(format!("staging: {error}")))?;
        copy_tree(&plain, &staging.0, cancel)
            .map_err(|error| PipelineError::Io(format!("copying {stem}: {error}")))?;
        return Ok(staging);
    }
    check::unpack(settings, work_dir, directory, stem, password, cancel)
        .map_err(|error| PipelineError::Archive(error.to_string()))
}

fn copy_tree(source: &Path, target: &Path, cancel: &CancellationToken) -> io::Result<()> {
    fs::create_dir_all(target)?;
    for entry in fs::read_dir(source)? {
        if cancel.is_cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        let entry = entry?;
        let dest = target.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_tree(&entry.path(), &dest, cancel)?;
        } else if kind.is_symlink() {
            let link = fs::read_link(entry.path())?;
            verify::make_link(&link.to_string_lossy(), &dest)?;
        } else {
            fs::copy(entry.path(), dest)?;
        }
    }
    Ok(())
}

fn remove_full_archive(directory: &Path, stem: &str) -> io::Result<()> {
    for compressor in [Compressor::SevenZip, Compressor::Rar] {
        archive::remove_archive_parts(directory, stem, compressor)?;
    }
    let plain = directory.join(stem);
    if plain.is_dir() {
        fs::remove_dir_all(plain)?;
    }
    for sums in [
        archive::checksum_manifest_path(directory, stem),
        directory.join(format!("{stem}.7z.sha256")),
    ] {
        if sums.is_file() {
            fs::remove_file(sums)?;
        }
    }
    Ok(())
}

fn update_release_record_to_delta(
    paths: &Paths,
    directory: &Path,
    old_stem: &str,
    delta_stem: &str,
    from_archive: &str,
) {
    for entry in fs::read_dir(paths.releases_dir())
        .into_iter()
        .flatten()
        .flatten()
    {
        let path = entry.path();
        let mut records = library::read_records(&path);
        let mut changed = false;
        for record in &mut records {
            let rec_dir = record.directory.as_deref().unwrap_or(directory);
            if rec_dir == directory && record.archive == old_stem {
                record.archive = delta_stem.to_string();
                record.delta_from = Some(from_archive.to_string());
                changed = true;
            }
        }
        if changed {
            if let Ok(text) = serde_json::to_string_pretty(&records) {
                let _ = fs::write(&path, text);
            }
        }
    }
}

/// Result of applying a sequence of XDelta patches onto a base directory or archive.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApplySequenceReport {
    pub output: PathBuf,
    pub patches_applied: usize,
    pub applied_deltas: usize,
    pub added_files: usize,
    pub replaced_files: usize,
    pub removed_files: usize,
    pub symlinks_updated: usize,
    pub verified_files: Option<usize>,
}

/// Extracts archive directory and stem from an archive file path (`.7z`, `.7z.001`, `.rar`, `.part1.rar`).
pub fn split_archive_path(file: &Path) -> Result<(PathBuf, String), String> {
    let name = file.file_name().unwrap_or_default().to_string_lossy();
    let stem = [".part1.rar", ".7z.001", ".rar", ".7z"]
        .iter()
        .find_map(|suffix| name.strip_suffix(suffix))
        .ok_or_else(|| format!("{} is not a .7z or .rar archive", file.display()))?;
    let directory = std::path::absolute(file)
        .map_err(|error| error.to_string())?
        .parent()
        .unwrap_or(Path::new("/"))
        .to_path_buf();
    Ok((directory, stem.to_string()))
}

/// Applies one or more XDelta patches sequentially onto `base` (a directory or archive)
/// and writes the reconstructed build to `output_dir`.
#[allow(clippy::too_many_arguments)]
pub fn apply_patch_sequence(
    settings: &Settings,
    paths: &Paths,
    base: &Path,
    patches: &[PathBuf],
    output_dir: &Path,
    password: Option<&str>,
    verify: bool,
    cancel: &CancellationToken,
    sink: &EventSink,
) -> Result<ApplySequenceReport, PipelineError> {
    if output_dir.exists() {
        return Err(PipelineError::Invalid(format!(
            "output directory {} already exists; choose a new path",
            output_dir.display()
        )));
    }
    if patches.is_empty() {
        return Err(PipelineError::Invalid(
            "at least one patch must be provided".to_string(),
        ));
    }

    let staging = Staging::new(&paths.work_dir)
        .map_err(|error| PipelineError::Io(format!("staging: {error}")))?;
    if base.is_dir() {
        copy_tree(base, &staging.0, cancel)
            .map_err(|error| PipelineError::Io(format!("copying base: {error}")))?;
    } else if base.is_file() {
        let (dir, stem) = split_archive_path(base).map_err(PipelineError::Invalid)?;
        let unpacked = check::unpack(settings, &paths.work_dir, &dir, &stem, password, cancel)
            .map_err(|error| PipelineError::Archive(error.to_string()))?;
        copy_tree(&unpacked.0, &staging.0, cancel)
            .map_err(|error| PipelineError::Io(format!("copying base: {error}")))?;
    } else {
        return Err(PipelineError::Invalid(format!(
            "base {} does not exist",
            base.display()
        )));
    }

    let mut total = DeltaApplyResult::default();
    for patch in patches {
        if cancel.is_cancelled() {
            return Err(PipelineError::Invalid("patch apply cancelled".to_string()));
        }
        let step = if patch.is_dir() {
            apply_delta_dir(settings, &staging.0, patch, cancel, sink)
                .map_err(PipelineError::Archive)?
        } else if patch.is_file() {
            let (dir, stem) = split_archive_path(patch).map_err(PipelineError::Invalid)?;
            let unpacked =
                check::unpack_single(settings, &paths.work_dir, &dir, &stem, password, cancel)
                    .map_err(|error| PipelineError::Archive(error.to_string()))?;
            apply_delta_dir(settings, &staging.0, &unpacked.0, cancel, sink)
                .map_err(PipelineError::Archive)?
        } else {
            return Err(PipelineError::Invalid(format!(
                "patch {} does not exist",
                patch.display()
            )));
        };
        total.applied_deltas += step.applied_deltas;
        total.added_files += step.added_files;
        total.replaced_files += step.replaced_files;
        total.removed_files += step.removed_files;
        total.symlinks_updated += step.symlinks_updated;
    }

    let verified_files = if verify {
        let contents = check::verify_contents(&staging.0, cancel)
            .map_err(|error| PipelineError::Archive(format!("verification failed: {error}")))?;
        Some(contents.files)
    } else {
        None
    };

    if let Some(parent) = output_dir.parent() {
        fs::create_dir_all(parent).map_err(|error| PipelineError::Io(error.to_string()))?;
    }
    tooling::move_directory(&staging.0, output_dir, cancel)
        .map_err(|error| PipelineError::Io(format!("moving output: {error}")))?;

    Ok(ApplySequenceReport {
        output: output_dir.to_path_buf(),
        patches_applied: patches.len(),
        applied_deltas: total.applied_deltas,
        added_files: total.added_files,
        replaced_files: total.replaced_files,
        removed_files: total.removed_files,
        symlinks_updated: total.symlinks_updated,
        verified_files,
    })
}

/// Writes `[CS.RIN.RU Info] <Game>.Build.<from>-to-<to>.<branch>.txt` for a converted delta patch.
#[allow(clippy::too_many_arguments)]
fn write_delta_info_file(
    settings: &Settings,
    paths: &Paths,
    directory: &Path,
    target_dir: &Path,
    target: &BuildVersion,
    from_build: &str,
    from_archive: &str,
    delta_stem: &str,
) -> Result<(), String> {
    let existing_record = fs::read_dir(paths.releases_dir())
        .into_iter()
        .flatten()
        .flatten()
        .flat_map(|entry| library::read_records(&entry.path()))
        .find(|record| {
            let rec_dir = record.directory.as_deref().unwrap_or(directory);
            rec_dir == directory && record.archive == target.stem
        });

    let (mut data, known_depots, dlc_apps) = if let Some(record) = existing_record {
        (record.data, record.known_depots, record.dlc_apps)
    } else {
        let mut app_id = target.app_id.clone();
        let mut game_name = target.game_name.clone();
        let mut depots = Vec::new();
        let steamapps = target_dir.join("steamapps");
        if let Ok(entries) = fs::read_dir(&steamapps) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().is_some_and(|ext| ext == "acf") {
                    if let Ok(manifest) = acf::read_manifest(&path) {
                        if manifest.appid.as_deref() == Some(crate::steam::REDIST_APPID) {
                            continue;
                        }
                        if let Some(id) = manifest.appid {
                            app_id = id;
                        }
                        if !manifest.name.is_empty() {
                            game_name = manifest.name;
                        }
                        depots = manifest
                            .installed_depots
                            .into_iter()
                            .map(|depot| TemplateDepot {
                                depot_id: depot.depot_id,
                                depot_name: String::new(),
                                manifest_id: depot.manifest,
                            })
                            .collect();
                        break;
                    }
                }
            }
        }
        (
            TemplateData {
                game_name,
                os: target.platform.os_tag().to_string(),
                branch: target.branch.clone(),
                build_id: target.build_id.clone(),
                build_datetime: String::new(),
                upload_datetime: template::format_utc_datetime(Utc::now()),
                app_id,
                description: String::new(),
                website: None,
                username: settings.uploader.clone(),
                filehost: settings.filehost.clone(),
                upload_date: Utc::now().format("%Y-%m-%d").to_string(),
                depots,
                delta_from_build: Some(from_build.to_string()),
                patch_notes: None,
            },
            Vec::new(),
            BTreeMap::new(),
        )
    };
    data.delta_from_build = Some(from_build.to_string());
    if !settings.include_patch_notes {
        data.patch_notes = None;
    } else if data.patch_notes.is_none() && !data.app_id.is_empty() {
        data.patch_notes = crate::steam::fetch_patch_notes(&data.app_id)
            .ok()
            .flatten()
            .as_ref()
            .map(template::format_patch_notes);
    }

    let release_stem =
        naming::delta_release_stem(&data.game_name, from_build, &data.build_id, &data.branch);
    let custom_template = settings
        .template
        .as_ref()
        .and_then(|path| fs::read_to_string(path).ok());
    let release = template::Release {
        output_dir: directory,
        records_dir: &paths.releases_dir(),
        stem: &release_stem,
        archive: delta_stem,
        known_depots: &known_depots,
        dlc_apps: &dlc_apps,
        delta_from: Some(from_archive),
    };
    template::write_info_files(
        &release,
        Some(&data),
        settings.upload_crew_mode,
        custom_template.as_deref(),
    )?;
    Ok(())
}

/// Finds the latest existing archived build for `(appid, platform, branch)`
/// whose `build_id` differs from `new_build_id`, to use as a delta parent.
pub fn latest_parent_build(
    paths: &Paths,
    directory: &Path,
    appid: &str,
    platform: Platform,
    branch: &str,
    new_build_id: &str,
) -> Option<BuildVersion> {
    discover_builds(paths, directory, Some(appid), Some(platform), Some(branch))
        .into_iter()
        .rfind(|build| build.build_id != new_build_id)
}

/// Finds an existing archived build (full or delta) matching `(appid, platform, branch, build_id)`.
pub fn existing_build(
    paths: &Paths,
    directory: &Path,
    appid: &str,
    platform: Platform,
    branch: &str,
    build_id: &str,
) -> Option<BuildVersion> {
    discover_builds(paths, directory, Some(appid), Some(platform), Some(branch))
        .into_iter()
        .find(|build| build.build_id == build_id)
}

/// Packages `temp` as a verified XDelta3 patch against `parent` in `output_dir`.
/// Returns `(delta_stem, archive_path)`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn pack_against_parent(
    settings: &Settings,
    paths: &Paths,
    output_dir: &Path,
    temp: &Path,
    parent: &BuildVersion,
    appid: &str,
    game_name: &str,
    platform: Platform,
    branch: &str,
    build_id: &str,
    full_stem: &str,
    cancel: &CancellationToken,
    sink: &EventSink,
) -> Result<(String, PathBuf), PipelineError> {
    sink.emit(PackEvent::Log(format!(
        "Unpacking previous build {} ({}) to build XDelta patch...",
        parent.build_id, parent.stem
    )));
    let parent_staging = unpack_for_delta(
        settings,
        &paths.work_dir,
        output_dir,
        &parent.stem,
        None,
        cancel,
    )?;

    let delta_stem = naming::delta_stem(game_name, &parent.build_id, build_id, platform, branch);
    let metadata = DeltaMetadata {
        app_id: appid.to_string(),
        game_name: game_name.to_string(),
        os: platform.os_tag().to_string(),
        branch: branch.to_string(),
        from_build: parent.build_id.clone(),
        to_build: build_id.to_string(),
        from_archive: parent.stem.clone(),
        to_archive: full_stem.to_string(),
    };

    let created = create_delta(
        settings,
        paths,
        &parent_staging.0,
        temp,
        output_dir,
        &delta_stem,
        &metadata,
        cancel,
        sink,
    )?;

    sink.emit(PackEvent::Log(format!(
        "Verifying XDelta patch {} -> {}...",
        parent.build_id, build_id
    )));
    let verify_chain = PatchChain {
        directory: output_dir.to_path_buf(),
        base: parent.stem.clone(),
        patches: vec![PatchLink {
            stem: delta_stem.clone(),
            manifest: created.manifest.clone(),
        }],
    };
    apply_chain_archives(
        settings,
        &paths.work_dir,
        &verify_chain,
        &parent_staging.0,
        None,
        cancel,
        sink,
    )
    .map_err(|error| PipelineError::Archive(format!("delta round-trip verify failed: {error}")))?;

    let diff_report = diff::diff_directories(&parent_staging.0, temp)
        .map_err(|error| PipelineError::Io(format!("delta round-trip diff: {error}")))?;
    if !diff_report.is_empty() {
        return Err(PipelineError::Archive(format!(
            "delta round-trip mismatch: {} added, {} modified, {} removed",
            diff_report.added.len(),
            diff_report.modified.len(),
            diff_report.removed.len()
        )));
    }

    Ok((delta_stem, created.output))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{temp_dir, write_manifest, ManifestFile};

    fn has_xdelta3() -> bool {
        xdelta_binary(&Settings::default()).is_ok()
    }

    fn settings_plain(output: &Path) -> Settings {
        Settings {
            output_dir: Some(output.to_path_buf()),
            skip_compression: true,
            verify_archives: false,
            ..Default::default()
        }
    }

    #[test]
    fn validates_relative_paths() {
        assert!(validate_relative_path("steamapps/common/Game/a.bin").is_ok());
        assert!(validate_relative_path("").is_err());
        assert!(validate_relative_path("/etc/passwd").is_err());
        assert!(validate_relative_path("../escape").is_err());
        assert!(validate_relative_path("a/../b").is_err());
        assert!(validate_relative_path("a\\b").is_err());
    }

    #[test]
    fn parses_build_stems() {
        let parsed = parse_build_stem("R.I.P..-.Game.Build.27504633.Win64.public").unwrap();
        assert_eq!(parsed.build_id, "27504633");
        assert_eq!(parsed.platform, Platform::Win64);
        assert_eq!(parsed.branch, "public");
        assert!(parse_build_stem("Game.Build.1-to-2.Win64.public.xdelta").is_none());
    }

    #[test]
    fn creates_and_applies_sequential_xdelta_chain() {
        if !has_xdelta3() {
            return;
        }
        let root = temp_dir("xdelta-chain");
        let paths = Paths::under(&root);
        let out = root.join("out");
        let settings = settings_plain(&out);
        let cancel = CancellationToken::new();
        let sink = EventSink::noop();

        // Build 1: large repetitive file + small file + removable file.
        let v1 = root.join("v1");
        let v2 = root.join("v2");
        let v3 = root.join("v3");
        fs::create_dir_all(v1.join("data")).unwrap();
        fs::create_dir_all(v2.join("data")).unwrap();
        fs::create_dir_all(v3.join("data")).unwrap();

        let mut big_v1 = vec![0x41u8; 256 * 1024];
        for (i, byte) in big_v1.iter_mut().enumerate() {
            *byte = ((i * 31) & 0xff) as u8;
        }
        let mut big_v2 = big_v1.clone();
        big_v2[1000..1032].fill(0x99);
        let mut big_v3 = big_v2.clone();
        big_v3[200000..200064].fill(0x77);

        fs::write(v1.join("data/pak.bin"), &big_v1).unwrap();
        fs::write(v1.join("data/same.txt"), b"unchanged").unwrap();
        fs::write(v1.join("data/old.txt"), b"remove-me").unwrap();

        fs::write(v2.join("data/pak.bin"), &big_v2).unwrap();
        fs::write(v2.join("data/same.txt"), b"unchanged").unwrap();
        fs::write(v2.join("data/added.txt"), b"hello-v2").unwrap();

        fs::write(v3.join("data/pak.bin"), &big_v3).unwrap();
        fs::write(v3.join("data/same.txt"), b"unchanged").unwrap();
        fs::write(v3.join("data/added.txt"), b"hello-v3-modified").unwrap();

        // Copy v1 as the base archive folder.
        let base_stem = "Game.Build.1.Linux64.public";
        copy_tree(&v1, &out.join(base_stem), &cancel).unwrap();

        let stem_1_2 = naming::delta_stem("Game", "1", "2", Platform::Linux64, "public");
        let meta_1_2 = DeltaMetadata {
            app_id: "10".into(),
            game_name: "Game".into(),
            os: "Linux64".into(),
            branch: "public".into(),
            from_build: "1".into(),
            to_build: "2".into(),
            from_archive: base_stem.into(),
            to_archive: "Game.Build.2.Linux64.public".into(),
        };
        let d1 = create_delta(
            &settings, &paths, &v1, &v2, &out, &stem_1_2, &meta_1_2, &cancel, &sink,
        )
        .unwrap();
        assert_eq!(d1.delta_files, 1);
        assert_eq!(d1.added_files, 1);
        assert_eq!(d1.removed_files, 1);
        assert_eq!(d1.unchanged_files, 1);
        let readme = fs::read_to_string(d1.output.join(README_FILE)).unwrap();
        assert!(readme.contains("Build 1 -> Build 2"));
        assert!(readme.contains("xdelta3 -d -f -s"));
        assert!(!readme.contains("steam-press"));

        let stem_2_3 = naming::delta_stem("Game", "2", "3", Platform::Linux64, "public");
        let meta_2_3 = DeltaMetadata {
            app_id: "10".into(),
            game_name: "Game".into(),
            os: "Linux64".into(),
            branch: "public".into(),
            from_build: "2".into(),
            to_build: "3".into(),
            from_archive: stem_1_2.clone(),
            to_archive: "Game.Build.3.Linux64.public".into(),
        };
        let d2 = create_delta(
            &settings, &paths, &v2, &v3, &out, &stem_2_3, &meta_2_3, &cancel, &sink,
        )
        .unwrap();
        assert_eq!(d2.delta_files, 1);

        // Resolve the 2-hop chain from v1 -> v2 -> v3.
        let chain = resolve_chain(&out, &stem_2_3).unwrap();
        assert_eq!(chain.base, base_stem);
        assert_eq!(chain.patches.len(), 2);
        assert_eq!(chain.patches[0].stem, stem_1_2);
        assert_eq!(chain.patches[1].stem, stem_2_3);

        // Replay the chain onto a fresh copy of v1 and compare with v3.
        let replay = root.join("replay");
        copy_tree(&v1, &replay, &cancel).unwrap();
        apply_chain_archives(
            &settings,
            &paths.work_dir,
            &chain,
            &replay,
            None,
            &cancel,
            &sink,
        )
        .unwrap();
        assert!(diff::diff_directories(&replay, &v3).unwrap().is_empty());
    }

    #[test]
    fn rejects_wrong_base_file_hash() {
        if !has_xdelta3() {
            return;
        }
        let root = temp_dir("xdelta-mismatch");
        let paths = Paths::under(&root);
        let out = root.join("out");
        let settings = settings_plain(&out);
        let cancel = CancellationToken::new();
        let sink = EventSink::noop();

        let v1 = root.join("v1");
        let v2 = root.join("v2");
        fs::create_dir_all(&v1).unwrap();
        fs::create_dir_all(&v2).unwrap();
        fs::write(v1.join("file.bin"), vec![1u8; 4096]).unwrap();
        let mut modified = vec![1u8; 4096];
        modified[10] = 2;
        fs::write(v2.join("file.bin"), &modified).unwrap();

        let created = create_delta(
            &settings,
            &paths,
            &v1,
            &v2,
            &out,
            "patch.xdelta",
            &DeltaMetadata::default(),
            &cancel,
            &sink,
        )
        .unwrap();

        let wrong = root.join("wrong");
        fs::create_dir_all(&wrong).unwrap();
        fs::write(wrong.join("file.bin"), vec![9u8; 4096]).unwrap();
        let err = apply_delta_dir(&settings, &wrong, &created.output, &cancel, &sink).unwrap_err();
        assert!(err.contains("wrong base version"), "{err}");
    }

    #[test]
    fn converts_existing_full_builds_progressively_and_prunes() {
        if !has_xdelta3() {
            return;
        }
        let root = temp_dir("xdelta-convert");
        let paths = Paths::under(&root);
        let game_dir = root.join("outputs/Game-10");
        fs::create_dir_all(&game_dir).unwrap();
        let settings = settings_plain(&root.join("outputs"));
        let cancel = CancellationToken::new();
        let sink = EventSink::noop();

        let make_build = |build_id: &str, payload: &[u8]| {
            let stem = naming::output_stem("Game", build_id, Platform::Linux64, "public");
            let dir = game_dir.join(&stem);
            fs::create_dir_all(dir.join("steamapps/common/Game")).unwrap();
            fs::write(dir.join("steamapps/common/Game/data.bin"), payload).unwrap();
            fs::write(
                dir.join("steamapps/appmanifest_10.acf"),
                format!(
                    "\"AppState\"\n{{\n\"appid\" \"10\"\n\"name\" \"Game\"\n\"StateFlags\" \"4\"\n\
                     \"installdir\" \"Game\"\n\"buildid\" \"{build_id}\"\n\"InstalledDepots\"\n\
                     {{\n\"11\"\n{{\n\"manifest\" \"{build_id}\"\n\"size\" \"{}\"\n}}\n}}\n}}\n",
                    payload.len()
                ),
            )
            .unwrap();
            write_manifest(
                &dir.join("depotcache"),
                11,
                build_id.parse().unwrap(),
                &[ManifestFile::File("data.bin", payload)],
            );
            stem
        };

        let mut p1 = vec![0x22u8; 128 * 1024];
        for (i, b) in p1.iter_mut().enumerate() {
            *b = ((i * 17) & 0xff) as u8;
        }
        let mut p2 = p1.clone();
        p2[500..520].fill(0xaa);
        let mut p3 = p2.clone();
        p3[60000..60040].fill(0xbb);

        let s1 = make_build("100", &p1);
        let s2 = make_build("200", &p2);
        let s3 = make_build("300", &p3);

        let report = convert_chain(
            &ConvertChainOptions {
                settings: &settings,
                paths: &paths,
                directory: &game_dir,
                appid: Some("10"),
                platform: Some(Platform::Linux64),
                branch: Some("public"),
                base_build: Some("100"),
                password: None,
                prune: true,
            },
            &cancel,
            &sink,
        )
        .unwrap();

        assert_eq!(report.base_build, "100");
        assert_eq!(report.steps.len(), 2);
        assert!(report
            .steps
            .iter()
            .all(|s| s.verified && s.pruned && !s.skipped));
        // Base build 100 remains full; full builds 200 and 300 were pruned.
        assert!(game_dir.join(&s1).is_dir());
        assert!(!game_dir.join(&s2).exists());
        assert!(!game_dir.join(&s3).exists());

        // Latest delta chain resolves all the way back to build 100 and verifies.
        let last_delta = &report.steps[1].delta_stem;
        let chain = resolve_chain(&game_dir, last_delta).unwrap();
        assert_eq!(chain.base, s1);
        assert_eq!(chain.patches.len(), 2);
        let verified = check::verify_archive(
            &settings,
            &paths.work_dir,
            &game_dir,
            last_delta,
            None,
            &cancel,
        )
        .unwrap();
        assert_eq!(verified, 1);
    }
}
