//! Games already archived, and whether Steam has newer files for them.

use crate::check::Verification;
use crate::config::{Paths, Settings};
use crate::downloader::steamcmd::Lookup;
use crate::events::CancellationToken;
use crate::platform::Platform;
use crate::queue::GameJob;
use crate::steam::{self, BranchState};
use crate::template::TemplateData;
use crate::{archive, check as script};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

const DAY: i64 = 24 * 60 * 60;
/// Age after which an archive is worth verifying again.
const VERIFY_AFTER: i64 = 90 * DAY;
/// Delay before an automatic check tries again after a failure.
const RETRY: i64 = 60 * 60;

/// A packed build, as remembered in `Paths::releases_dir`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// Archive name without extension.
    pub archive: String,
    /// Absent from the records of older versions.
    #[serde(default)]
    pub directory: Option<PathBuf>,
    #[serde(default)]
    pub packed_at: i64,
    /// Every depot the app had, to recognize the ones added later.
    #[serde(default)]
    pub known_depots: Vec<String>,
    /// Depots of separate DLC apps, with the app that describes them.
    #[serde(default)]
    pub dlc_apps: BTreeMap<String, String>,
    /// Previous archive stem when this build is stored as an XDelta patch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta_from: Option<String>,
    /// Made by `steam-clean-backup.sh`.
    #[serde(skip)]
    pub from_script: bool,
    pub data: TemplateData,
}

impl Record {
    fn directory<'a>(&'a self, default: &'a Path) -> &'a Path {
        self.directory.as_deref().unwrap_or(default)
    }

    /// Whether the archive is still there. One on a drive that is not
    /// connected is not considered deleted.
    pub(crate) fn exists(&self, default: &Path) -> bool {
        let directory = self.directory(default);
        !directory.is_dir() || archive::output_exists(directory, &self.archive)
    }

    pub(crate) fn is_in(&self, directory: &Path, default: &Path) -> bool {
        self.directory(default) == directory
    }
}

pub(crate) fn read_records(path: &Path) -> Vec<Record> {
    fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveStatus {
    NotChecked,
    Current,
    /// Steam has a newer build, but this system's files are the same.
    SameFiles,
    Outdated,
    /// Outdated, but the user does not want this build.
    Ignored,
    /// Only DLC published as separate apps changed.
    DlcOutdated,
    /// The archive does not tell what it contains.
    Unknown,
}

impl ArchiveStatus {
    pub fn label(&self) -> &'static str {
        match self {
            Self::NotChecked => "Not checked yet",
            Self::Current => "Up to date",
            Self::SameFiles => "Up to date (same files)",
            Self::Outdated => "Update available",
            Self::Ignored => "Update ignored",
            Self::DlcOutdated => "DLC update available",
            Self::Unknown => "Unknown build",
        }
    }

    pub fn key(&self) -> &'static str {
        match self {
            Self::NotChecked => "notChecked",
            Self::Current => "current",
            Self::SameFiles => "sameFiles",
            Self::Outdated => "outdated",
            Self::Ignored => "ignored",
            Self::DlcOutdated => "dlcOutdated",
            Self::Unknown => "unknown",
        }
    }
}

/// Newest archive of a game for one system.
#[derive(Debug, Clone)]
pub struct ArchivedSystem {
    pub platform: Platform,
    pub archive: String,
    pub directory: PathBuf,
    pub build_id: String,
    pub size: u64,
    pub status: ArchiveStatus,
    /// Made by `steam-clean-backup.sh`.
    pub from_script: bool,
    /// Last verification of the archive as it is now.
    pub verification: Option<Verification>,
    /// Neither packed nor verified for a long time.
    pub verification_due: bool,
    /// Number of sequential XDelta patches above the base archive (`0` for a full archive).
    pub delta_chain_len: usize,
    /// Build ID of the base full archive when stored as a delta chain.
    pub base_build_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct LibraryGame {
    pub appid: String,
    pub branch: String,
    pub name: String,
    pub systems: Vec<ArchivedSystem>,
    /// Archives of previous builds that are still on disk.
    pub older_archives: usize,
    /// Build Steam had at the last successful check.
    pub latest_build: Option<String>,
    pub checked_at: Option<i64>,
    /// Problem met by the last check.
    pub error: Option<String>,
    due: bool,
}

impl LibraryGame {
    pub fn key(&self) -> GameKey {
        (self.appid.clone(), self.branch.clone())
    }

    /// Jobs that bring the outdated archives up to date.
    pub fn update_jobs(&self) -> Vec<GameJob> {
        self.systems
            .iter()
            .filter(|system| system.status == ArchiveStatus::Outdated)
            .map(|system| {
                GameJob::new(system.platform, self.appid.clone())
                    .with_branch(self.branch.clone(), String::new())
            })
            .collect()
    }

    pub fn has_script_archive(&self) -> bool {
        self.systems.iter().any(|system| system.from_script)
    }

    pub fn is_outdated(&self) -> bool {
        self.systems
            .iter()
            .any(|system| system.status == ArchiveStatus::Outdated)
    }

    pub fn has_ignored_update(&self) -> bool {
        self.systems
            .iter()
            .any(|system| system.status == ArchiveStatus::Ignored)
    }

    /// Whether the daily check should look at this game now.
    pub fn is_due(&self) -> bool {
        self.due
    }
}

/// App and branch.
pub type GameKey = (String, String);

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Check {
    appid: String,
    branch: String,
    attempted_at: i64,
    checked_at: i64,
    error: Option<String>,
    state: Option<BranchState>,
    /// Build the user does not want. A later one is announced again.
    ignored_build: Option<String>,
    /// Manifests of the archived depots that belong to separate DLC apps.
    dlc: BTreeMap<String, String>,
}

impl Check {
    fn is_due(&self, now: i64) -> bool {
        now - self.checked_at >= DAY && now - self.attempted_at >= RETRY
    }
}

fn load_checks(paths: &Paths) -> HashMap<GameKey, Check> {
    let checks: Vec<Check> = fs::read_to_string(paths.library_checks_file())
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    checks
        .into_iter()
        .map(|check| ((check.appid.clone(), check.branch.clone()), check))
        .collect()
}

fn save_checks(paths: &Paths, checks: &HashMap<GameKey, Check>) -> io::Result<()> {
    fs::create_dir_all(&paths.data_dir)?;
    let mut checks: Vec<&Check> = checks.values().collect();
    checks.sort_by_key(|check| (&check.appid, &check.branch));
    let path = paths.library_checks_file();
    let temporary = path.with_extension("tmp");
    fs::write(&temporary, serde_json::to_string_pretty(&checks)?)?;
    fs::rename(temporary, path)
}

/// Stops announcing one build of a game, or announces it again with `None`.
pub fn ignore_build(paths: &Paths, game: &GameKey, build_id: Option<&str>) -> io::Result<()> {
    let mut checks = load_checks(paths);
    if let Some(check) = checks.get_mut(game) {
        check.ignored_build = build_id.map(str::to_string);
        save_checks(paths, &checks)?;
    }
    Ok(())
}

fn status(record: &Record, platform: Platform, check: Option<&Check>) -> ArchiveStatus {
    let status = game_status(record, platform, check);
    let dlc_changed = |check: &Check| {
        check.checked_at >= record.packed_at
            && record.data.depots.iter().any(|depot| {
                record.dlc_apps.contains_key(&depot.depot_id)
                    && check
                        .dlc
                        .get(&depot.depot_id)
                        .is_some_and(|manifest| *manifest != depot.manifest_id)
            })
    };
    match status {
        ArchiveStatus::Current | ArchiveStatus::SameFiles if check.is_some_and(dlc_changed) => {
            ArchiveStatus::DlcOutdated
        }
        status => status,
    }
}

/// Compares the game's own depots.
fn game_status(record: &Record, platform: Platform, check: Option<&Check>) -> ArchiveStatus {
    let Some((check, state)) = check.and_then(|check| Some((check, check.state.as_ref()?))) else {
        return ArchiveStatus::NotChecked;
    };
    // An archive packed after the check already has what the check saw, or newer.
    if check.checked_at < record.packed_at || state.build_id == record.data.build_id {
        return ArchiveStatus::Current;
    }
    if record.data.depots.is_empty() && record.data.build_id.is_empty() {
        return ArchiveStatus::Unknown;
    }
    // An encrypted archive of the script only tells its build.
    let unlisted = record.data.depots.is_empty();
    let own =
        |depot: &&crate::template::TemplateDepot| !record.dlc_apps.contains_key(&depot.depot_id);
    let changed = unlisted
        || record.data.depots.iter().filter(own).any(|depot| {
            match state.depots.get(&depot.depot_id) {
                // Shared with another app: this one does not tell its version.
                Some(current) if current.manifest_id.is_empty() => false,
                Some(current) => current.manifest_id != depot.manifest_id,
                None => !steam::is_redistributable(&depot.depot_id),
            }
        });
    let system = platform.steamcmd_platform();
    let added = !record.known_depots.is_empty()
        && state.depots.iter().any(|(depot_id, depot)| {
            !depot.manifest_id.is_empty()
                && !record.known_depots.contains(depot_id)
                && (depot.systems.is_empty() || depot.systems.iter().any(|name| name == system))
        });
    if !changed && !added {
        ArchiveStatus::SameFiles
    } else if check.ignored_build.as_ref() == Some(&state.build_id) {
        ArchiveStatus::Ignored
    } else {
        ArchiveStatus::Outdated
    }
}

/// Every archive still on disk.
pub(crate) fn archives(paths: &Paths, output_dir: &Path) -> BTreeMap<GameKey, Vec<Record>> {
    let mut groups: BTreeMap<GameKey, Vec<Record>> = BTreeMap::new();
    for entry in fs::read_dir(paths.releases_dir())
        .into_iter()
        .flatten()
        .flatten()
    {
        for record in read_records(&entry.path()) {
            if record.exists(output_dir) {
                let key = (record.data.app_id.clone(), record.data.branch.clone());
                groups.entry(key).or_default().push(record);
            }
        }
    }

    for record in script::script_archives(output_dir) {
        let key = (record.data.app_id.clone(), record.data.branch.clone());
        groups.entry(key).or_default().push(record);
    }

    for record in crate::delta::delta_archives(output_dir, &groups) {
        let key = (record.data.app_id.clone(), record.data.branch.clone());
        groups.entry(key).or_default().push(record);
    }
    groups
}

/// DLC apps whose files are in the archives of a game.
fn dlc_apps(paths: &Paths, settings: &Settings, game: &GameKey) -> BTreeSet<String> {
    archives(paths, &settings.output_dir(paths))
        .remove(game)
        .into_iter()
        .flatten()
        .flat_map(|record| record.dlc_apps.into_values())
        .collect()
}

/// Lists the archived games, those to update first.
pub fn load(paths: &Paths, settings: &Settings) -> Vec<LibraryGame> {
    let output_dir = settings.output_dir(paths);
    let groups = archives(paths, &output_dir);
    let verifications = script::verifications(paths);
    let checks = load_checks(paths);
    let now = Utc::now().timestamp();
    let mut games: Vec<LibraryGame> = groups
        .into_iter()
        .filter_map(|((appid, branch), mut records)| {
            records.sort_by_key(|record| {
                let build = record.data.build_id.parse::<u64>().unwrap_or(0);
                std::cmp::Reverse((record.packed_at, build))
            });
            let check = checks.get(&(appid.clone(), branch.clone()));
            let systems: Vec<ArchivedSystem> = Platform::all()
                .iter()
                .filter_map(|platform| {
                    let record = records
                        .iter()
                        .find(|record| record.data.os == platform.os_tag())?;
                    let directory = record.directory(&output_dir).to_path_buf();
                    let verification = verifications
                        .get(&(directory.clone(), record.archive.clone()))
                        .filter(|known| known.is_about(&directory, &record.archive))
                        .cloned();
                    let checked_at = verification.as_ref().map_or(0, |known| known.verified_at);
                    let (delta_chain_len, base_build_id) =
                        match crate::delta::resolve_chain(&directory, &record.archive) {
                            Ok(chain) if chain.is_delta() => {
                                let base_build = chain
                                    .patches
                                    .first()
                                    .map(|link| link.manifest.from_build.clone())
                                    .filter(|id| !id.is_empty());
                                (chain.patches.len(), base_build)
                            }
                            _ => (0, None),
                        };
                    Some(ArchivedSystem {
                        verification_due: now - checked_at.max(record.packed_at) >= VERIFY_AFTER,
                        verification,
                        platform: *platform,
                        size: archive::output_size(&directory, &record.archive),
                        archive: record.archive.clone(),
                        directory,
                        build_id: record.data.build_id.clone(),
                        status: status(record, *platform, check),
                        from_script: record.from_script,
                        delta_chain_len,
                        base_build_id,
                    })
                })
                .collect();
            Some(LibraryGame {
                name: records.first()?.data.game_name.clone(),
                older_archives: records.len() - systems.len(),
                latest_build: check
                    .and_then(|check| check.state.as_ref())
                    .map(|state| state.build_id.clone()),
                checked_at: check
                    .map(|check| check.checked_at)
                    .filter(|checked_at| *checked_at > 0),
                error: check.and_then(|check| check.error.clone()),
                due: check.is_none_or(|check| check.is_due(now)),
                systems,
                appid,
                branch,
            })
        })
        .collect();
    games.sort_by_key(|game| (!game.is_outdated(), game.name.to_lowercase()));
    games
}

/// Asks Steam for the current build of each game. Results are saved as they
/// arrive; read them with [`load`].
pub fn check(
    paths: &Paths,
    settings: &Settings,
    games: &[GameKey],
    cancel: &CancellationToken,
    progress: impl Fn(usize, usize),
) -> Result<(), String> {
    let lookup = Lookup::load(paths, settings);
    let fetch = |appid: &str, branch: &str| {
        // Requests are spread to stay clear of the service's limit.
        std::thread::sleep(Duration::from_millis(500));
        steam::fetch_branch_state(appid, branch, &lookup)
    };
    check_with(paths, games, cancel, progress, fetch, |game| {
        dlc_apps(paths, settings, game)
            .iter()
            .filter_map(|appid| steam::fetch_dlc(appid).ok())
            .flat_map(|app| steam::depot_manifests(&app, &game.1))
            .collect()
    })
}

fn check_with(
    paths: &Paths,
    games: &[GameKey],
    cancel: &CancellationToken,
    progress: impl Fn(usize, usize),
    fetch: impl Fn(&str, &str) -> Result<BranchState, steam::StateError>,
    fetch_dlc: impl Fn(&GameKey) -> BTreeMap<String, String>,
) -> Result<(), String> {
    let mut unreachable = None;
    for (index, game) in games.iter().enumerate() {
        let (appid, branch) = game;
        if cancel.is_cancelled() {
            break;
        }
        progress(index, games.len());
        let result = match &unreachable {
            // Without the service, the other games would only wait in vain.
            Some(message) => Err(steam::StateError::Unreachable(String::clone(message))),
            None => fetch(appid, branch),
        };

        let dlc = if result.is_ok() {
            fetch_dlc(game)
        } else {
            BTreeMap::new()
        };

        let now = Utc::now().timestamp();
        let mut checks = load_checks(paths);
        let check = checks.entry((appid.clone(), branch.clone())).or_default();
        check.appid.clone_from(appid);
        check.branch.clone_from(branch);
        check.attempted_at = now;
        match result {
            Ok(state) => {
                check.checked_at = now;
                check.error = None;
                check.state = Some(state);
                // One that did not answer keeps its last known version.
                check.dlc.extend(dlc);
            }
            Err(error) => {
                check.error = Some(error.to_string());
                if let steam::StateError::Unreachable(message) = error {
                    unreachable = Some(message);
                }
            }
        }
        save_checks(paths, &checks).map_err(|error| format!("saving the checks: {error}"))?;
    }
    progress(games.len(), games.len());
    unreachable.map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::steam::DepotState;
    use crate::template::TemplateDepot;
    use crate::test_support::temp_dir;
    use std::cell::Cell;

    fn record(os: &str, build: &str, manifest: &str, packed_at: i64) -> Record {
        Record {
            archive: format!("Game.Build.{build}.{os}.public"),
            directory: None,
            packed_at,
            known_depots: vec!["11".into(), "12".into()],
            dlc_apps: BTreeMap::new(),
            delta_from: None,
            from_script: false,
            data: TemplateData {
                game_name: "Game".into(),
                app_id: "10".into(),
                branch: "public".into(),
                os: os.into(),
                build_id: build.into(),
                depots: vec![TemplateDepot {
                    depot_id: if os == "Win64" { "11" } else { "12" }.into(),
                    depot_name: String::new(),
                    manifest_id: manifest.into(),
                }],
                ..Default::default()
            },
        }
    }

    fn store(paths: &Paths, records: &[Record]) {
        let output = Settings::default().output_dir(paths);
        fs::create_dir_all(paths.releases_dir()).unwrap();
        for record in records {
            fs::create_dir_all(output.join(&record.archive)).unwrap();
            let path = paths
                .releases_dir()
                .join(format!("{}.json", record.archive));
            fs::write(path, serde_json::to_string(&[record]).unwrap()).unwrap();
        }
    }

    fn state(build: &str, depots: &[(&str, &str, &[&str])]) -> BranchState {
        BranchState {
            build_id: build.into(),
            depots: depots
                .iter()
                .map(|(id, manifest, systems)| {
                    let depot = DepotState {
                        manifest_id: manifest.to_string(),
                        systems: systems.iter().map(|name| name.to_string()).collect(),
                    };
                    (id.to_string(), depot)
                })
                .collect(),
        }
    }

    fn check_once(paths: &Paths, state: BranchState) {
        let games = [("10".to_string(), "public".to_string())];
        check_with(
            paths,
            &games,
            &CancellationToken::new(),
            |_, _| {},
            |_, _| Ok(state.clone()),
            |_| BTreeMap::new(),
        )
        .unwrap();
    }

    #[test]
    fn only_systems_with_changed_files_need_an_update() {
        let paths = Paths::under(temp_dir("library-status"));
        store(
            &paths,
            &[record("Win64", "1", "a", 0), record("Linux64", "1", "b", 0)],
        );
        let statuses = || -> Vec<ArchiveStatus> {
            load(&paths, &Settings::default())[0]
                .systems
                .iter()
                .map(|system| system.status)
                .collect()
        };
        use ArchiveStatus::{Current, NotChecked, Outdated, SameFiles};
        assert_eq!(statuses(), [NotChecked, NotChecked]);

        let windows: &[&str] = &["windows"];
        let linux: &[&str] = &["linux"];
        check_once(
            &paths,
            state("1", &[("11", "a", windows), ("12", "b", linux)]),
        );
        assert_eq!(statuses(), [Current, Current]);
        check_once(
            &paths,
            state("2", &[("11", "a2", windows), ("12", "b", linux)]),
        );
        assert_eq!(statuses(), [Outdated, SameFiles]);
        let games = load(&paths, &Settings::default());
        assert_eq!(
            games[0].update_jobs(),
            [GameJob::new(Platform::Win64, "10")]
        );

        // A new depot concerns the systems it is for.
        check_once(
            &paths,
            state(
                "3",
                &[("11", "a", windows), ("12", "b", linux), ("13", "c", linux)],
            ),
        );
        assert_eq!(statuses(), [SameFiles, Outdated]);
        // Depots shared by another app have no version here.
        check_once(&paths, state("4", &[("11", "", &[]), ("12", "b", linux)]));
        assert_eq!(statuses(), [SameFiles, SameFiles]);
    }

    #[test]
    fn a_new_archive_replaces_the_outdated_one() {
        let paths = Paths::under(temp_dir("library-repacked"));
        store(&paths, &[record("Win64", "1", "a", 0)]);
        check_once(&paths, state("2", &[("11", "a2", &["windows"])]));
        assert!(load(&paths, &Settings::default())[0].is_outdated());

        let later = Utc::now().timestamp() + 5;
        store(&paths, &[record("Win64", "3", "a3", later)]);
        let games = load(&paths, &Settings::default());
        assert_eq!(games.len(), 1);
        assert_eq!(games[0].systems[0].build_id, "3");
        assert_eq!(games[0].systems[0].status, ArchiveStatus::Current);
        assert_eq!(games[0].older_archives, 1);

        let output = Settings::default().output_dir(&paths);
        fs::remove_dir_all(output.join("Game.Build.3.Win64.public")).unwrap();
        fs::remove_dir_all(output.join("Game.Build.1.Win64.public")).unwrap();
        assert!(load(&paths, &Settings::default()).is_empty());
    }

    #[test]
    fn dlc_from_another_app_is_not_a_change() {
        let paths = Paths::under(temp_dir("library-dlc"));
        let mut packed = record("Win64", "1", "a", 0);
        packed.data.depots.push(TemplateDepot {
            depot_id: "30".into(),
            manifest_id: "x".into(),
            ..Default::default()
        });
        packed.dlc_apps = BTreeMap::from([("30".into(), "300".into())]);
        store(&paths, &[packed]);
        check_once(&paths, state("2", &[("11", "a", &["windows"])]));
        let status = || load(&paths, &Settings::default())[0].systems[0].status;
        assert_eq!(status(), ArchiveStatus::SameFiles);

        // Its own app tells when it changes, even if the game does not.
        assert_eq!(
            dlc_apps(
                &paths,
                &Settings::default(),
                &("10".into(), "public".into())
            ),
            BTreeSet::from(["300".to_string()])
        );
        let check = |build: &str, manifest: &str| {
            let games = [("10".to_string(), "public".to_string())];
            let state = state(build, &[("11", "a", &["windows"])]);
            let dlc = BTreeMap::from([("30".to_string(), manifest.to_string())]);
            let cancel = CancellationToken::new();
            let fetch = |_: &str, _: &str| Ok(state.clone());
            check_with(&paths, &games, &cancel, |_, _| {}, fetch, |_| dlc.clone()).unwrap();
        };
        check("1", "x");
        assert_eq!(status(), ArchiveStatus::Current);
        check("1", "y");
        assert_eq!(status(), ArchiveStatus::DlcOutdated);
        assert!(load(&paths, &Settings::default())[0]
            .update_jobs()
            .is_empty());
    }

    #[test]
    fn archives_of_the_script_are_listed() {
        let paths = Paths::under(temp_dir("library-script"));
        let folder = Settings::default().output_dir(&paths).join("Game-10");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("Game-10-1-windows.7z"), b"x").unwrap();
        let linux = "Game-10-manifest-e5ad85935b4d1e22536c-linux.7z";
        fs::write(folder.join(linux), b"x").unwrap();
        fs::write(
            folder.join(format!("{linux}.csf.json")),
            r#"{"name":"The Game","branch":"public","depot_manifests":["12_7.manifest"]}"#,
        )
        .unwrap();
        // Newer than the files, or they would count as packed after the check.
        let check = Check {
            appid: "10".into(),
            branch: "public".into(),
            checked_at: Utc::now().timestamp() + 5,
            state: Some(state(
                "2",
                &[("11", "a", &["windows"]), ("12", "7", &["linux"])],
            )),
            ..Default::default()
        };
        save_checks(
            &paths,
            &HashMap::from([(("10".into(), "public".into()), check)]),
        )
        .unwrap();
        let games = load(&paths, &Settings::default());
        assert_eq!(games.len(), 1);
        let systems = &games[0].systems;
        assert!(systems.iter().all(|system| system.from_script));
        assert_eq!(systems[0].status, ArchiveStatus::Outdated);
        assert_eq!(systems[1].status, ArchiveStatus::SameFiles);
        assert_eq!(systems[1].size, 1);
    }

    #[test]
    fn an_ignored_update_stays_hidden_until_the_next_build() {
        let paths = Paths::under(temp_dir("library-ignored"));
        store(&paths, &[record("Win64", "1", "a", 0)]);
        let game = || load(&paths, &Settings::default()).remove(0);
        let windows: &[&str] = &["windows"];
        check_once(&paths, state("2", &[("11", "a2", windows)]));

        ignore_build(&paths, &game().key(), Some("2")).unwrap();
        // Checking again does not bring it back.
        check_once(&paths, state("2", &[("11", "a2", windows)]));
        assert!(game().has_ignored_update());
        assert!(!game().is_outdated());
        assert!(game().update_jobs().is_empty());

        ignore_build(&paths, &game().key(), None).unwrap();
        assert!(game().is_outdated());

        ignore_build(&paths, &game().key(), Some("2")).unwrap();
        check_once(&paths, state("3", &[("11", "a3", windows)]));
        assert!(game().is_outdated());
    }

    #[test]
    fn an_unreachable_service_is_asked_once_and_not_right_again() {
        let paths = Paths::under(temp_dir("library-offline"));
        store(&paths, &[record("Win64", "1", "a", 0)]);
        assert!(load(&paths, &Settings::default())[0].is_due());

        let calls = Cell::new(0);
        let games = ["10", "20", "30"].map(|appid| (appid.to_string(), "public".to_string()));
        let result = check_with(
            &paths,
            &games,
            &CancellationToken::new(),
            |_, _| {},
            |_, _| {
                calls.set(calls.get() + 1);
                Err(steam::StateError::Unreachable("offline".into()))
            },
            |_| BTreeMap::new(),
        );
        assert_eq!(result, Err("offline".to_string()));
        assert_eq!(calls.get(), 1);
        let game = &load(&paths, &Settings::default())[0];
        assert_eq!(game.error.as_deref(), Some("offline"));
        assert!(!game.is_due());
    }

    #[test]
    fn xdelta_sidecars_on_disk_are_tracked_as_current_builds() {
        let paths = Paths::under(temp_dir("library-xdelta-sidecar"));
        store(&paths, &[record("Win64", "1", "a", 10)]);
        check_once(&paths, state("2", &[("11", "a2", &["windows"])]));
        assert!(load(&paths, &Settings::default())[0].is_outdated());

        // Write a .xdelta archive + sidecar on disk without touching releases/.
        let output = Settings::default().output_dir(&paths);
        let delta_stem = "Game.Build.1-to-2.Win64.public.xdelta";
        fs::write(output.join(format!("{delta_stem}.7z")), b"patch").unwrap();
        let manifest = crate::delta::DeltaManifest {
            format_version: crate::delta::DELTA_FORMAT_VERSION,
            app_id: "10".into(),
            game_name: "Game".into(),
            os: "Win64".into(),
            branch: "public".into(),
            from_build: "1".into(),
            to_build: "2".into(),
            from_archive: "Game.Build.1.Win64.public".into(),
            to_archive: "Game.Build.2.Win64.public".into(),
            created_at: 20,
            entries: vec![crate::delta::DeltaEntry {
                path: "depotcache/11_a2.manifest".into(),
                action: crate::delta::DeltaAction::Add,
                old_sha256: None,
                new_sha256: None,
                old_size: None,
                new_size: None,
                patch_size: None,
            }],
            symlinks: Vec::new(),
            unchanged_count: 1,
            unchanged_bytes: 100,
        };
        crate::delta::write_sidecar(&output, delta_stem, &manifest).unwrap();

        let games = load(&paths, &Settings::default());
        assert_eq!(games.len(), 1);
        let sys = &games[0].systems[0];
        assert_eq!(sys.build_id, "2");
        assert_eq!(sys.status, ArchiveStatus::Current);
        assert_eq!(sys.delta_chain_len, 1);
        assert_eq!(sys.base_build_id.as_deref(), Some("1"));
    }

    #[test]
    fn games_are_due_once_a_day() {
        let check = |checked_at, attempted_at| Check {
            checked_at,
            attempted_at,
            ..Default::default()
        };
        let now = 10 * DAY;
        assert!(!check(now - DAY + 60, now - DAY + 60).is_due(now));
        assert!(check(now - DAY, now - DAY).is_due(now));
        assert!(!check(now - 3 * DAY, now - 60).is_due(now));
        assert!(check(now - 3 * DAY, now - RETRY).is_due(now));
    }
}
