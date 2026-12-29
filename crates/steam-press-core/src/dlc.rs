//! DLC of a game: which ones the download contains, and the download of those
//! that Steam publishes as separate apps.

use crate::downloader::{DepotSelector, DownloadError, DownloadReport, DownloadRequest};
use crate::events::{CancellationToken, EventSink, PackEvent};
use crate::platform::Platform;
use crate::steam::DepotEntry;
use crate::verify::{self, Inventory, VerifyError};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

/// A DLC announced by the game.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Candidate {
    pub appid: String,
    /// Its depots inside the game's own app, for the requested system.
    pub game_depots: Vec<String>,
    /// The game's app has depots for it, for this system or another.
    pub in_game: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Status {
    Included,
    /// Steam only unlocks something in the game, or has nothing to download.
    NoFiles,
    OtherSystem,
    NotOwned,
    /// A separate app, which SteamCMD did not install with the game.
    NotAttempted,
    Failed(String),
    Unknown(String),
}

impl Status {
    pub fn key(&self) -> &'static str {
        match self {
            Self::Included => "included",
            Self::NoFiles => "noFiles",
            Self::OtherSystem => "otherSystem",
            Self::NotOwned => "notOwned",
            Self::NotAttempted => "notAttempted",
            Self::Failed(_) => "failed",
            Self::Unknown(_) => "unknown",
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Self::Included => "included".to_string(),
            Self::NoFiles => "no files of its own".to_string(),
            Self::OtherSystem => "no files for this system or language".to_string(),
            Self::NotOwned => "not available to this account".to_string(),
            Self::NotAttempted => "not included; needs DepotDownloader".to_string(),
            Self::Failed(error) => format!("not included: {error}"),
            Self::Unknown(error) => format!("unknown: {error}"),
        }
    }

    /// Whether files that may exist for this system are absent.
    pub fn is_missing(&self) -> bool {
        !matches!(self, Self::Included | Self::NoFiles | Self::OtherSystem)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Outcome {
    pub appid: String,
    pub name: String,
    pub status: Status,
    /// Depots in the archive that do not belong to the game's own app.
    pub depots: Vec<DepotEntry>,
}

fn text(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.trim().to_string(),
        Some(Value::Number(number)) => number.to_string(),
        _ => String::new(),
    }
}

fn app_ids(value: Option<&Value>) -> Vec<String> {
    text(value)
        .split(|character: char| !character.is_ascii_digit())
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .collect()
}

/// Depots stored by this app, with whether the engines would select them.
fn own_depots(app: &Value, platform: Platform) -> Vec<(&String, &Value, bool)> {
    app.get("depots")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter(|(id, depot)| id.parse::<u64>().is_ok() && depot.get("depotfromapp").is_none())
        .map(|(id, depot)| {
            let config = |key: &str| text(depot.get("config").and_then(|config| config.get(key)));
            let (systems, arch, language) =
                (config("oslist"), config("osarch"), config("language"));
            let applies = (systems.is_empty()
                || systems
                    .split(',')
                    .any(|system| system.trim() == platform.steamcmd_platform()))
                && (arch.is_empty()
                    || platform
                        .bitness()
                        .is_none_or(|bitness| bitness.to_string() == arch))
                && (language.is_empty() || language == "english");
            (id, depot, applies)
        })
        .collect()
}

/// DLC listed in the metadata of the game.
pub fn candidates(appid: &str, platform: Platform, app: &Value) -> Vec<Candidate> {
    let mut found: BTreeMap<u64, Candidate> = BTreeMap::new();
    let listed = app_ids(app.pointer("/extended/listofdlc"))
        .into_iter()
        .map(|id| (id, None));
    let stored = own_depots(app, platform)
        .into_iter()
        .flat_map(|(depot_id, depot, applies)| {
            app_ids(depot.get("dlcappid"))
                .into_iter()
                .map(move |id| (id, Some((depot_id, applies))))
        });
    for (id, depot) in listed.chain(stored) {
        let Some(number) = id.parse().ok().filter(|_| id != appid) else {
            continue;
        };
        let candidate = found.entry(number).or_default();
        candidate.appid = id;
        if let Some((depot_id, applies)) = depot {
            candidate.in_game = true;
            if applies {
                candidate.game_depots.push(depot_id.clone());
            }
        }
    }
    found.into_values().collect()
}

/// The game being packed, once its own files are downloaded.
pub struct Game<'a> {
    pub appid: &'a str,
    /// Request that downloaded the game.
    pub request: &'a DownloadRequest,
    /// Folder of the game in the work directory.
    pub folder: &'a Path,
    /// Whether the engine can download a single depot.
    pub single_depots: bool,
    pub disk_margin: u64,
}

pub type Fetch<'a> = dyn Fn(&str) -> Result<Value, String> + 'a;
pub type Download<'a> = dyn FnMut(&DownloadRequest) -> Result<DownloadReport, DownloadError> + 'a;

/// Completes the download with the DLC published as separate apps. A DLC that
/// cannot be added never stops the game: its files are only merged once proven
/// intact and free of conflicts.
pub fn acquire(
    game: &Game<'_>,
    candidates: &[Candidate],
    fetch: &Fetch<'_>,
    download: &mut Download<'_>,
    cancel: &CancellationToken,
    sink: &EventSink,
) -> Result<Vec<Outcome>, DownloadError> {
    let mut outcomes = Vec::new();
    for candidate in candidates {
        if cancel.is_cancelled() {
            return Err(DownloadError::Cancelled);
        }
        let outcome = acquire_one(game, candidate, fetch, download, cancel, sink)?;
        sink.emit(PackEvent::Log(format!(
            "DLC {} {}: {}",
            outcome.appid,
            outcome.name,
            outcome.status.describe()
        )));
        outcomes.push(outcome);
    }
    Ok(outcomes)
}

fn acquire_one(
    game: &Game<'_>,
    candidate: &Candidate,
    fetch: &Fetch<'_>,
    download: &mut Download<'_>,
    cancel: &CancellationToken,
    sink: &EventSink,
) -> Result<Outcome, DownloadError> {
    let request = game.request;
    let mut outcome = Outcome {
        appid: candidate.appid.clone(),
        name: String::new(),
        status: Status::NoFiles,
        depots: Vec::new(),
    };
    let present = |depot_id: &str| -> Option<String> {
        verify::manifests_in(&request.work_dir.join("depotcache"))
            .ok()?
            .into_iter()
            .find(|(depot, _)| depot == depot_id)
            .map(|(_, manifest)| manifest)
    };
    let in_game = if candidate
        .game_depots
        .iter()
        .any(|depot| present(depot).is_some())
    {
        Some(Status::Included)
    } else if !candidate.game_depots.is_empty() {
        Some(Status::NotOwned)
    } else {
        candidate.in_game.then_some(Status::OtherSystem)
    };

    let app = match fetch(&candidate.appid) {
        Ok(app) => app,
        Err(error) => {
            outcome.status = in_game.unwrap_or(Status::Unknown(error));
            return Ok(outcome);
        }
    };
    outcome.name = text(app.pointer("/common/name"));
    let parents: Vec<String> = ["/extended/dlcforappid", "/common/parent"]
        .iter()
        .flat_map(|key| app_ids(app.pointer(key)))
        .collect();
    if parents.iter().any(|parent| parent != game.appid) {
        outcome.status = in_game.unwrap_or(Status::Unknown("it belongs to another game".into()));
        return Ok(outcome);
    }
    let hidden = app.get("common").is_none()
        || app.get("_missing_token").and_then(Value::as_bool) == Some(true);
    if in_game.is_none() && hidden {
        outcome.status = Status::Unknown("Steam does not publish its details".to_string());
        return Ok(outcome);
    }

    let mut statuses: Vec<Status> = in_game.into_iter().collect();
    for (depot_id, depot, applies) in own_depots(&app, request.platform) {
        let owner = text(depot.get("dlcappid"));
        let manifest = depot.get("manifests").and_then(|manifests| {
            manifests
                .get(request.branch.as_str())
                .or_else(|| manifests.get("public"))
        });
        let Some(manifest) = manifest else { continue };
        if candidate.game_depots.contains(depot_id)
            || !(owner.is_empty() || owner == candidate.appid)
        {
            continue;
        }
        if !applies {
            statuses.push(Status::OtherSystem);
            continue;
        }
        let size = text(manifest.get("size")).parse::<u64>().ok();
        let result = match present(depot_id) {
            Some(manifest_id) => Ok(manifest_id),
            None if !game.single_depots => Err(Status::NotAttempted),
            None => {
                sink.emit(PackEvent::Log(format!(
                    "Downloading DLC {} {} (depot {depot_id})",
                    outcome.appid, outcome.name
                )));
                download_depot(game, &outcome.appid, depot_id, size, download, cancel)?
            }
        };
        match result {
            Ok(manifest_id) => {
                outcome.depots.push(DepotEntry {
                    depot_id: depot_id.clone(),
                    name: Some(text(depot.get("name")))
                        .filter(|name| !name.is_empty())
                        .unwrap_or_else(|| outcome.name.clone()),
                    manifest_id,
                    dlc_appid: Some(candidate.appid.clone()),
                    size_bytes: size,
                    shared_owner: None,
                    os_list: None,
                    os_arch: None,
                    language: None,
                });
                statuses.push(Status::Included);
            }
            Err(status) => statuses.push(status),
        }
    }
    // The worst news first: a DLC that is only partly there is not included.
    let missing = statuses.iter().find(|status| status.is_missing()).cloned();
    outcome.status = if let Some(missing) = missing {
        missing
    } else if statuses.contains(&Status::Included) {
        Status::Included
    } else {
        statuses.pop().unwrap_or(Status::NoFiles)
    };
    Ok(outcome)
}

/// Downloads one depot aside, then adds it to the game.
fn download_depot(
    game: &Game<'_>,
    dlc_appid: &str,
    depot_id: &str,
    size: Option<u64>,
    download: &mut Download<'_>,
    cancel: &CancellationToken,
) -> Result<Result<String, Status>, DownloadError> {
    let needed = size.unwrap_or(0).saturating_add(game.disk_margin);
    if fs2::available_space(&game.request.work_dir).is_ok_and(|free| free < needed) {
        return Ok(Err(Status::Failed("not enough disk space".to_string())));
    }
    // This prefix keeps it out of the game's files if the job is interrupted.
    let work_dir = game
        .request
        .work_dir
        .join(".steam-press-dlc")
        .join(depot_id);
    let _ = fs::remove_dir_all(&work_dir);
    let request = DownloadRequest {
        appid: dlc_appid.to_string(),
        depots: vec![DepotSelector {
            depot_id: depot_id.to_string(),
            manifest_id: None,
        }],
        work_dir: work_dir.clone(),
        ..game.request.clone()
    };
    let result = match download(&request) {
        Ok(_) => merge(game, &request, depot_id, cancel),
        Err(DownloadError::Cancelled) => return Err(DownloadError::Cancelled),
        Err(DownloadError::NoSubscription | DownloadError::NotOffered(_)) => Err(Status::NotOwned),
        Err(error) => Err(Status::Failed(error.to_string())),
    };
    let _ = fs::remove_dir_all(&work_dir);
    if cancel.is_cancelled() {
        return Err(DownloadError::Cancelled);
    }
    Ok(result)
}

fn merge(
    game: &Game<'_>,
    dlc: &DownloadRequest,
    depot_id: &str,
    cancel: &CancellationToken,
) -> Result<String, Status> {
    let failed = |error: String| Status::Failed(error);
    let io = |error: std::io::Error| Status::Failed(error.to_string());
    let load = |cache: &Path| -> Result<Inventory, Status> {
        let depots = verify::manifests_in(cache).map_err(io)?;
        Inventory::load(&depots, &[cache.to_path_buf()]).map_err(failed)
    };
    let extra = load(&dlc.work_dir.join("depotcache"))?;
    if extra.depots.len() != 1 || extra.depots[0].depot_id != depot_id {
        return Err(Status::Failed("Steam delivered another depot".to_string()));
    }
    let root = dlc
        .work_dir
        .join("steamapps/common")
        .join(game.folder.file_name().unwrap_or_default());
    extra.restore_links(&root).map_err(io)?;
    extra.verify(&root, cancel).map_err(|error| match error {
        VerifyError::Cancelled => Status::Failed("cancelled".to_string()),
        VerifyError::Failed(message) | VerifyError::Unavailable(message) => Status::Failed(message),
    })?;

    // Look for conflicts before touching the game.
    let cache = game.request.work_dir.join("depotcache");
    let base = load(&cache)?;
    let mut added = Vec::new();
    for (path, entry) in &extra.entries {
        let conflict = || Status::Failed(format!("{path} conflicts with a file of the game"));
        if let Some(existing) = base.entries.get(path) {
            if existing != entry {
                return Err(conflict());
            }
            continue;
        }
        let inside_file = path
            .match_indices('/')
            .any(|(index, _)| base.entries.contains_key(&path[..index]));
        if inside_file || fs::symlink_metadata(game.folder.join(path)).is_ok() {
            return Err(conflict());
        }
        added.push(path);
    }
    for path in added {
        let target = game.folder.join(path);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(io)?;
        }
        fs::rename(root.join(path), target).map_err(io)?;
    }
    extra.save_manifests(&cache).map_err(io)?;
    Ok(extra.depots[0].manifest_id.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::downloader::Credentials;
    use crate::queue::GameJob;
    use crate::test_support::{temp_dir, write_manifest, ManifestFile};
    use serde_json::json;

    #[test]
    fn finds_dlc_in_the_list_and_in_the_depots() {
        let app = json!({
            "extended": {"listofdlc": "30,20"},
            "depots": {
                "11": {"config": {"oslist": "windows"}},
                "21": {"dlcappid": "20", "config": {"oslist": "windows", "osarch": "64"}},
                "22": {"dlcappid": "20", "config": {"oslist": "linux"}},
                "41": {"dlcappid": "40", "config": {"oslist": "macos"}},
            }
        });
        let found = candidates("10", Platform::Win64, &app);
        let summary: Vec<_> = found
            .iter()
            .map(|dlc| (dlc.appid.as_str(), dlc.in_game, dlc.game_depots.len()))
            .collect();
        assert_eq!(
            summary,
            [("20", true, 1), ("30", false, 0), ("40", true, 0)]
        );
        assert_eq!(
            candidates("10", Platform::Win32, &app)[0].game_depots.len(),
            0
        );
    }

    #[test]
    fn adds_separate_dlc_without_touching_the_game() {
        let work_dir = temp_dir("dlc");
        let folder = work_dir.join("steamapps/common/Game");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("game.bin"), b"game").unwrap();
        let cache = work_dir.join("depotcache");
        write_manifest(&cache, 11, 1, &[ManifestFile::File("game.bin", b"game")]);

        let mut request = DownloadRequest::for_job(
            GameJob::new(Platform::Win64, "10"),
            Credentials::anonymous(),
            &work_dir,
        );
        request.install_dir = Some("Game".to_string());
        let mut game = Game {
            appid: "10",
            request: &request,
            folder: &folder,
            single_depots: true,
            disk_margin: 0,
        };
        let fetch = |appid: &str| match appid {
            "70" => Err("offline".to_string()),
            "90" => Ok(json!({"extended": {"dlcforappid": "10"}})),
            "60" => Ok(json!({"common": {"name": "Hat"}, "extended": {"dlcforappid": "10"}})),
            "80" => Ok(json!({"common": {"name": "Other"}, "extended": {"dlcforappid": "99"}})),
            _ => Ok(json!({
                "common": {"name": format!("DLC {appid}")},
                "extended": {"dlcforappid": "10"},
                "depots": {
                    appid: {"manifests": {"public": {"gid": "5", "size": "3"}}},
                    "999": {"config": {"oslist": "linux"}, "manifests": {"public": {}}},
                }
            })),
        };
        let mut download = |request: &DownloadRequest| {
            let id = request.depots[0].depot_id.clone();
            if id == "50" {
                return Err(DownloadError::NoSubscription);
            }
            let root = request.work_dir.join("steamapps/common/Game");
            fs::create_dir_all(root.join("dlc")).unwrap();
            // 30 is good, 40 replaces a file of the game, 45 is damaged.
            let (path, wanted) = match id.as_str() {
                "40" => ("game.bin", b"new"),
                _ => ("dlc/a.bin", b"dlc"),
            };
            let written = if id == "45" { b"bad" } else { wanted };
            fs::write(root.join(path), written).unwrap();
            let files = [ManifestFile::File(path, wanted)];
            write_manifest(
                &request.work_dir.join("depotcache"),
                id.parse().unwrap(),
                5,
                &files,
            );
            Ok(DownloadReport {
                content_dir: request.work_dir.join("steamapps"),
                app_manifest: None,
                depots: Vec::new(),
                build_id: String::new(),
            })
        };
        let list = ["30", "40", "45", "50", "60", "70", "80", "90"].map(|appid| Candidate {
            appid: appid.to_string(),
            ..Default::default()
        });
        let cancel = CancellationToken::new();
        let sink = EventSink::noop();
        let outcomes = acquire(&game, &list, &fetch, &mut download, &cancel, &sink).unwrap();
        let keys: Vec<_> = outcomes.iter().map(|dlc| dlc.status.key()).collect();
        assert_eq!(
            keys,
            [
                "included", "failed", "failed", "notOwned", "noFiles", "unknown", "unknown",
                "unknown"
            ]
        );
        assert_eq!(outcomes[0].depots[0].manifest_id, "5");
        assert_eq!(outcomes[0].depots[0].dlc_appid.as_deref(), Some("30"));
        assert_eq!(fs::read(folder.join("game.bin")).unwrap(), b"game");
        assert_eq!(fs::read(folder.join("dlc/a.bin")).unwrap(), b"dlc");
        let ids: Vec<_> = verify::manifests_in(&cache).unwrap();
        assert_eq!(ids.len(), 2);

        // SteamCMD cannot be asked for one depot.
        game.single_depots = false;
        let outcomes = acquire(&game, &list[..2], &fetch, &mut download, &cancel, &sink).unwrap();
        assert_eq!(outcomes[0].status, Status::Included);
        assert_eq!(outcomes[1].status, Status::NotAttempted);
    }
}
