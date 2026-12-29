//! Checks finished archives again, and reads those of `steam-clean-backup.sh`.

use crate::acf;
use crate::archive;
use crate::compressor::Compressor;
use crate::config::{Paths, Settings};
use crate::downloader::process::run_streaming;
use crate::downloader::DownloadError;
use crate::events::{CancellationToken, EventSink};
use crate::library::Record;
use crate::platform::Platform;
use crate::template::{TemplateData, TemplateDepot};
use crate::verify::{self, Inventory, VerifyError};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

/// Parts of `<Game>-<appid>-<build>[-<fingerprint>]-<system>`.
#[derive(Debug, PartialEq, Eq)]
struct ScriptName {
    game: String,
    appid: String,
    /// Empty when the script did not know it.
    build_id: String,
    platform: Platform,
}

fn is_number(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

fn script_name(stem: &str, folder: &str) -> Option<ScriptName> {
    let (rest, system) = stem.rsplit_once('-')?;
    let platform = match system {
        "windows" => Platform::Win64,
        "linux" => Platform::Linux64,
        "macos" => Platform::Mac,
        _ => return None,
    };
    let (rest, fingerprint) = match rest.rsplit_once("-manifest-") {
        Some((rest, id)) if id.len() == 20 && id.bytes().all(|b| b.is_ascii_hexdigit()) => {
            (rest, true)
        }
        _ => (rest, false),
    };
    // The folder tells where the name of the game stops.
    let (prefix, build_id) = match rest.strip_prefix(folder) {
        Some("") if fingerprint => (folder, ""),
        Some(build) if build.starts_with('-') => (folder, &build[1..]),
        _ if fingerprint => (rest, ""),
        _ => rest.rsplit_once('-')?,
    };
    let (game, appid) = prefix.rsplit_once('-')?;
    let valid = is_number(appid) && (is_number(build_id) || (fingerprint && build_id.is_empty()));
    valid.then(|| ScriptName {
        game: game.replace('-', " "),
        appid: appid.to_string(),
        build_id: build_id.to_string(),
        platform,
    })
}

/// Archives of `steam-clean-backup.sh` in the output directory. An encrypted
/// one says little besides its name.
pub(crate) fn script_archives(output_dir: &Path) -> Vec<Record> {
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
    let mut records: Vec<Record> = directories
        .iter()
        .flat_map(|directory| entries(directory))
        .filter_map(|path| script_record(&path))
        .collect();
    records.sort_by(|a, b| a.archive.cmp(&b.archive));
    records
}

fn script_record(path: &Path) -> Option<Record> {
    let stem = path.file_name()?.to_str()?.strip_suffix(".7z")?;
    let directory = path.parent()?;
    let folder = directory.file_name().unwrap_or_default().to_string_lossy();
    let name = script_name(stem, &folder)?;
    let sidecar: Value = fs::read_to_string(directory.join(format!("{stem}.7z.csf.json")))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    let field = |key: &str| {
        sidecar
            .get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    let depots = sidecar
        .get("depot_manifests")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|name| verify::parse_manifest_file_name(name.as_str()?))
        .map(|(depot_id, manifest_id)| TemplateDepot {
            depot_id,
            manifest_id,
            ..Default::default()
        })
        .collect();
    Some(Record {
        archive: stem.to_string(),
        directory: Some(directory.to_path_buf()),
        packed_at: modified
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_secs()
            .try_into()
            .ok()?,
        known_depots: Vec::new(),
        dlc_apps: BTreeMap::new(),
        delta_from: None,
        from_script: true,
        data: TemplateData {
            game_name: field("name").unwrap_or(name.game),
            os: name.platform.os_tag().to_string(),
            branch: field("branch").unwrap_or_else(|| "public".to_string()),
            build_id: name.build_id,
            app_id: name.appid,
            depots,
            ..Default::default()
        },
    })
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// Directory of an archive, and its name without extension.
pub type ArchiveKey = (PathBuf, String);

/// Result of verifying one archive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verification {
    pub directory: PathBuf,
    pub archive: String,
    pub verified_at: i64,
    /// Files that matched, or what is wrong.
    pub result: Result<usize, String>,
    /// Size and date of the archive, to notice a replaced one.
    size: u64,
    modified: i64,
}

impl Verification {
    /// Whether the archive is still the one that was verified.
    pub(crate) fn is_about(&self, directory: &Path, stem: &str) -> bool {
        (self.size, self.modified) == fingerprint(directory, stem)
    }
}

fn fingerprint(directory: &Path, stem: &str) -> (u64, i64) {
    let stems: Vec<String> = match crate::delta::resolve_chain(directory, stem) {
        Ok(chain) => chain.all_stems().into_iter().map(str::to_string).collect(),
        Err(_) => vec![stem.to_string()],
    };
    let mut found = (0, 0);
    for stem in &stems {
        let parts = [Compressor::SevenZip, Compressor::Rar]
            .into_iter()
            .filter_map(|compressor| archive::archive_parts(directory, stem, compressor).ok())
            .flatten()
            .chain(
                [directory.join(stem)]
                    .into_iter()
                    .filter(|path| path.is_dir()),
            );
        for metadata in parts.filter_map(|part| fs::metadata(part).ok()) {
            let modified = metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |time| time.as_secs() as i64);
            if metadata.is_file() {
                found.0 += metadata.len();
            }
            found.1 = found.1.max(modified);
        }
    }
    found
}

/// Results of the last verifications.
pub fn verifications(paths: &Paths) -> HashMap<ArchiveKey, Verification> {
    let known: Vec<Verification> = fs::read_to_string(paths.verifications_file())
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    known
        .into_iter()
        .map(|known| ((known.directory.clone(), known.archive.clone()), known))
        .collect()
}

/// Verifies an archive and remembers the result, unless the check itself was
/// not possible.
pub fn verify_and_remember(
    settings: &Settings,
    paths: &Paths,
    key: &ArchiveKey,
    password: Option<&str>,
    cancel: &CancellationToken,
) -> Result<usize, VerifyError> {
    let (directory, stem) = key;
    let (size, modified) = fingerprint(directory, stem);
    let result = verify_archive(settings, &paths.work_dir, directory, stem, password, cancel);
    let outcome = match &result {
        Ok(files) => Ok(*files),
        Err(VerifyError::Failed(error)) => Err(error.clone()),
        Err(VerifyError::Cancelled | VerifyError::Unavailable(_)) => return result,
    };
    let mut known = verifications(paths);
    // Forget deleted archives, but not those of a drive that is not connected.
    known.retain(|(directory, stem), _| {
        !directory.is_dir() || archive::output_exists(directory, stem)
    });
    known.insert(
        key.clone(),
        Verification {
            directory: directory.clone(),
            archive: stem.clone(),
            verified_at: Utc::now().timestamp(),
            result: outcome,
            size,
            modified,
        },
    );
    let mut known: Vec<_> = known.into_values().collect();
    known.sort_by(|a, b| (&a.directory, &a.archive).cmp(&(&b.directory, &b.archive)));
    let save = || -> io::Result<()> {
        fs::create_dir_all(&paths.data_dir)?;
        let path = paths.verifications_file();
        let temporary = path.with_extension("tmp");
        fs::write(&temporary, serde_json::to_string_pretty(&known)?)?;
        fs::rename(temporary, path)
    };
    save().map_err(|error| VerifyError::Unavailable(format!("saving the result: {error}")))?;
    result
}

/// Proves that an archive still holds exactly the files Steam published, from
/// the depot manifests stored inside. Returns how many files were checked.
/// Needs room in `work_dir` for the unpacked game.
pub fn verify_archive(
    settings: &Settings,
    work_dir: &Path,
    directory: &Path,
    stem: &str,
    password: Option<&str>,
    cancel: &CancellationToken,
) -> Result<usize, VerifyError> {
    let plain = directory.join(stem);
    if plain.is_dir() && crate::delta::read_sidecar(directory, stem).is_none() {
        return verify_contents(&plain, cancel).map(|contents| contents.files);
    }
    let staging = unpack(settings, work_dir, directory, stem, password, cancel)?;
    verify_contents(&staging.0, cancel).map(|contents| contents.files)
}

const STAGING: &str = ".steam-press-unpacked-";

/// Deletes what a run that was killed left behind.
fn remove_abandoned(parent: &Path) {
    // Without /proc, there is no telling whether a run is still going.
    if !Path::new("/proc/self").exists() {
        return;
    }
    for entry in fs::read_dir(parent).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let process = name
            .strip_prefix(STAGING)
            .and_then(|rest| rest.split_once('-'))
            .map(|(process, _)| process)
            .filter(|process| is_number(process));
        if process.is_some_and(|process| !Path::new("/proc").join(process).exists()) {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

/// Temporary directory, deleted when it is no longer needed.
pub(crate) struct Staging(pub PathBuf);

impl Staging {
    pub(crate) fn new(parent: &Path) -> io::Result<Self> {
        let number = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = parent.join(format!("{STAGING}{}-{number}", std::process::id()));
        fs::create_dir_all(parent)?;
        remove_abandoned(parent);
        fs::create_dir(&path)?;
        Ok(Self(path))
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Checks the checksums of an archive (or delta chain) and unpacks it below `parent`.
pub(crate) fn unpack(
    settings: &Settings,
    parent: &Path,
    directory: &Path,
    stem: &str,
    password: Option<&str>,
    cancel: &CancellationToken,
) -> Result<Staging, VerifyError> {
    let chain = crate::delta::resolve_chain(directory, stem).map_err(VerifyError::Failed)?;
    if !chain.is_delta() {
        return unpack_single(settings, parent, directory, stem, password, cancel);
    }

    let base_plain = directory.join(&chain.base);
    let staging = if base_plain.is_dir() {
        let staging = Staging::new(parent)
            .map_err(|error| VerifyError::Unavailable(format!("{}: {error}", parent.display())))?;
        copy_dir_recursive(&base_plain, &staging.0, cancel)
            .map_err(|error| VerifyError::Unavailable(format!("copying base: {error}")))?;
        staging
    } else {
        unpack_single(settings, parent, directory, &chain.base, password, cancel)?
    };

    crate::delta::apply_chain_archives(
        settings,
        parent,
        &chain,
        &staging.0,
        password,
        cancel,
        &EventSink::noop(),
    )?;
    Ok(staging)
}

fn copy_dir_recursive(source: &Path, target: &Path, cancel: &CancellationToken) -> io::Result<()> {
    fs::create_dir_all(target)?;
    for entry in fs::read_dir(source)? {
        if cancel.is_cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        let entry = entry?;
        let dest = target.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_dir_recursive(&entry.path(), &dest, cancel)?;
        } else if kind.is_symlink() {
            let link = fs::read_link(entry.path())?;
            verify::make_link(&link.to_string_lossy(), &dest)?;
        } else {
            fs::copy(entry.path(), dest)?;
        }
    }
    Ok(())
}

/// Checks the checksums of a single archive and unpacks it below `parent`.
pub(crate) fn unpack_single(
    settings: &Settings,
    parent: &Path,
    directory: &Path,
    stem: &str,
    password: Option<&str>,
    cancel: &CancellationToken,
) -> Result<Staging, VerifyError> {
    let found = [Compressor::SevenZip, Compressor::Rar]
        .into_iter()
        .find_map(|compressor| {
            let parts = archive::archive_parts(directory, stem, compressor).ok()?;
            Some((compressor, parts.into_iter().next()?))
        });
    let Some((compressor, first)) = found else {
        return Err(VerifyError::Unavailable(
            "the archive is missing".to_string(),
        ));
    };
    check_sums(directory, stem, cancel)?;

    let staging = Staging::new(parent)
        .map_err(|error| VerifyError::Unavailable(format!("{}: {error}", parent.display())))?;
    let password = password
        .filter(|password| !password.is_empty())
        .unwrap_or_else(|| settings.archive_password());
    extract(settings, compressor, &first, &staging.0, password, cancel)?;
    Ok(staging)
}

/// Compares the archive with its `sha256sum` file, if there is one.
fn check_sums(directory: &Path, stem: &str, cancel: &CancellationToken) -> Result<(), VerifyError> {
    let sums = [
        archive::checksum_manifest_path(directory, stem),
        directory.join(format!("{stem}.7z.sha256")),
    ];
    let Some(sums) = sums.iter().find(|path| path.is_file()) else {
        return Ok(());
    };
    for line in fs::read_to_string(sums)
        .map_err(|error| error.to_string())?
        .lines()
    {
        if cancel.is_cancelled() {
            return Err(VerifyError::Cancelled);
        }
        let Some((expected, name)) = line.split_once("  ") else {
            continue;
        };
        if name.contains(['/', '\\']) {
            return Err(VerifyError::Failed(format!("unexpected name {name:?}")));
        }
        let actual = archive::sha256_file(&directory.join(name))
            .map_err(|error| VerifyError::Failed(format!("{name}: {error}")))?;
        if !actual.eq_ignore_ascii_case(expected) {
            return Err(VerifyError::Failed(format!(
                "{name} differs from its SHA-256 checksum"
            )));
        }
    }
    Ok(())
}

fn extract(
    settings: &Settings,
    compressor: Compressor,
    archive: &Path,
    target: &Path,
    password: &str,
    cancel: &CancellationToken,
) -> Result<(), VerifyError> {
    let binary =
        archive::compressor_binary(compressor, settings).map_err(VerifyError::Unavailable)?;
    let run = |arguments: &[&str]| -> Result<String, VerifyError> {
        let mut command = Command::new(&binary);
        command
            .args(arguments)
            .arg(format!("-p{password}"))
            .arg(archive);
        if arguments[0] == "x" {
            match compressor {
                Compressor::SevenZip => command.arg(format!("-o{}", target.display())),
                Compressor::Rar => command.arg(format!("{}/", target.display())),
            };
        }
        let output = run_streaming(command, cancel, &EventSink::noop()).map_err(|error| {
            if error == DownloadError::Cancelled {
                VerifyError::Cancelled
            } else {
                VerifyError::Unavailable(error.to_string())
            }
        })?;
        if output.code == 0 {
            return Ok(output.output);
        }
        let text = output.output.to_ascii_lowercase();
        let has = |words: &[&str]| words.iter().any(|word| text.contains(word));
        Err(if has(&["wrong password", "incorrect password"]) {
            VerifyError::Unavailable(WRONG_PASSWORD.to_string())
        } else if has(&["no space left", "not enough space", "permission denied"]) {
            VerifyError::Unavailable("the archive could not be written to disk".to_string())
        } else {
            VerifyError::Failed(format!(
                "the archive cannot be unpacked (exit code {})",
                output.code
            ))
        })
    };
    let mut links = false;
    if compressor == Compressor::SevenZip {
        let listing = run(&["l", "-slt"])?;
        links = has_links(&listing)?;
        let size: u64 = listing
            .lines()
            .filter_map(|line| line.strip_prefix("Size = ")?.parse::<u64>().ok())
            .sum();
        let needed = size.saturating_add(settings.disk_margin_mb.saturating_mul(1024 * 1024));
        if fs2::available_space(target).is_ok_and(|free| free < needed) {
            return Err(VerifyError::Unavailable(format!(
                "unpacking this archive needs {:.1} GiB free in {}",
                needed as f64 / f64::from(1u32 << 30),
                target.parent().unwrap_or(target).display()
            )));
        }
    }
    run(if links {
        // 7-Zip skips the links that go through another link otherwise.
        &["x", "-y", "-snld20"]
    } else {
        &["x", "-y"]
    })
    .map(|_| ())
}

/// Whether a `7z l -slt` listing has symbolic links. Refuses files stored
/// below one: unpacking them could write anywhere.
fn has_links(listing: &str) -> Result<bool, String> {
    let mut path = "";
    let mut paths = Vec::new();
    let mut links = HashSet::new();
    for line in listing.lines() {
        if let Some(value) = line.strip_prefix("Path = ") {
            path = value;
            paths.push(value);
        } else if let Some(attributes) = line.strip_prefix("Attributes = ") {
            let is_link = |word: &str| word.len() == 10 && word.starts_with('l');
            if attributes.split_whitespace().any(is_link) {
                links.insert(path);
            }
        }
    }
    let below = paths.iter().find(|path| {
        path.match_indices('/')
            .any(|(index, _)| links.contains(&path[..index]))
    });
    match below {
        Some(path) => Err(format!("{path} is stored below a symbolic link")),
        None => Ok(!links.is_empty()),
    }
}

pub const WRONG_PASSWORD: &str = "the archive has another password";

/// An unpacked archive whose files are all proven intact.
pub(crate) struct Contents {
    pub files: usize,
    /// Folder of the game, and what it holds.
    pub game: PathBuf,
    pub inventory: Inventory,
    /// Steam's manifest of the installed game, if the archive has one.
    pub app_manifest: Option<PathBuf>,
}

/// Checks an unpacked archive of either tool.
pub(crate) fn verify_contents(
    root: &Path,
    cancel: &CancellationToken,
) -> Result<Contents, VerifyError> {
    let check = |depots: &[(String, String)], cache: &Path, game: &Path| {
        let inventory = Inventory::load(depots, &[cache.to_path_buf()])?;
        inventory.verify(game, cancel)?;
        let unexpected = inventory
            .unexpected_files(game)
            .map_err(|error| error.to_string())?;
        if !unexpected.is_empty() {
            return Err(VerifyError::Failed(format!(
                "{} files are not part of the official build:\n{}",
                unexpected.len(),
                verify::summarize(&unexpected)
            )));
        }
        Ok(inventory)
    };
    let manifests = |cache: &Path| {
        let found = verify::manifests_in(cache).map_err(|error| error.to_string())?;
        if found.is_empty() {
            return Err(VerifyError::Failed(
                "it has no depot manifests, so its files cannot be compared with Steam's; \
                 it was made by an older version"
                    .to_string(),
            ));
        }
        Ok(found)
    };

    if root.join("metadata/backup.json").is_file() {
        let cache = root.join("metadata/depotcache");
        let game = root.join("game");
        let inventory = check(&manifests(&cache)?, &cache, &game)?;
        let app_manifest = fs::read_dir(root.join("metadata"))
            .map_err(|error| error.to_string())?
            .flatten()
            .map(|entry| entry.path())
            .find(|path| path.extension().is_some_and(|extension| extension == "acf"));
        return Ok(Contents {
            files: inventory.entries.len(),
            game,
            inventory,
            app_manifest,
        });
    }

    let cache = root.join("depotcache");
    let mut remaining = manifests(&cache)?;
    let steamapps = root.join("steamapps");
    let mut apps = Vec::new();
    for entry in fs::read_dir(&steamapps).map_err(|error| format!("steamapps: {error}"))? {
        let path = entry.map_err(|error| error.to_string())?.path();
        if path.extension().is_some_and(|extension| extension == "acf") {
            let manifest = acf::read_manifest(&path)?;
            let folder = manifest.installdir.unwrap_or_default();
            if folder.is_empty() || crate::naming::install_dir(&folder) != folder {
                return Err(VerifyError::Failed(format!("unsafe folder {folder:?}")));
            }
            let depots: Vec<(String, String)> = manifest
                .installed_depots
                .into_iter()
                .map(|depot| (depot.depot_id, depot.manifest))
                .collect();
            let shared = manifest.appid.as_deref() == Some(crate::steam::REDIST_APPID);
            apps.push((shared, folder, depots, path));
        }
    }
    // Shared redistributables have their own folder. Every other manifest,
    // even of a depot the app manifest does not list, is about the game.
    apps.sort_by_key(|(shared, ..)| !shared);
    if apps.iter().filter(|(shared, ..)| !shared).count() != 1 {
        return Err(VerifyError::Failed(
            "it does not contain exactly one game".to_string(),
        ));
    }
    let mut files = 0;
    let mut found = None;
    for (shared, folder, depots, path) in apps {
        let depots = if shared {
            remaining.retain(|depot| !depots.contains(depot));
            depots
        } else {
            if let Some(missing) = depots.iter().find(|depot| !remaining.contains(depot)) {
                return Err(VerifyError::Failed(format!(
                    "the manifest of depot {} is missing",
                    missing.0
                )));
            }
            remaining.clone()
        };
        let game = steamapps.join("common").join(folder);
        let inventory = check(&depots, &cache, &game)?;
        files += inventory.entries.len();
        if !shared {
            found = Some((game, inventory, path));
        }
    }
    let (game, inventory, path) = found.ok_or_else(|| "the game is missing".to_string())?;
    Ok(Contents {
        files,
        game,
        inventory,
        app_manifest: Some(path),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{temp_dir, write_manifest, ManifestFile};

    #[test]
    fn reads_the_names_given_by_the_script() {
        let parse = |stem: &str, folder: &str| {
            script_name(stem, folder).map(|name| (name.game, name.appid, name.build_id))
        };
        let expected = |game: &str, appid: &str, build: &str| {
            Some((game.to_string(), appid.to_string(), build.to_string()))
        };
        assert_eq!(
            parse("Left-4-Dead-2-550-123-windows", "Left-4-Dead-2-550"),
            expected("Left 4 Dead 2", "550", "123")
        );
        assert_eq!(
            parse("Left-4-Dead-2-550-123-windows", "elsewhere"),
            expected("Left 4 Dead 2", "550", "123")
        );
        let unknown = "X4-Foundations-392160-manifest-e5ad85935b4d1e22536c-linux";
        assert_eq!(
            parse(unknown, "X4-Foundations-392160"),
            expected("X4 Foundations", "392160", "")
        );
        assert_eq!(
            parse(
                "Mar-5167550-7-manifest-e5ad85935b4d1e22536c-macos",
                "Mar-5167550"
            ),
            expected("Mar", "5167550", "7")
        );
        for other in [
            "Mar.Build.27267608.Win64.public",
            "a-b-c-windows",
            "x-1-2-mixed",
        ] {
            assert_eq!(parse(other, ""), None);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn staging_directories_do_not_accumulate() {
        let root = temp_dir("staging");
        let abandoned = root.join(format!("{STAGING}4294967295-0"));
        let other = root.join(format!("{STAGING}notes"));
        fs::create_dir_all(abandoned.join("game")).unwrap();
        fs::create_dir(&other).unwrap();
        let first = Staging::new(&root).unwrap();
        let second = Staging::new(&root).unwrap();
        assert!(!abandoned.exists());
        assert!(other.exists() && first.0.exists() && second.0.exists());
        let path = first.0.clone();
        drop(first);
        assert!(!path.exists());
    }

    #[test]
    fn remembers_results_until_the_archive_changes() {
        let paths = Paths::under(temp_dir("verifications"));
        let directory = paths.output_dir.clone();
        let packed = directory.join("Packed");
        fs::create_dir_all(&packed).unwrap();
        let key = (directory.clone(), "Packed".to_string());
        let run = |key: &ArchiveKey| {
            let cancel = CancellationToken::new();
            verify_and_remember(&Settings::default(), &paths, key, None, &cancel)
        };
        // It has no manifests, which is a result.
        assert!(run(&key).is_err());
        let known = verifications(&paths);
        assert!(known[&key].result.is_err() && known[&key].is_about(&directory, "Packed"));
        // A missing archive is not.
        assert!(run(&(directory.clone(), "Other".to_string())).is_err());
        assert_eq!(verifications(&paths).len(), 1);

        fs::remove_dir(&packed).unwrap();
        fs::write(directory.join("Packed.7z"), b"replaced").unwrap();
        assert!(!known[&key].is_about(&directory, "Packed"));
    }

    #[test]
    fn refuses_files_stored_below_a_link() {
        let entry = |path: &str, mode: &str| format!("Path = {path}\nAttributes = A {mode}\n\n");
        let plain = entry("game/a", "-rw-r--r--");
        assert_eq!(has_links(&plain), Ok(false));
        let link = plain + &entry("game/b", "lrwxrwxrwx");
        assert_eq!(has_links(&link), Ok(true));
        assert!(has_links(&(link + &entry("game/b/c", "-rw-r--r--"))).is_err());
    }

    #[test]
    fn verifies_unpacked_archives_of_both_tools() {
        let cancel = CancellationToken::new();
        let root = temp_dir("check");
        fs::create_dir_all(root.join("steamapps/common/Game")).unwrap();
        fs::write(root.join("steamapps/common/Game/a"), b"a").unwrap();
        fs::write(
            root.join("steamapps/appmanifest_10.acf"),
            "\"AppState\"\n{\n\"appid\" \"10\"\n\"name\" \"Game\"\n\"installdir\" \"Game\"\n\
             \"buildid\" \"1\"\n\"InstalledDepots\"\n{\n\"11\"\n{\n\"manifest\" \"1\"\n\
             \"size\" \"1\"\n}\n}\n}\n",
        )
        .unwrap();
        assert!(verify_contents(&root, &cancel).is_err());
        write_manifest(
            &root.join("depotcache"),
            11,
            1,
            &[ManifestFile::File("a", b"a")],
        );
        assert_eq!(verify_contents(&root, &cancel).unwrap().files, 1);
        fs::write(root.join("steamapps/common/Game/b"), b"b").unwrap();
        assert!(verify_contents(&root, &cancel).is_err());

        let root = temp_dir("check-script");
        fs::create_dir_all(root.join("game")).unwrap();
        fs::write(root.join("game/a"), b"a").unwrap();
        write_manifest(
            &root.join("metadata/depotcache"),
            11,
            1,
            &[ManifestFile::File("a", b"a")],
        );
        fs::write(root.join("metadata/backup.json"), b"{}").unwrap();
        assert_eq!(verify_contents(&root, &cancel).unwrap().files, 1);
        fs::write(root.join("game/a"), b"b").unwrap();
        assert!(verify_contents(&root, &cancel).is_err());
    }
}
