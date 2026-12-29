//! Puts an archived game back into a Steam library.

use crate::acf::{self, AcfDepot, AcfJob, SharedDepot};
use crate::check::{self, Contents, Staging};
use crate::config::Settings;
use crate::events::CancellationToken;
use crate::naming;
use crate::platform::Platform;
use crate::steam;
use crate::vdf;
use crate::verify::{self, VerifyError};
use serde_json::Value;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// `steamapps` directory of a Steam library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SteamLibrary {
    pub steamapps: PathBuf,
    pub free: u64,
}

impl SteamLibrary {
    /// Accepts the library or its `steamapps` directory.
    pub fn open(path: &Path) -> Result<Self, String> {
        let nested = path.join("steamapps");
        let steamapps = if nested.is_dir() { &nested } else { path };
        let steamapps =
            fs::canonicalize(steamapps).map_err(|error| format!("{}: {error}", path.display()))?;
        let common = fs::symlink_metadata(steamapps.join("common"));
        if steamapps.file_name().is_none_or(|name| name != "steamapps")
            || !common.is_ok_and(|metadata| metadata.is_dir())
        {
            return Err(format!(
                "{} is not a Steam library: it needs steamapps/common",
                path.display()
            ));
        }
        let free = fs2::available_space(&steamapps).map_err(|error| error.to_string())?;
        Ok(Self { steamapps, free })
    }
}

/// Libraries of the Steam client on this computer.
pub fn steam_libraries() -> Vec<SteamLibrary> {
    let mut paths = Vec::new();
    for root in verify::steam_roots() {
        for list in ["steamapps", "config"] {
            let list = root.join(list).join("libraryfolders.vdf");
            let parsed = fs::read_to_string(list)
                .ok()
                .and_then(|text| vdf::parse(&text).ok());
            let folders = parsed
                .as_ref()
                .and_then(|root| root.get("libraryfolders")?.as_object());
            for (_, folder) in folders.unwrap_or_default() {
                paths.extend(
                    folder
                        .get_str("path")
                        .or(folder.as_str())
                        .map(PathBuf::from),
                );
            }
        }
        paths.push(root);
    }
    let mut libraries: Vec<SteamLibrary> = Vec::new();
    for library in paths
        .iter()
        .filter_map(|path| SteamLibrary::open(path).ok())
    {
        if !libraries
            .iter()
            .any(|known| known.steamapps == library.steamapps)
        {
            libraries.push(library);
        }
    }
    libraries
}

/// Steam rewrites its manifests while it runs, and ignores new ones.
#[cfg(target_os = "linux")]
pub fn steam_running() -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(me) = fs::metadata("/proc/self").map(|metadata| metadata.uid()) else {
        return false;
    };
    fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.metadata().is_ok_and(|metadata| metadata.uid() == me))
        .filter_map(|entry| fs::read_to_string(entry.path().join("comm")).ok())
        .any(|name| matches!(name.trim(), "steam" | "steamwebhelper" | "steamservice"))
}

#[cfg(not(target_os = "linux"))]
pub fn steam_running() -> bool {
    let (program, arguments, expected): (_, &[&str], _) = if cfg!(windows) {
        ("tasklist", &["/FI", "IMAGENAME eq steam.exe"], "steam.exe")
    } else {
        ("pgrep", &["-xl", "steam_osx"], "steam_osx")
    };
    std::process::Command::new(program)
        .args(arguments)
        .output()
        .is_ok_and(|output| {
            String::from_utf8_lossy(&output.stdout)
                .to_ascii_lowercase()
                .contains(expected)
        })
}

pub struct Request<'a> {
    pub settings: &'a Settings,
    /// Where the archive is, and its name without extension.
    pub directory: &'a Path,
    pub archive: &'a str,
    /// When it is not the one of the settings.
    pub password: Option<&'a str>,
    /// App the archive should contain, if known.
    pub appid: Option<&'a str>,
    pub library: &'a SteamLibrary,
    /// For the archives that do not tell the folder Steam uses.
    pub install_dir: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Restored {
    pub appid: String,
    pub name: String,
    pub folder: PathBuf,
    pub files: usize,
    /// Whether Steam will list the game as installed. Otherwise it has to be
    /// installed from Steam, which finds the files.
    pub registered: bool,
}

impl Restored {
    pub fn next_step(&self, platform: Option<Platform>) -> String {
        let mut text = if self.registered {
            "Start Steam: the game is listed as installed.".to_string()
        } else {
            "Start Steam and install the game in this library: Steam will find the files."
                .to_string()
        };
        let windows = matches!(platform, Some(Platform::Win64 | Platform::Win32));
        if windows && cfg!(target_os = "linux") {
            text.push_str(
                " This is the Windows version: if the game also exists for Linux, first force a \
                 Proton version in its properties, or Steam will replace the files.",
            );
        }
        text
    }
}

const STEAM_IS_RUNNING: &str = "Steam is running; quit it completely, then try again";

/// Restores a game. Nothing appears in the library before every file is proven
/// intact, and nothing in it is ever replaced.
pub fn restore(
    request: &Request<'_>,
    cancel: &CancellationToken,
    progress: &dyn Fn(&str),
) -> Result<Restored, VerifyError> {
    let mut libraries = steam_libraries();
    libraries.push(request.library.clone());
    restore_with(request, cancel, progress, &libraries, &steam_running)
}

fn restore_with(
    request: &Request<'_>,
    cancel: &CancellationToken,
    progress: &dyn Fn(&str),
    libraries: &[SteamLibrary],
    running: &dyn Fn() -> bool,
) -> Result<Restored, VerifyError> {
    if running() {
        return Err(VerifyError::Failed(STEAM_IS_RUNNING.to_string()));
    }
    if let Some(appid) = request.appid {
        check_not_installed(appid, libraries)?;
    }
    let steamapps = &request.library.steamapps;

    // On the same drive as the library, so that the game appears at once.
    let plain = request.directory.join(request.archive);
    let is_delta = crate::delta::read_sidecar(request.directory, request.archive).is_some();
    let (staging, contents) = if plain.is_dir() && !is_delta {
        progress("Copying and checking every file");
        let staging = Staging::new(steamapps).map_err(|error| error.to_string())?;
        let mut contents = check::verify_contents(&plain, cancel)?;
        let copy = staging.0.join("game");
        fs::create_dir(&copy).map_err(|error| error.to_string())?;
        contents
            .inventory
            .copy_verified(&contents.game, &copy, cancel)?;
        contents.game = copy;
        (staging, contents)
    } else {
        progress(if is_delta {
            "Unpacking base archive and applying XDelta patches"
        } else {
            "Unpacking the archive"
        });
        let staging = check::unpack(
            request.settings,
            steamapps,
            request.directory,
            request.archive,
            request.password,
            cancel,
        )?;
        progress("Checking every file against the Steam manifests");
        let contents = check::verify_contents(&staging.0, cancel)?;
        (staging, contents)
    };

    contents
        .inventory
        .allow_programs(&contents.game)
        .map_err(|error| format!("permissions: {error}"))?;
    let app = describe(&staging.0, &contents, request.install_dir)?;
    if request.appid.is_some_and(|appid| appid != app.appid) {
        return Err(VerifyError::Failed(format!(
            "the archive contains app {}",
            app.appid
        )));
    }
    check_not_installed(&app.appid, libraries)?;
    let common = steamapps.join("common");
    let folder = common.join(&app.install_dir);
    // Games made for Windows do not tell apart names that only differ in case.
    let taken = fs::read_dir(&common)
        .map_err(|error| error.to_string())?
        .flatten()
        .any(|entry| {
            entry.file_name().to_string_lossy().to_lowercase() == app.install_dir.to_lowercase()
        });
    if taken {
        return Err(already_there(&folder));
    }
    if cancel.is_cancelled() {
        return Err(VerifyError::Cancelled);
    }
    if running() {
        return Err(VerifyError::Failed(STEAM_IS_RUNNING.to_string()));
    }

    progress("Moving the game into the library");
    publish(&contents.game, &folder)
        .map_err(|error| VerifyError::Failed(format!("{}: {error}", folder.display())))?;
    keep_manifests(&contents, &steamapps.join("depotcache"));
    let registered = app.manifest.is_some_and(|text| {
        let path = steamapps.join(format!("appmanifest_{}.acf", app.appid));
        create_new(&path, text.as_bytes()).is_ok()
    });
    Ok(Restored {
        appid: app.appid,
        name: app.name,
        folder,
        files: contents.files,
        registered,
    })
}

fn already_there(path: &Path) -> VerifyError {
    VerifyError::Failed(format!(
        "{} already exists; nothing was changed",
        path.display()
    ))
}

fn check_not_installed(appid: &str, libraries: &[SteamLibrary]) -> Result<(), VerifyError> {
    let name = format!("appmanifest_{appid}.acf");
    libraries
        .iter()
        .map(|library| library.steamapps.join(&name))
        .find(|path| fs::symlink_metadata(path).is_ok())
        .map_or(Ok(()), |path| {
            Err(VerifyError::Failed(format!(
                "this game is already installed ({}); uninstall it in Steam first",
                path.display()
            )))
        })
}

struct App {
    appid: String,
    name: String,
    install_dir: String,
    /// Text of the app manifest to give to Steam.
    manifest: Option<String>,
}

/// Finds out how Steam should see the game.
fn describe(root: &Path, contents: &Contents, install_dir: Option<&str>) -> Result<App, String> {
    let saved = match &contents.app_manifest {
        Some(path) => Some(acf::validate_manifest(path)?),
        None => None,
    };
    let backup: Value = fs::read_to_string(root.join("metadata/backup.json"))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    let field = |key: &str| backup.get(key).and_then(Value::as_str).unwrap_or_default();

    let (appid, name, folder) = match &saved {
        Some(saved) => (
            saved.appid.clone().unwrap_or_default(),
            saved.name.clone(),
            saved.installdir.clone().unwrap_or_default(),
        ),
        None => (
            field("appid").to_string(),
            field("name").to_string(),
            install_dir
                .unwrap_or_else(|| field("install_dir_candidate"))
                .to_string(),
        ),
    };
    if appid.parse::<u64>().is_err() {
        return Err("the archive does not tell which game it contains".to_string());
    }
    if folder.is_empty() {
        return Err(
            "the archive does not tell the folder Steam uses for this game; give it with \
             --install-dir"
                .to_string(),
        );
    }
    if naming::install_dir(&folder) != folder || folder.starts_with('.') {
        return Err(format!("unsafe install directory {folder:?}"));
    }

    let manifest = if let (Some(path), Some(saved)) = (&contents.app_manifest, &saved) {
        // It must describe these files, and a finished installation.
        let known = |depot: &acf::InstalledDepot| {
            contents.inventory.depots.iter().any(|verified| {
                verified.depot_id == depot.depot_id && verified.manifest_id == depot.manifest
            })
        };
        acf::rewrite_privacy_fields(path)?;
        let text = fs::read_to_string(path).map_err(|error| error.to_string())?;
        let complete = vdf::parse(&text)?
            .get("AppState")
            .and_then(|state| state.get_str("StateFlags"))
            == Some("4");
        (complete && saved.installed_depots.iter().all(known)).then_some(text)
    } else {
        let build_id = field("filename_build_id");
        build_id.parse::<u64>().is_ok().then(|| {
            let (shared, own): (Vec<_>, Vec<_>) = contents
                .inventory
                .depots
                .iter()
                .partition(|depot| steam::is_redistributable(&depot.depot_id));
            acf::generate_acf(&AcfJob {
                appid: appid.clone(),
                name: name.clone(),
                install_dir: folder.clone(),
                build_id: build_id.to_string(),
                size_on_disk: contents.inventory.total_size(),
                depots: own
                    .into_iter()
                    .map(|depot| AcfDepot {
                        depot_id: depot.depot_id.clone(),
                        manifest_id: depot.manifest_id.clone(),
                        size: depot.size,
                        dlc_appid: None,
                    })
                    .collect(),
                shared_depots: shared
                    .into_iter()
                    .map(|depot| SharedDepot {
                        depot_id: depot.depot_id.clone(),
                        owner_appid: steam::REDIST_APPID.to_string(),
                        manifest_id: depot.manifest_id.clone(),
                        size: depot.size,
                    })
                    .collect(),
                install_scripts: Vec::new(),
            })
        })
    };
    Ok(App {
        appid,
        name,
        install_dir: folder,
        manifest,
    })
}

/// Moves a directory without ever replacing another one: creating the target
/// fails if it exists, and a rename only replaces an empty directory.
fn publish(source: &Path, target: &Path) -> io::Result<()> {
    if cfg!(unix) {
        fs::create_dir(target)?;
    }
    fs::rename(source, target).inspect_err(|_| {
        // Only deletes it when empty.
        let _ = fs::remove_dir(target);
    })
}

fn create_new(path: &Path, content: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(content).inspect_err(|_| {
        let _ = fs::remove_file(path);
    })
}

/// Lets `import` verify the restored game later. Not needed by Steam.
fn keep_manifests(contents: &Contents, cache: &Path) {
    if fs::create_dir_all(cache).is_err() {
        return;
    }
    for depot in &contents.inventory.depots {
        let name = verify::manifest_file_name(&depot.depot_id, &depot.manifest_id);
        if let Ok(content) = fs::read(&depot.source) {
            // One that is already there is left alone.
            let _ = create_new(&cache.join(name), &content);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{temp_dir, write_manifest, ManifestFile};
    use std::cell::Cell;

    const ACF: &str =
        "\"AppState\"\n{\n\"appid\" \"10\"\n\"name\" \"Game\"\n\"StateFlags\" \"4\"\n\
        \"installdir\" \"Game\"\n\"buildid\" \"1\"\n\"LastOwner\" \"123\"\n\"InstalledDepots\"\n\
        {\n\"11\"\n{\n\"manifest\" \"1\"\n\"size\" \"1\"\n}\n}\n}\n";

    fn library(root: &Path) -> SteamLibrary {
        fs::create_dir_all(root.join("library/steamapps/common")).unwrap();
        SteamLibrary::open(&root.join("library")).unwrap()
    }

    /// An archive that was not compressed.
    fn archive(root: &Path) {
        let archive = root.join("Packed");
        fs::create_dir_all(archive.join("steamapps/common/Game/data")).unwrap();
        fs::write(archive.join("steamapps/common/Game/data/a"), b"a").unwrap();
        fs::write(archive.join("steamapps/common/Game/run.sh"), b"#!/bin/sh").unwrap();
        fs::write(archive.join("steamapps/appmanifest_10.acf"), ACF).unwrap();
        let files = [
            ManifestFile::File("data/a", b"a"),
            ManifestFile::File("run.sh", b"#!/bin/sh"),
        ];
        write_manifest(&archive.join("depotcache"), 11, 1, &files);
    }

    fn run(
        root: &Path,
        library: &SteamLibrary,
        running: &dyn Fn() -> bool,
    ) -> Result<Restored, String> {
        let request = Request {
            settings: &Settings::default(),
            directory: root,
            archive: "Packed",
            password: None,
            appid: Some("10"),
            library,
            install_dir: None,
        };
        let libraries = [library.clone()];
        restore_with(
            &request,
            &CancellationToken::new(),
            &|_| {},
            &libraries,
            running,
        )
        .map_err(|error| error.to_string())
    }

    fn names(directory: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn restores_into_a_library_once() {
        let root = temp_dir("restore");
        archive(&root);
        let library = library(&root);
        let restored = run(&root, &library, &|| false).unwrap();
        assert!(restored.registered);
        assert_eq!(restored.files, 2);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |name: &str| {
                let metadata = fs::metadata(restored.folder.join(name)).unwrap();
                metadata.permissions().mode() & 0o111
            };
            assert_eq!((mode("data/a"), mode("run.sh")), (0, 0o111));
        }
        assert_eq!(fs::read(restored.folder.join("data/a")).unwrap(), b"a");
        assert_eq!(
            names(&library.steamapps),
            ["appmanifest_10.acf", "common", "depotcache"]
        );
        let text = fs::read_to_string(library.steamapps.join("appmanifest_10.acf")).unwrap();
        assert!(!text.contains("123"));
        // The archive itself is untouched.
        assert!(root.join("Packed/steamapps/common/Game/data/a").is_file());

        let error = run(&root, &library, &|| false).unwrap_err();
        assert!(error.contains("already installed"), "{error}");
        // Files without an app manifest are not replaced either.
        fs::remove_file(library.steamapps.join("appmanifest_10.acf")).unwrap();
        fs::rename(&restored.folder, library.steamapps.join("common/GAME")).unwrap();
        let error = run(&root, &library, &|| false).unwrap_err();
        assert!(error.contains("already exists"), "{error}");
        assert_eq!(names(&library.steamapps), ["common", "depotcache"]);
    }

    #[test]
    fn leaves_the_library_alone_when_something_is_wrong() {
        let root = temp_dir("restore-refused");
        archive(&root);
        let library = library(&root);
        assert_eq!(
            run(&root, &library, &|| true).unwrap_err(),
            STEAM_IS_RUNNING
        );
        // Steam started in the meantime.
        let calls = Cell::new(0);
        let started = || calls.replace(calls.get() + 1) > 0;
        assert_eq!(
            run(&root, &library, &started).unwrap_err(),
            STEAM_IS_RUNNING
        );
        fs::write(root.join("Packed/steamapps/common/Game/data/a"), b"b").unwrap();
        assert!(run(&root, &library, &|| false).is_err());
        assert_eq!(names(&library.steamapps), ["common"]);
        assert!(names(&library.steamapps.join("common")).is_empty());
    }

    #[test]
    fn describes_archives_of_the_script() {
        let root = temp_dir("restore-script");
        fs::create_dir_all(root.join("game")).unwrap();
        fs::write(root.join("game/a"), b"a").unwrap();
        let files = [ManifestFile::File("a", b"a")];
        write_manifest(&root.join("metadata/depotcache"), 11, 1, &files);
        let backup = |build: &str, folder: &str| {
            let text = serde_json::json!({
                "appid": "10", "name": "Game", "filename_build_id": build,
                "install_dir_candidate": folder,
            });
            fs::write(root.join("metadata/backup.json"), text.to_string()).unwrap();
            check::verify_contents(&root, &CancellationToken::new()).unwrap()
        };
        let app = describe(&root, &backup("7", "The Game"), None).unwrap();
        assert_eq!(app.install_dir, "The Game");
        assert!(app.manifest.unwrap().contains("\"7\""));
        // Without a build, Steam has to look at the files itself.
        let contents = backup("", "");
        assert!(describe(&root, &contents, None).is_err());
        assert!(describe(&root, &contents, Some("../x")).is_err());
        let app = describe(&root, &contents, Some("Game")).unwrap();
        assert!(app.manifest.is_none());
    }
}
