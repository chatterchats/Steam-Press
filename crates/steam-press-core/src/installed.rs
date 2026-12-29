//! Games installed by Steam, and which of them are archived.

use crate::acf;
use crate::config::{Paths, Settings};
use crate::import::Installation;
use crate::library::{self, Record};
use crate::restore::SteamLibrary;
use crate::steam;
use crate::vdf;
use crate::verify;
use std::fs;
use std::path::{Path, PathBuf};

/// How the archives of a game compare with what is installed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArchiveState {
    Missing,
    /// These very files are archived.
    Archived,
    /// The build is archived for another system, or with other DLC.
    OtherFiles,
    /// Newest archived build, older than the installed one.
    Older(String),
    /// Newest archived build, newer than the installed one.
    Newer(String),
}

impl ArchiveState {
    pub fn key(&self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Archived => "archived",
            Self::OtherFiles => "otherFiles",
            Self::Older(_) => "older",
            Self::Newer(_) => "newer",
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Self::Missing => "Not archived".to_string(),
            Self::Archived => "Archived".to_string(),
            Self::OtherFiles => "Archived for another system, or with other DLC".to_string(),
            Self::Older(build) => format!("Older build {build} archived"),
            Self::Newer(build) => format!("Newer build {build} archived"),
        }
    }

    /// Whether the installed build has no archive yet.
    pub fn needs_backup(&self) -> bool {
        matches!(self, Self::Missing | Self::Older(_))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledGame {
    pub appid: String,
    pub name: String,
    pub branch: String,
    pub build_id: String,
    pub folder: PathBuf,
    pub size: u64,
    pub archive: ArchiveState,
    /// Steam wants to update it, but did not start.
    pub update_pending: bool,
    /// Why it cannot be backed up now.
    pub blocked: Option<String>,
}

/// Proton and the runtimes are parts of Steam, not games.
fn is_tool(appid: &str, name: &str) -> bool {
    appid == steam::REDIST_APPID
        || ["Proton ", "Steam Linux Runtime"]
            .iter()
            .any(|prefix| name.starts_with(prefix))
}

/// Lists the games of these libraries, by name.
pub fn list(paths: &Paths, settings: &Settings, libraries: &[SteamLibrary]) -> Vec<InstalledGame> {
    let archives = library::archives(paths, &settings.output_dir(paths));
    let mut games: Vec<InstalledGame> = libraries
        .iter()
        .filter_map(|library| fs::read_dir(&library.steamapps).ok())
        .flatten()
        .flatten()
        .filter_map(|entry| read(&entry.path()))
        .map(|(mut game, depots)| {
            let key = (game.appid.clone(), game.branch.clone());
            let records = archives.get(&key).map(Vec::as_slice).unwrap_or_default();
            game.archive = compare(&game.build_id, &depots, records);
            game
        })
        .collect();
    games.sort_by_key(|game| game.name.to_lowercase());
    games
}

/// Finds one installed game.
pub fn find(libraries: &[SteamLibrary], appid: &str) -> Option<InstalledGame> {
    let name = format!("appmanifest_{appid}.acf");
    libraries
        .iter()
        .find_map(|library| read(&library.steamapps.join(&name)))
        .map(|(game, _)| game)
}

type Depots = Vec<(String, String)>;

fn read(path: &Path) -> Option<(InstalledGame, Depots)> {
    let name = path.file_name()?.to_str()?;
    let appid = name.strip_prefix("appmanifest_")?.strip_suffix(".acf")?;
    let manifest = acf::read_manifest(path).ok()?;
    if is_tool(appid, &manifest.name) {
        return None;
    }
    let state = vdf::parse(&fs::read_to_string(path).ok()?).ok()?;
    let state = state.get("AppState")?;
    let folder = path
        .parent()?
        .join("common")
        .join(manifest.installdir.as_deref()?);
    let mut game = InstalledGame {
        appid: appid.to_string(),
        name: manifest.name,
        branch: "public".to_string(),
        build_id: manifest.build_id,
        size: state
            .get_str("SizeOnDisk")
            .and_then(|size| size.parse().ok())
            .unwrap_or(0),
        folder,
        archive: ArchiveState::Missing,
        update_pending: false,
        blocked: None,
    };
    let depots = manifest
        .installed_depots
        .into_iter()
        .map(|depot| (depot.depot_id, depot.manifest))
        .collect();
    match Installation::read(&game.folder, appid) {
        Ok(installation) => {
            game.update_pending = installation.update_pending;
            if let Some(branch) = &installation.branch {
                game.branch.clone_from(branch);
            }
            let caches = installation.depotcaches();
            let missing = installation.depots.iter().find(|(depot, manifest, _)| {
                let name = verify::manifest_file_name(depot, manifest);
                !caches.iter().any(|cache| cache.join(&name).is_file())
            });
            game.blocked = missing.map(|(depot, ..)| {
                format!(
                    "Steam no longer has the manifest of depot {depot}. Use \"Verify integrity of \
                     game files\" in Steam, then refresh."
                )
            });
        }
        Err(error) => game.blocked = Some(error),
    }
    Some((game, depots))
}

fn compare(build_id: &str, depots: &[(String, String)], records: &[Record]) -> ArchiveState {
    let same_files =
        |record: &Record| {
            if record.data.depots.is_empty() {
                // An encrypted archive of the script only tells its build.
                return record.data.build_id == build_id;
            }
            depots
                .iter()
                .filter(|(depot_id, _)| !steam::is_redistributable(depot_id))
                .all(|(depot_id, manifest_id)| {
                    record.data.depots.iter().any(|depot| {
                        depot.depot_id == *depot_id && depot.manifest_id == *manifest_id
                    })
                })
        };
    if !depots.is_empty() && records.iter().any(same_files) {
        return ArchiveState::Archived;
    }
    if records
        .iter()
        .any(|record| record.data.build_id == build_id)
    {
        return ArchiveState::OtherFiles;
    }
    let number = |build: &str| build.parse::<u64>().unwrap_or(0);
    let newest = records
        .iter()
        .max_by_key(|record| number(&record.data.build_id))
        .map(|record| record.data.build_id.clone());
    match newest {
        None => ArchiveState::Missing,
        Some(newest) if number(&newest) > number(build_id) => ArchiveState::Newer(newest),
        Some(newest) if newest.is_empty() => ArchiveState::Older("unknown".to_string()),
        Some(newest) => ArchiveState::Older(newest),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::template::{TemplateData, TemplateDepot};
    use crate::test_support::{temp_dir, write_manifest, ManifestFile};
    use std::collections::BTreeMap;

    fn record(build: &str, depots: &[(&str, &str)]) -> Record {
        Record {
            archive: String::new(),
            directory: None,
            packed_at: 0,
            known_depots: Vec::new(),
            dlc_apps: BTreeMap::new(),
            delta_from: None,
            from_script: false,
            data: TemplateData {
                build_id: build.into(),
                depots: depots
                    .iter()
                    .map(|(depot, manifest)| TemplateDepot {
                        depot_id: depot.to_string(),
                        manifest_id: manifest.to_string(),
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            },
        }
    }

    #[test]
    fn compares_files_before_builds() {
        let installed = [("11", "1"), ("228988", "9")]
            .map(|(depot, manifest)| (depot.to_string(), manifest.to_string()));
        let state = |records: &[Record]| compare("5", &installed, records);
        assert_eq!(state(&[]), ArchiveState::Missing);
        // A newer build can have the same files.
        assert_eq!(
            state(&[record("6", &[("11", "1")])]),
            ArchiveState::Archived
        );
        assert_eq!(
            state(&[record("5", &[("12", "1")])]),
            ArchiveState::OtherFiles
        );
        assert_eq!(state(&[record("5", &[])]), ArchiveState::Archived);
        let old = [record("3", &[("11", "0")]), record("4", &[("11", "0")])];
        assert_eq!(state(&old), ArchiveState::Older("4".into()));
        let new = record("7", &[("11", "2")]);
        assert_eq!(state(&[new]), ArchiveState::Newer("7".into()));
    }

    #[test]
    fn lists_games_and_what_prevents_a_backup() {
        let root = temp_dir("installed");
        let steamapps = root.join("library/steamapps");
        let install = |appid: &str, name: &str, flags: &str| {
            fs::create_dir_all(steamapps.join("common").join(name)).unwrap();
            let text = format!(
                "\"AppState\"\n{{\n\"appid\" \"{appid}\"\n\"name\" \"{name}\"\n\"StateFlags\" \
                 \"{flags}\"\n\"installdir\" \"{name}\"\n\"buildid\" \"5\"\n\"SizeOnDisk\" \
                 \"3\"\n\"InstalledDepots\"\n{{\n\"{appid}1\"\n{{\n\"manifest\" \"1\"\n\"size\" \
                 \"3\"\n}}\n}}\n}}\n"
            );
            fs::write(steamapps.join(format!("appmanifest_{appid}.acf")), text).unwrap();
        };
        install("20", "beta", "4");
        install("10", "Alpha", "6");
        install("30", "Gamma", "1026");
        install("40", "Proton 9.0", "4");
        for depot in [101, 301] {
            let files = [ManifestFile::File("a", b"abc")];
            write_manifest(&root.join("library/depotcache"), depot, 1, &files);
        }
        let library = SteamLibrary::open(&root.join("library")).unwrap();
        let paths = Paths::under(root.join("home"));
        let games = list(&paths, &Settings::default(), std::slice::from_ref(&library));
        let summary: Vec<_> = games
            .iter()
            .map(|game| {
                (
                    game.name.as_str(),
                    game.update_pending,
                    game.blocked.is_some(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                ("Alpha", true, false),
                ("beta", false, true),
                ("Gamma", false, true)
            ]
        );
        assert_eq!(games[0].size, 3);
        assert_eq!(
            find(std::slice::from_ref(&library), "20").unwrap().name,
            "beta"
        );
        assert!(find(&[library], "50").is_none());
    }
}
