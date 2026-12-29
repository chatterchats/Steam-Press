//! Modern egui desktop interface for Steam Press.

use crate::state::{
    load_history, save_history, EntryStatus, GameQueue, HistoryEntry, LogEntry, LogLevel,
    WorkerEvent, WorkshopQueue,
};
use crate::updater::{self, AvailableUpdate};
use eframe::egui;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use steam_press_core::check::{self, ArchiveKey};
use steam_press_core::compressor::Compressor;
use steam_press_core::config::{Paths, Settings};
use steam_press_core::credentials::{CredentialStore, SavedCredentials};
use steam_press_core::delta::{self, BuildVersion, ChainConvertReport, ConvertChainOptions};
use steam_press_core::depots::DepotNames;
use steam_press_core::downloader::qr_login::{self, QrCode};
use steam_press_core::downloader::steamcmd::Lookup;
use steam_press_core::downloader::{normalize_steam_guard_code, Credentials, DownloaderKind};
use steam_press_core::events::{CancellationToken, EventSink, FinishStatus, PackEvent, Stage};
use steam_press_core::import::{self, ImportOptions};
use steam_press_core::installed::{self, ArchiveState, InstalledGame};
use steam_press_core::library::{self, ArchiveStatus, GameKey, LibraryGame};
use steam_press_core::pack::{PackOptions, PackStatus, Packer};
use steam_press_core::platform::Platform;
use steam_press_core::queue::{GameJob, WorkshopJob};
use steam_press_core::restore::{self, Restored, SteamLibrary};
use steam_press_core::steam::StoreSearchItem;
use steam_press_core::tooling;
use steam_press_core::workshop::WorkshopPacker;

type CancelHook = Box<dyn Fn() + Send + Sync>;
type SharedHook = Arc<Mutex<Option<CancelHook>>>;

mod icons {
    pub const DRIVE: &str = "\u{e0ed}";
    pub const LIBRARY: &str = "\u{e100}";
    pub const WORKSHOP: &str = "\u{e0ec}";
    pub const DEPOTS: &str = "\u{e0ad}";
    pub const SETTINGS: &str = "\u{e154}";
    pub const PACKAGE: &str = "\u{e129}";
    pub const SEARCH: &str = "\u{e151}";
    pub const PLAY: &str = "\u{e13c}";
    pub const STOP: &str = "\u{e167}";
    pub const PLUS: &str = "\u{e13d}";
    pub const DOWNLOAD: &str = "\u{e0b2}";
    pub const UPLOAD: &str = "\u{e19e}";
    pub const SAVE: &str = "\u{e14d}";
    pub const TRASH: &str = "\u{e18e}";
    pub const REFRESH: &str = "\u{e145}";
    pub const FOLDER: &str = "\u{e247}";
    pub const SUN: &str = "\u{e178}";
    pub const MOON: &str = "\u{e11e}";
    pub const CHEVRON_DOWN: &str = "\u{e06d}";
    pub const CHEVRON_UP: &str = "\u{e070}";
    pub const X: &str = "\u{e1b2}";
    pub const ARROW_UP: &str = "\u{e04a}";
    pub const ARROW_DOWN: &str = "\u{e042}";
    pub const CHECK: &str = "\u{e06c}";
    pub const ALERT: &str = "\u{e077}";
    pub const BAN: &str = "\u{e051}";
    pub const CLOCK: &str = "\u{e087}";
    pub const LOADER: &str = "\u{e10a}";
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    Library,
    Installed,
    Pack,
    Workshop,
    History,
    Depots,
    Settings,
}

#[derive(Debug, Clone)]
struct GameForm {
    appid: String,
    /// `None` queues one job per system the game supports.
    platform: Option<Platform>,
    branch: String,
    branch_password: String,
}

impl Default for GameForm {
    fn default() -> Self {
        Self {
            appid: String::new(),
            platform: Some(Platform::Linux64),
            branch: "public".to_string(),
            branch_password: String::new(),
        }
    }
}

#[derive(Debug, Clone, Default)]
struct WorkshopForm {
    appid: String,
    workshop_id: String,
}

#[derive(Debug, Clone, Default)]
struct LoginForm {
    username: String,
    password: String,
    steam_guard_code: String,
    /// Account signed in with a QR code, used unless a password is typed.
    qr_account: Option<String>,
}

impl LoginForm {
    fn uses_qr(&self) -> bool {
        self.password.is_empty()
            && self
                .qr_account
                .as_ref()
                .is_some_and(|account| account.eq_ignore_ascii_case(self.username.trim()))
    }
}

enum LibraryMessage {
    Progress(usize, usize),
    Finished(Result<(), String>),
}

struct LibraryCheck {
    receiver: Receiver<LibraryMessage>,
    progress: (usize, usize),
    /// Asked by the user, who expects to hear about the result.
    manual: bool,
}

/// Archives being unpacked and compared with Steam's manifests.
struct ArchiveCheck {
    receiver: Receiver<(ArchiveKey, Result<usize, String>)>,
    cancel: CancellationToken,
    left: usize,
}

/// Choices made before restoring a game, and the progress of the restoration.
struct RestoreDialog {
    name: String,
    appid: String,
    systems: Vec<(Platform, ArchiveKey)>,
    /// Available archived builds for each system, newest first.
    builds: Vec<Vec<BuildVersion>>,
    libraries: Vec<SteamLibrary>,
    system: usize,
    build: usize,
    library: usize,
    /// Set while the game is being restored.
    running: Option<(Receiver<RestoreMessage>, CancellationToken)>,
    message: String,
    error: Option<String>,
}

enum RestoreMessage {
    Progress(String),
    Finished(Result<Restored, String>),
}

/// Dialog for progressively converting full archives into a sequential XDelta chain.
struct DeltaChainDialog {
    name: String,
    appid: String,
    branch: String,
    systems: Vec<(Platform, PathBuf)>,
    /// Discovered builds per system, oldest first.
    builds: Vec<Vec<BuildVersion>>,
    system: usize,
    base_build: usize,
    prune: bool,
    running: Option<(Receiver<DeltaChainMessage>, CancellationToken)>,
    message: String,
    error: Option<String>,
}

enum DeltaChainMessage {
    Progress(String),
    Finished(Result<ChainConvertReport, String>),
}

/// Settings a folder can be picked for.
#[derive(Clone, Copy)]
enum FolderSetting {
    Output,
    Work,
}

struct PlatformLookup {
    form: GameForm,
    receiver: Receiver<Result<Vec<Platform>, String>>,
}

enum QrMessage {
    Code(QrCode),
    Finished(Result<String, String>),
}

/// QR sign-in in progress. Dropping it stops DepotDownloader.
struct QrLogin {
    receiver: Receiver<QrMessage>,
    cancel: CancellationToken,
    code: Option<QrCode>,
}

impl Drop for QrLogin {
    fn drop(&mut self) {
        self.cancel.cancel();
        // The channel closes once the child process is gone.
        while self.receiver.recv_timeout(Duration::from_secs(1)).is_ok() {}
    }
}

#[derive(Debug, Clone)]
struct GuardRetry {
    game: Option<GameJob>,
    workshop: Option<WorkshopJob>,
}

#[derive(Debug, Clone, Copy)]
enum RowAction {
    Up(usize),
    Down(usize),
    Remove(usize),
}

enum UiAction {
    StartGames,
    StartWorkshop,
    Cancel,
    SaveSettings,
    SaveLogin,
    DeleteLogin,
    StartQrLogin,
    CancelQrLogin,
    SyncDepots,
    ImportGames,
    ExportGames,
    ImportWorkshop,
    ExportWorkshop,
}

#[derive(Clone, Copy)]
struct Palette {
    dark: bool,
    bg: egui::Color32,
    panel: egui::Color32,
    card: egui::Color32,
    input: egui::Color32,
    hover: egui::Color32,
    border: egui::Color32,
    text: egui::Color32,
    muted: egui::Color32,
    accent: egui::Color32,
    accent_text: egui::Color32,
    success: egui::Color32,
    warning: egui::Color32,
    danger: egui::Color32,
}

impl Palette {
    fn for_mode(dark: bool) -> Self {
        let rgb = egui::Color32::from_rgb;
        if dark {
            Self {
                dark,
                bg: rgb(13, 16, 22),
                panel: rgb(18, 22, 30),
                card: rgb(23, 28, 38),
                input: rgb(29, 35, 46),
                hover: rgb(37, 44, 58),
                border: rgb(47, 56, 73),
                text: rgb(232, 237, 245),
                muted: rgb(145, 156, 176),
                accent: rgb(94, 234, 212),
                accent_text: rgb(4, 40, 35),
                success: rgb(74, 222, 128),
                warning: rgb(250, 204, 21),
                danger: rgb(248, 113, 113),
            }
        } else {
            Self {
                dark,
                bg: rgb(246, 247, 251),
                panel: rgb(255, 255, 255),
                card: rgb(255, 255, 255),
                input: rgb(247, 248, 252),
                hover: rgb(238, 242, 248),
                border: rgb(221, 226, 236),
                text: rgb(23, 29, 41),
                muted: rgb(100, 112, 133),
                accent: rgb(15, 118, 110),
                accent_text: rgb(255, 255, 255),
                success: rgb(21, 128, 61),
                warning: rgb(180, 83, 9),
                danger: rgb(185, 28, 28),
            }
        }
    }

    fn soft(&self, color: egui::Color32, alpha: u8) -> egui::Color32 {
        egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), alpha)
    }

    fn status_colors(&self, status: &EntryStatus) -> (egui::Color32, egui::Color32) {
        match status {
            EntryStatus::Ready => (self.input, self.muted),
            EntryStatus::Running => (self.soft(self.accent, 32), self.accent),
            EntryStatus::Done => (self.soft(self.success, 30), self.success),
            EntryStatus::Skipped => (self.soft(self.warning, 30), self.warning),
            EntryStatus::Failed(_) => (self.soft(self.danger, 30), self.danger),
            EntryStatus::Cancelled => (self.soft(self.warning, 24), self.warning),
        }
    }

    fn level_color(&self, level: LogLevel) -> egui::Color32 {
        match level {
            LogLevel::Info => self.muted,
            LogLevel::Step => self.accent,
            LogLevel::Success => self.success,
            LogLevel::Warning => self.warning,
            LogLevel::Error => self.danger,
        }
    }
}

#[derive(Debug, Default)]
struct UpdateState {
    available: Option<AvailableUpdate>,
    checking: bool,
    installing: bool,
    message: Option<String>,
    error: Option<String>,
}

enum UpdateMessage {
    Checked(Result<Option<AvailableUpdate>, String>),
    Installed(Result<(), String>),
}

pub struct SteamPressApp {
    paths: Paths,
    settings: Settings,
    downloader_kind: DownloaderKind,
    tab: Tab,
    game_queue: GameQueue,
    workshop_queue: WorkshopQueue,
    history: Vec<HistoryEntry>,
    history_path: PathBuf,
    game_form: GameForm,
    workshop_form: WorkshopForm,
    login: LoginForm,
    qr_login: Option<QrLogin>,
    guard_retry: Option<GuardRetry>,
    game_search: String,
    game_search_results: Vec<StoreSearchItem>,
    game_search_error: Option<String>,
    game_search_receiver: Option<Receiver<Result<Vec<StoreSearchItem>, String>>>,
    searching_games: bool,
    /// Game whose supported systems are being looked up.
    platform_lookup: Option<PlatformLookup>,
    library: Vec<LibraryGame>,
    library_filter: String,
    library_check: Option<LibraryCheck>,
    archive_check: Option<ArchiveCheck>,
    installed: Vec<InstalledGame>,
    /// Backups of installed games started here, by App ID.
    installed_status: HashMap<String, EntryStatus>,
    installed_filter: String,
    restore: Option<RestoreDialog>,
    delta_chain: Option<DeltaChainDialog>,
    /// What went wrong since the start, even when no result could be saved.
    archive_errors: HashMap<ArchiveKey, String>,
    /// For the archives that do not use the one of the settings. Never saved.
    archive_password: String,
    /// Off in tests, which must not use the network.
    library_auto: bool,
    update: UpdateState,
    update_receiver: Option<Receiver<UpdateMessage>>,
    update_started: bool,
    applied_dark: Option<bool>,
    depot_names: DepotNames,
    depot_search: String,
    depot_notice: Option<String>,
    queue_io_path: String,
    workshop_io_path: String,
    /// Settings as they are on disk.
    saved_settings: Settings,
    default_work_dir: PathBuf,
    folder_pick: Option<(FolderSetting, Receiver<Option<PathBuf>>)>,
    output_dir_text: String,
    work_dir_text: String,
    steamcmd_text: String,
    depotdownloader_text: String,
    sevenzip_text: String,
    rar_text: String,
    xdelta_text: String,
    template_text: String,
    custom_options_text: String,
    stage: String,
    progress: f32,
    log: Vec<LogEntry>,
    activity_open: bool,
    status_message: Option<String>,
    error: Option<String>,
    running: bool,
    cancel_requested: Arc<AtomicBool>,
    allow_close: bool,
    close_dialog: bool,
    receiver: Option<Receiver<WorkerEvent>>,
    cancel_hook: Option<SharedHook>,
}

/// Prefix of the jobs that back up an installed game, followed by its App ID.
const BACKUP_JOB: &str = "installed:";

/// Backs up one installed game, and always reports how it ended.
fn back_up(options: &ImportOptions, sender: &mpsc::Sender<WorkerEvent>) {
    let job = format!("{BACKUP_JOB}{}", options.appid);
    let (events, name) = (sender.clone(), job.clone());
    // The import names its events after the archive, which is not known here.
    let sink = EventSink::new(move |event| {
        let job = name.clone();
        let event = match event {
            PackEvent::Stage { stage, message, .. } => PackEvent::Stage {
                job,
                stage,
                message,
            },
            PackEvent::Progress {
                percent, message, ..
            } => PackEvent::Progress {
                job,
                percent,
                message,
            },
            // Sent below, for every outcome.
            PackEvent::Finished { .. } => return,
            log => log,
        };
        let _ = events.send(WorkerEvent::Event(event));
    });
    sink.emit(PackEvent::Stage {
        job: String::new(),
        stage: Stage::Preflight,
        message: "Reading the installed game".to_string(),
    });
    let result = import::import_local(options, sink);
    let (status, outcome, output) = match result {
        _ if options.cancel.is_cancelled() => {
            (FinishStatus::Cancelled, "Cancelled".to_string(), None)
        }
        Ok(done) if matches!(done.status, PackStatus::Skipped) => (
            FinishStatus::Skipped,
            "Archive already exists".to_string(),
            done.output,
        ),
        Ok(done) => (
            FinishStatus::Completed,
            format!("{} official files archived", done.verified_files),
            done.output,
        ),
        Err(error) => (FinishStatus::Failed, error.to_string(), None),
    };
    let _ = sender.send(WorkerEvent::Event(PackEvent::Finished {
        job,
        status,
        outcome,
        output,
    }));
}

impl RestoreDialog {
    fn new(game: &LibraryGame, paths: &Paths) -> Self {
        let systems: Vec<_> = game
            .systems
            .iter()
            .map(|system| {
                let archive = (system.directory.clone(), system.archive.clone());
                (system.platform, archive)
            })
            .collect();
        let builds: Vec<Vec<BuildVersion>> = game
            .systems
            .iter()
            .map(|system| {
                let mut found = delta::discover_builds(
                    paths,
                    &system.directory,
                    Some(&game.appid),
                    Some(system.platform),
                    Some(&game.branch),
                );
                found.reverse();
                found
            })
            .collect();
        // The version made for this computer, when there is one.
        let native = |platform: &Platform| match platform {
            Platform::Linux64 | Platform::Linux32 => cfg!(target_os = "linux"),
            Platform::Mac => cfg!(target_os = "macos"),
            _ => cfg!(windows),
        };
        Self {
            name: game.name.clone(),
            appid: game.appid.clone(),
            system: systems
                .iter()
                .position(|(platform, _)| native(platform))
                .unwrap_or(0),
            systems,
            builds,
            libraries: restore::steam_libraries(),
            build: 0,
            library: 0,
            running: None,
            message: String::new(),
            error: None,
        }
    }

    fn selected_archive(&self) -> Option<ArchiveKey> {
        if let Some(selected) = self
            .builds
            .get(self.system)
            .and_then(|list| list.get(self.build))
        {
            return Some((selected.directory.clone(), selected.stem.clone()));
        }
        self.systems
            .get(self.system)
            .map(|(_, archive)| archive.clone())
    }
}

impl DeltaChainDialog {
    fn new(game: &LibraryGame, paths: &Paths) -> Self {
        let systems: Vec<(Platform, PathBuf)> = game
            .systems
            .iter()
            .map(|system| (system.platform, system.directory.clone()))
            .collect();
        let builds: Vec<Vec<BuildVersion>> = game
            .systems
            .iter()
            .map(|system| {
                delta::discover_builds(
                    paths,
                    &system.directory,
                    Some(&game.appid),
                    Some(system.platform),
                    Some(&game.branch),
                )
            })
            .collect();
        let system = builds.iter().position(|list| list.len() > 1).unwrap_or(0);
        let base_build = builds
            .get(system)
            .and_then(|list| list.iter().position(|build| !build.is_delta))
            .unwrap_or(0);
        Self {
            name: game.name.clone(),
            appid: game.appid.clone(),
            branch: game.branch.clone(),
            systems,
            builds,
            system,
            base_build,
            prune: false,
            running: None,
            message: String::new(),
            error: None,
        }
    }
}

impl SteamPressApp {
    pub fn new(_context: &eframe::CreationContext<'_>) -> Self {
        let paths = Paths::discover();
        let _ = paths.ensure();
        let mut settings = Settings::load(&paths);
        if settings.key.trim().is_empty() {
            settings.ensure_key();
            let _ = settings.save(&paths);
        }

        let depot_names = DepotNames::load(paths.depots_file()).unwrap_or_default();
        let saved = CredentialStore::new(&paths)
            .load(&settings.key)
            .ok()
            .flatten();
        let login = LoginForm {
            username: saved
                .as_ref()
                .map(|saved| saved.username.clone())
                .unwrap_or_default(),
            password: saved
                .as_ref()
                .and_then(|saved| saved.password.clone())
                .unwrap_or_default(),
            steam_guard_code: String::new(),
            qr_account: saved
                .filter(|saved| saved.qr_session)
                .map(|saved| saved.username),
        };
        let mut app = Self::assemble(paths, settings, depot_names, login);
        app.reload_library();
        if !app.library.is_empty() {
            app.tab = Tab::Library;
        }
        app
    }

    fn assemble(
        mut paths: Paths,
        settings: Settings,
        depot_names: DepotNames,
        login: LoginForm,
    ) -> Self {
        let default_work_dir = paths.work_dir.clone();
        let saved_settings = settings.clone();
        settings.apply(&mut paths);
        let output_dir_text = path_text(settings.output_dir.as_ref());
        let work_dir_text = path_text(settings.work_dir.as_ref());
        let steamcmd_text = path_text(settings.steamcmd_path.as_ref());
        let depotdownloader_text = path_text(settings.depotdownloader_path.as_ref());
        let sevenzip_text = path_text(settings.sevenzip_path.as_ref());
        let rar_text = path_text(settings.rar_path.as_ref());
        let xdelta_text = path_text(settings.xdelta_path.as_ref());
        let template_text = path_text(settings.template.as_ref());
        let custom_options_text = settings.custom_compress_options.clone().unwrap_or_default();
        let queue_file = paths.config_dir.join("queue.sspq");
        let workshop_file = paths.config_dir.join("queue.sswq");
        let history_path = paths.config_dir.join("history.json");
        let history = load_history(&history_path);
        let mut game_queue = GameQueue::default();
        if let Ok(load) = steam_press_core::queue::load_game_queue(&queue_file) {
            for job in load.jobs {
                game_queue.push(job);
            }
        }
        let mut workshop_queue = WorkshopQueue::default();
        if let Ok(load) = steam_press_core::queue::load_workshop_queue(&workshop_file) {
            for job in load.jobs {
                workshop_queue.push(job);
            }
        }

        Self {
            queue_io_path: queue_file.to_string_lossy().into_owned(),
            workshop_io_path: workshop_file.to_string_lossy().into_owned(),
            paths,
            downloader_kind: if login.uses_qr() {
                DownloaderKind::DepotDownloader
            } else {
                settings.downloader.unwrap_or_default()
            },
            settings,
            tab: Tab::Pack,
            game_queue,
            workshop_queue,
            history,
            history_path,
            game_form: GameForm::default(),
            workshop_form: WorkshopForm::default(),
            login,
            qr_login: None,
            guard_retry: None,
            game_search: String::new(),
            game_search_results: Vec::new(),
            game_search_error: None,
            game_search_receiver: None,
            searching_games: false,
            platform_lookup: None,
            library: Vec::new(),
            library_filter: String::new(),
            library_check: None,
            archive_check: None,
            installed: Vec::new(),
            installed_status: HashMap::new(),
            installed_filter: String::new(),
            restore: None,
            delta_chain: None,
            archive_errors: HashMap::new(),
            archive_password: String::new(),
            library_auto: true,
            update: UpdateState::default(),
            update_receiver: None,
            update_started: false,
            applied_dark: None,
            depot_names,
            depot_search: String::new(),
            depot_notice: None,
            saved_settings,
            default_work_dir,
            folder_pick: None,
            output_dir_text,
            work_dir_text,
            steamcmd_text,
            depotdownloader_text,
            sevenzip_text,
            rar_text,
            xdelta_text,
            template_text,
            custom_options_text,
            stage: "Idle".to_string(),
            progress: 0.0,
            log: Vec::new(),
            activity_open: true,
            status_message: None,
            error: None,
            running: false,
            cancel_requested: Arc::new(AtomicBool::new(false)),
            allow_close: false,
            close_dialog: false,
            receiver: None,
            cancel_hook: None,
        }
    }

    #[cfg(test)]
    fn for_tests(root: &std::path::Path) -> Self {
        let paths = Paths::under(root);
        let _ = paths.ensure();
        let mut settings = Settings {
            dark_mode: true,
            ..Default::default()
        };
        settings.ensure_key();
        let mut app = Self::assemble(paths, settings, DepotNames::default(), LoginForm::default());
        // Tests must not reach the GitHub API.
        app.update_started = true;
        app.library_auto = false;
        app
    }

    fn output_dir(&self) -> PathBuf {
        self.settings.output_dir(&self.paths)
    }

    fn start_game_search(&mut self, context: &egui::Context) {
        let term = self.game_search.trim().to_string();
        if term.chars().count() < 2 {
            self.game_search_error = Some("Type at least two characters.".to_string());
            return;
        }
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(steam_press_core::steam::search_store(&term));
        });
        self.game_search_receiver = Some(receiver);
        self.searching_games = true;
        self.game_search_error = None;
        self.game_search_results.clear();
        context.request_repaint();
    }

    fn reload_library(&mut self) {
        self.library = library::load(&self.paths, &self.settings);
    }

    fn start_library_check(&mut self, games: Vec<GameKey>, manual: bool) {
        if self.library_check.is_some() || games.is_empty() {
            return;
        }
        let (sender, receiver) = mpsc::channel();
        let paths = self.paths.clone();
        let settings = self.settings.clone();
        let progress = (0, games.len());
        std::thread::spawn(move || {
            let updates = sender.clone();
            let result = library::check(
                &paths,
                &settings,
                &games,
                &CancellationToken::new(),
                move |done, total| {
                    let _ = updates.send(LibraryMessage::Progress(done, total));
                },
            );
            let _ = sender.send(LibraryMessage::Finished(result));
        });
        self.library_check = Some(LibraryCheck {
            receiver,
            progress,
            manual,
        });
    }

    fn start_restore(&mut self) {
        let Some(dialog) = &mut self.restore else {
            return;
        };
        let (Some(archive), Some(library)) = (
            dialog.selected_archive(),
            dialog.libraries.get(dialog.library).cloned(),
        ) else {
            return;
        };
        let (sender, receiver) = mpsc::channel();
        let cancel = CancellationToken::new();
        let (settings, password) = (self.settings.clone(), self.archive_password.clone());
        let (appid, token) = (dialog.appid.clone(), cancel.clone());
        dialog.error = None;
        dialog.message = "Checking the archive".to_string();
        dialog.running = Some((receiver, cancel));
        std::thread::spawn(move || {
            let request = restore::Request {
                settings: &settings,
                directory: &archive.0,
                archive: &archive.1,
                password: Some(&password),
                appid: Some(&appid),
                library: &library,
                install_dir: None,
            };
            let result = restore::restore(&request, &token, &|message| {
                let _ = sender.send(RestoreMessage::Progress(message.to_string()));
            });
            let result = result.map_err(|error| error.to_string());
            let _ = sender.send(RestoreMessage::Finished(result));
        });
    }

    fn restore_dialog(&mut self, context: &egui::Context, palette: &Palette) {
        let Some(dialog) = &mut self.restore else {
            return;
        };
        let messages: Vec<RestoreMessage> = dialog
            .running
            .iter()
            .flat_map(|(receiver, _)| receiver.try_iter())
            .collect();
        let mut done = None;
        for message in messages {
            match message {
                RestoreMessage::Progress(message) => dialog.message = message,
                RestoreMessage::Finished(result) => {
                    dialog.running = None;
                    match result {
                        Ok(restored) => {
                            let platform = dialog.systems.get(dialog.system).map(|system| system.0);
                            done = Some(format!(
                                "{} restored. {}",
                                restored.name,
                                restored.next_step(platform)
                            ));
                        }
                        Err(error) => dialog.error = Some(error),
                    }
                }
            }
        }
        if let Some(message) = done {
            self.push_log(LogLevel::Info, message.clone());
            self.status_message = Some(message);
            self.restore = None;
            return;
        }

        let (mut start, mut close) = (false, false);
        egui::Window::new(format!("Restore {}", dialog.name))
            .id(egui::Id::new("restore"))
            .collapsible(false)
            .resizable(false)
            .default_width(460.0)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(context, |ui| {
                ui.set_max_width(460.0);
                let idle = dialog.running.is_none();
                ui.add_enabled_ui(idle, |ui| {
                    ui.label(field_label(palette, "Version"));
                    for (index, (platform, _)) in dialog.systems.iter().enumerate() {
                        if ui
                            .radio_value(&mut dialog.system, index, platform.label())
                            .changed()
                        {
                            dialog.build = 0;
                        }
                    }
                    if let Some(builds) = dialog.builds.get(dialog.system) {
                        if builds.len() > 1 {
                            ui.add_space(8.0);
                            ui.label(field_label(palette, "Build"));
                            for (index, build) in builds.iter().enumerate() {
                                let kind = if build.is_delta { "xdelta" } else { "full" };
                                let label = format!(
                                    "Build {} ({kind}, {})",
                                    build.build_id,
                                    file_size(build.size)
                                );
                                ui.radio_value(&mut dialog.build, index, label);
                            }
                        }
                    }
                    ui.add_space(8.0);
                    ui.label(field_label(palette, "Steam library"));
                    for (index, library) in dialog.libraries.iter().enumerate() {
                        ui.radio_value(
                            &mut dialog.library,
                            index,
                            format!(
                                "{} ({} free)",
                                library.steamapps.display(),
                                file_size(library.free)
                            ),
                        );
                    }
                    if dialog.libraries.is_empty() {
                        ui.label("No Steam library was found on this computer.");
                    }
                    ui.add_space(8.0);
                    ui.label(field_label(palette, "Password"));
                    ui.add(
                        egui::TextEdit::singleline(&mut self.archive_password)
                            .password(true)
                            .hint_text("if it is not the one in Settings"),
                    );
                });
                ui.add_space(8.0);
                ui.label(
                    egui::RichText::new(
                        "Quit Steam first. Every file is checked before anything appears in the \
                         library, and an installed game is never replaced.",
                    )
                    .size(11.5)
                    .color(palette.muted),
                );
                if let Some(error) = &dialog.error {
                    ui.add_space(6.0);
                    ui.label(egui::RichText::new(error).size(11.5).color(palette.danger));
                }
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if let Some((_, cancel)) = &dialog.running {
                        ui.spinner();
                        ui.label(&dialog.message);
                        if secondary_button(ui, palette, icons::STOP, "Cancel").clicked() {
                            cancel.cancel();
                        }
                        return;
                    }
                    let ready = !dialog.libraries.is_empty();
                    start = primary_button(ui, palette, icons::UPLOAD, "Restore", ready).clicked();
                    close = secondary_button(ui, palette, icons::X, "Close").clicked();
                });
            });
        if start {
            self.start_restore();
        }
        if close {
            self.restore = None;
        }
    }

    fn start_delta_chain(&mut self) {
        let Some(dialog) = &mut self.delta_chain else {
            return;
        };
        let Some((platform, directory)) = dialog.systems.get(dialog.system).cloned() else {
            return;
        };
        let base_build = dialog
            .builds
            .get(dialog.system)
            .and_then(|list| list.get(dialog.base_build))
            .map(|build| build.build_id.clone());
        let (sender, receiver) = mpsc::channel();
        let cancel = CancellationToken::new();
        let settings = self.settings.clone();
        let paths = self.paths.clone();
        let appid = dialog.appid.clone();
        let branch = dialog.branch.clone();
        let password = (!self.archive_password.is_empty()).then(|| self.archive_password.clone());
        let prune = dialog.prune;
        let token = cancel.clone();
        dialog.error = None;
        dialog.message = "Preparing XDelta chain conversion...".to_string();
        dialog.running = Some((receiver, cancel));
        std::thread::spawn(move || {
            let progress_sender = sender.clone();
            let sink = EventSink::new(move |event| {
                if let PackEvent::Log(line) = event {
                    let _ = progress_sender.send(DeltaChainMessage::Progress(line));
                }
            });
            let result = delta::convert_chain(
                &ConvertChainOptions {
                    settings: &settings,
                    paths: &paths,
                    directory: &directory,
                    appid: Some(&appid),
                    platform: Some(platform),
                    branch: Some(&branch),
                    base_build: base_build.as_deref(),
                    password: password.as_deref(),
                    prune,
                },
                &token,
                &sink,
            )
            .map_err(|error| error.to_string());
            let _ = sender.send(DeltaChainMessage::Finished(result));
        });
    }

    fn delta_chain_dialog(&mut self, context: &egui::Context, palette: &Palette) {
        let Some(dialog) = &mut self.delta_chain else {
            return;
        };
        let messages: Vec<DeltaChainMessage> = dialog
            .running
            .iter()
            .flat_map(|(receiver, _)| receiver.try_iter())
            .collect();
        let mut done = None;
        for message in messages {
            match message {
                DeltaChainMessage::Progress(message) => dialog.message = message,
                DeltaChainMessage::Finished(result) => {
                    dialog.running = None;
                    match result {
                        Ok(report) => {
                            let converted =
                                report.steps.iter().filter(|step| !step.skipped).count();
                            let saved = report
                                .total_old_bytes
                                .saturating_sub(report.total_delta_bytes);
                            let summary = if converted == 0 {
                                format!(
                                    "{}: all builds after {} are already XDelta patches.",
                                    dialog.name, report.base_build
                                )
                            } else {
                                format!(
                                    "{}: created {converted} verified XDelta patch(es) from build {} (saved {}).",
                                    dialog.name,
                                    report.base_build,
                                    file_size(saved)
                                )
                            };
                            done = Some(summary);
                        }
                        Err(error) => dialog.error = Some(error),
                    }
                }
            }
        }
        if let Some(message) = done {
            self.push_log(LogLevel::Success, message.clone());
            self.status_message = Some(message);
            self.delta_chain = None;
            self.reload_library();
            return;
        }

        let (mut start, mut close) = (false, false);
        egui::Window::new(format!("XDelta Chain — {}", dialog.name))
            .id(egui::Id::new("delta-chain"))
            .collapsible(false)
            .resizable(false)
            .default_width(480.0)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(context, |ui| {
                ui.set_max_width(480.0);
                let idle = dialog.running.is_none();
                let mut can_convert = false;
                ui.add_enabled_ui(idle, |ui| {
                    if dialog.systems.len() > 1 {
                        ui.label(field_label(palette, "Version"));
                        for (index, (platform, _)) in dialog.systems.iter().enumerate() {
                            if ui
                                .radio_value(&mut dialog.system, index, platform.label())
                                .changed()
                            {
                                dialog.base_build = dialog
                                    .builds
                                    .get(index)
                                    .and_then(|list| list.iter().position(|b| !b.is_delta))
                                    .unwrap_or(0);
                            }
                        }
                        ui.add_space(8.0);
                    }
                    ui.label(field_label(palette, "Base build (start of forward chain)"));
                    if let Some(builds) = dialog.builds.get(dialog.system) {
                        can_convert = builds.len() > 1 && dialog.base_build + 1 < builds.len();
                        for (index, build) in builds.iter().enumerate() {
                            let kind = if build.is_delta { "xdelta" } else { "full" };
                            let label = format!(
                                "Build {} ({kind}, {})",
                                build.build_id,
                                file_size(build.size)
                            );
                            ui.radio_value(&mut dialog.base_build, index, label);
                        }
                        if builds.len() <= 1 {
                            ui.label(
                                egui::RichText::new("Need at least two builds to create a chain.")
                                    .size(11.5)
                                    .color(palette.muted),
                            );
                        }
                    }
                    ui.add_space(8.0);
                    ui.checkbox(&mut dialog.prune, "Delete replaced full archives after verification")
                        .on_hover_text(
                            "Each patch is replayed and verified byte-for-byte and against Steam \
                             depot manifests before any original archive is removed.",
                        );
                    ui.add_space(8.0);
                    ui.label(field_label(palette, "Password"));
                    ui.add(
                        egui::TextEdit::singleline(&mut self.archive_password)
                            .password(true)
                            .hint_text("if it is not the one in Settings"),
                    );
                });
                ui.add_space(8.0);
                ui.label(
                    egui::RichText::new(
                        "Progressively creates per-file XDelta3 patches for every build after the \
                         chosen base. Each patch includes README-XDELTA.txt with apply instructions.",
                    )
                    .size(11.5)
                    .color(palette.muted),
                );
                if let Some(error) = &dialog.error {
                    ui.add_space(6.0);
                    ui.label(egui::RichText::new(error).size(11.5).color(palette.danger));
                }
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if let Some((_, cancel)) = &dialog.running {
                        ui.spinner();
                        ui.label(&dialog.message);
                        if secondary_button(ui, palette, icons::STOP, "Cancel").clicked() {
                            cancel.cancel();
                        }
                        return;
                    }
                    start = primary_button(
                        ui,
                        palette,
                        icons::PACKAGE,
                        "Convert chain",
                        can_convert,
                    )
                    .clicked();
                    close = secondary_button(ui, palette, icons::X, "Close").clicked();
                });
            });
        if start {
            self.start_delta_chain();
        }
        if close {
            self.delta_chain = None;
        }
    }

    fn start_archive_check(&mut self, archives: Vec<ArchiveKey>) {
        if self.archive_check.is_some() || archives.is_empty() {
            return;
        }
        let (sender, receiver) = mpsc::channel();
        let cancel = CancellationToken::new();
        let (settings, paths) = (self.settings.clone(), self.paths.clone());
        let (password, token) = (self.archive_password.clone(), cancel.clone());
        let left = archives.len();
        for archive in &archives {
            self.archive_errors.remove(archive);
        }
        std::thread::spawn(move || {
            for key in archives {
                let result =
                    check::verify_and_remember(&settings, &paths, &key, Some(&password), &token);
                if token.is_cancelled() {
                    break;
                }
                let _ = sender.send((key, result.map_err(|error| error.to_string())));
            }
        });
        self.archive_check = Some(ArchiveCheck {
            receiver,
            cancel,
            left,
        });
    }

    fn poll_archive_check(&mut self) {
        let Some(check) = &mut self.archive_check else {
            return;
        };
        let mut received = false;
        let finished = loop {
            match check.receiver.try_recv() {
                Ok((key, result)) => {
                    received = true;
                    check.left = check.left.saturating_sub(1);
                    if let Err(error) = result {
                        self.archive_errors.insert(key, error);
                    }
                }
                Err(mpsc::TryRecvError::Empty) => break false,
                Err(mpsc::TryRecvError::Disconnected) => break true,
            }
        };
        if finished {
            self.archive_check = None;
        }
        if received {
            self.reload_library();
        }
    }

    /// Starts the daily check when it is time, and follows a running one.
    fn poll_library(&mut self) {
        let Some(check) = &mut self.library_check else {
            if self.library_auto && self.settings.check_library {
                let due = self.library.iter().filter(|game| game.is_due());
                let due: Vec<GameKey> = due.map(LibraryGame::key).collect();
                self.start_library_check(due, false);
            }
            return;
        };
        let mut finished = None;
        while let Ok(message) = check.receiver.try_recv() {
            match message {
                LibraryMessage::Progress(done, total) => check.progress = (done, total),
                LibraryMessage::Finished(result) => finished = Some(result),
            }
        }
        let Some(result) = finished else {
            return;
        };
        let manual = check.manual;
        self.library_check = None;
        self.reload_library();
        let updates = self
            .library
            .iter()
            .filter(|game| game.is_outdated())
            .count();
        match result {
            Err(error) if manual => self.error = Some(format!("Update check: {error}")),
            Err(error) => self.push_log(LogLevel::Warning, format!("Update check: {error}")),
            Ok(()) if manual || updates > 0 => {
                let dlc = self
                    .library
                    .iter()
                    .flat_map(|game| &game.systems)
                    .any(|system| system.status == ArchiveStatus::DlcOutdated);
                self.status_message = Some(match updates {
                    0 if dlc => "Only DLC have updates; see the library.".to_string(),
                    0 => "Every archive is up to date.".to_string(),
                    1 => "1 archived game has an update.".to_string(),
                    count => format!("{count} archived games have an update."),
                });
            }
            Ok(()) => {}
        }
    }

    fn ignore_build(&mut self, game: &GameKey, build: Option<&str>) {
        if let Err(error) = library::ignore_build(&self.paths, game, build) {
            self.error = Some(format!("Library: {error}"));
        }
        self.reload_library();
    }

    fn queue_updates(&mut self, jobs: Vec<GameJob>) {
        let mut added = 0;
        for job in jobs {
            if self.game_queue.push(job) {
                added += 1;
            }
        }
        self.persist_queues();
        self.tab = Tab::Pack;
        self.error = None;
        self.status_message = Some(match added {
            0 => "Those updates are already queued.".to_string(),
            1 => "1 update added to the queue.".to_string(),
            count => format!("{count} updates added to the queue."),
        });
    }

    fn add_game(&mut self) {
        self.game_form.appid = self.game_form.appid.trim().to_string();
        if !self
            .game_form
            .appid
            .parse::<u64>()
            .is_ok_and(|value| value > 0)
        {
            self.error = Some("Enter a valid numeric App ID.".to_string());
            return;
        }
        let form = self.game_form.clone();
        if let Some(platform) = form.platform {
            self.queue_game(&form, &[platform]);
            return;
        }
        let (sender, receiver) = mpsc::channel();
        let appid = form.appid.clone();
        let lookup = Lookup::load(&self.paths, &self.settings);
        std::thread::spawn(move || {
            let _ = sender.send(steam_press_core::steam::fetch_platforms(&appid, &lookup));
        });
        self.error = None;
        self.platform_lookup = Some(PlatformLookup { form, receiver });
    }

    fn poll_platform_lookup(&mut self) {
        let received = self
            .platform_lookup
            .as_ref()
            .and_then(|lookup| lookup.receiver.try_recv().ok());
        let Some(result) = received else {
            return;
        };
        let Some(lookup) = self.platform_lookup.take() else {
            return;
        };
        match result {
            Ok(platforms) => self.queue_game(&lookup.form, &platforms),
            Err(error) => self.error = Some(error),
        }
    }

    fn queue_game(&mut self, form: &GameForm, platforms: &[Platform]) {
        let added: Vec<&str> = platforms
            .iter()
            .filter(|platform| {
                self.game_queue.push(
                    GameJob::new(**platform, form.appid.clone())
                        .with_branch(form.branch.clone(), form.branch_password.clone()),
                )
            })
            .map(|platform| platform.label())
            .collect();
        if added.is_empty() {
            self.error = Some("That job is already queued.".to_string());
            return;
        }
        self.game_form.appid.clear();
        self.game_form.branch_password.clear();
        self.game_search.clear();
        self.game_search_results.clear();
        self.game_search_error = None;
        self.error = None;
        self.status_message = Some(format!("Added to the queue: {}.", added.join(", ")));
        self.persist_queues();
    }

    fn poll_game_search(&mut self) {
        let received = self
            .game_search_receiver
            .as_ref()
            .and_then(|receiver| receiver.try_recv().ok());
        let Some(result) = received else {
            return;
        };
        self.game_search_receiver = None;
        self.searching_games = false;
        match result {
            Ok(items) => {
                if items.is_empty() {
                    self.game_search_error = Some("No games found.".to_string());
                }
                self.game_search_results = items;
            }
            Err(error) => self.game_search_error = Some(error),
        }
    }

    fn start_update_check(&mut self, context: &egui::Context) {
        if !updater::ENABLED || self.update.checking || self.update.installing {
            return;
        }
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(UpdateMessage::Checked(updater::check_for_update(
                updater::current_version(),
            )));
        });
        self.update_receiver = Some(receiver);
        self.update.checking = true;
        self.update.error = None;
        self.update.message = None;
        context.request_repaint();
    }

    fn start_update_install(&mut self, context: &egui::Context) {
        if !updater::ENABLED || self.update.installing || self.update.checking {
            return;
        }
        if self.running {
            self.update.error =
                Some("Finish the active queue before installing an update.".to_string());
            return;
        }
        let Some(update) = self.update.available.clone() else {
            return;
        };
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(UpdateMessage::Installed(updater::install(&update)));
        });
        self.update_receiver = Some(receiver);
        self.update.installing = true;
        self.update.error = None;
        self.update.message = Some("Downloading and verifying the update...".to_string());
        context.request_repaint();
    }

    fn poll_update(&mut self, context: &egui::Context) {
        let received = self
            .update_receiver
            .as_ref()
            .and_then(|receiver| receiver.try_recv().ok());
        let Some(message) = received else {
            return;
        };
        self.update_receiver = None;
        match message {
            UpdateMessage::Checked(Ok(Some(update))) => {
                self.update.checking = false;
                self.update.available = Some(update);
                self.update.message = Some("A new version is available.".to_string());
            }
            UpdateMessage::Checked(Ok(None)) => {
                self.update.checking = false;
                self.update.available = None;
                self.update.message = Some("You are running the latest version.".to_string());
            }
            UpdateMessage::Checked(Err(error)) => {
                self.update.checking = false;
                self.update.error = Some(error);
            }
            UpdateMessage::Installed(Ok(())) => {
                self.update.installing = false;
                self.update.available = None;
                self.update.message = Some("Update installed. Restarting...".to_string());
                self.allow_close = true;
                match updater::restart() {
                    Ok(()) => context.send_viewport_cmd(egui::ViewportCommand::Close),
                    Err(error) => {
                        self.allow_close = false;
                        self.update.error = Some(error);
                    }
                }
            }
            UpdateMessage::Installed(Err(error)) => {
                self.update.installing = false;
                self.update.error = Some(error);
            }
        }
    }

    fn push_log(&mut self, level: LogLevel, text: impl Into<String>) {
        self.log.push(LogEntry::new(level, text));
        if self.log.len() > 2000 {
            let overflow = self.log.len() - 2000;
            self.log.drain(0..overflow);
        }
    }

    fn current_credentials(&self) -> Result<Credentials, String> {
        let username = self.login.username.trim();
        if username.eq_ignore_ascii_case("anonymous") {
            return Ok(Credentials::anonymous());
        }
        if !username.is_empty() {
            return Ok(Credentials {
                username: username.to_string(),
                password: if self.login.password.is_empty() {
                    None
                } else {
                    Some(self.login.password.clone())
                },
                qr_session: self.login.uses_qr(),
            });
        }
        match CredentialStore::new(&self.paths).load(&self.settings.key)? {
            Some(saved) => Ok(Credentials {
                username: saved.username,
                password: saved.password,
                qr_session: saved.qr_session,
            }),
            None => Err("No account configured. Enter one below or use \"anonymous\".".to_string()),
        }
    }

    fn pack_options(&self) -> Result<PackOptions, String> {
        let credentials = self.current_credentials()?;
        Ok(PackOptions {
            settings: self.settings.clone(),
            paths: self.paths.clone(),
            downloader_kind: credentials.engine(Some(self.downloader_kind))?,
            dry_run: false,
            fresh: false,
            credentials,
            steam_guard_code: normalize_steam_guard_code(Some(&self.login.steam_guard_code)),
            depot_names: self.depot_names.clone(),
        })
    }

    fn start_games(&mut self, context: &egui::Context) {
        let jobs = self.game_queue.jobs();
        self.start_game_jobs(jobs, context, true);
    }

    fn start_game_jobs(
        &mut self,
        jobs: Vec<GameJob>,
        context: &egui::Context,
        reset_statuses: bool,
    ) {
        if self.running {
            return;
        }
        let job_count = jobs.len();
        if jobs.is_empty() {
            self.error = Some("The game queue is empty.".to_string());
            return;
        }
        let options = match self.pack_options() {
            Ok(options) => options,
            Err(error) => {
                self.error = Some(error);
                return;
            }
        };

        let (sender, receiver) = mpsc::channel();
        let sink_sender = sender.clone();
        let sink = EventSink::new(move |event| {
            let _ = sink_sender.send(WorkerEvent::Event(event));
        });
        let hook: SharedHook = Arc::new(Mutex::new(None));
        let thread_hook = hook.clone();
        self.cancel_requested.store(false, Ordering::SeqCst);
        let cancel_requested = self.cancel_requested.clone();

        std::thread::spawn(move || {
            for job in jobs {
                if cancel_requested.load(Ordering::SeqCst) {
                    break;
                }
                let packer = Arc::new(Packer::new(options.clone()));
                if let Ok(mut slot) = thread_hook.lock() {
                    let packer = packer.clone();
                    *slot = Some(Box::new(move || packer.cancel()));
                }
                let _ = packer.run(&job, sink.clone());
                if cancel_requested.load(Ordering::SeqCst) {
                    break;
                }
            }
            if let Ok(mut slot) = thread_hook.lock() {
                *slot = None;
            }
            let _ = sender.send(WorkerEvent::Done);
        });

        self.begin_run(receiver, hook, job_count, reset_statuses);
        context.request_repaint();
    }

    fn reload_installed(&mut self) {
        self.installed = installed::list(&self.paths, &self.settings, &restore::steam_libraries());
    }

    /// Archives games from the files Steam installed. Needs no account.
    fn start_backups(&mut self, games: Vec<InstalledGame>, context: &egui::Context) {
        if self.running || games.is_empty() {
            return;
        }
        let (sender, receiver) = mpsc::channel();
        let cancel = CancellationToken::new();
        let hook_token = cancel.clone();
        let hook: SharedHook = Arc::new(Mutex::new(Some(Box::new(move || hook_token.cancel()))));
        self.cancel_requested.store(false, Ordering::SeqCst);
        self.installed_status = games
            .iter()
            .map(|game| (game.appid.clone(), EntryStatus::Ready))
            .collect();
        let (settings, paths) = (self.settings.clone(), self.paths.clone());
        let depot_names = self.depot_names.clone();
        let count = games.len();
        std::thread::spawn(move || {
            for game in games {
                if cancel.is_cancelled() {
                    break;
                }
                let options = ImportOptions {
                    settings: settings.clone(),
                    paths: paths.clone(),
                    source: game.folder,
                    appid: game.appid.clone(),
                    branch: game.branch,
                    platform: None,
                    name: None,
                    fresh: true,
                    depotcaches: Vec::new(),
                    depot_names: depot_names.clone(),
                    cancel: cancel.clone(),
                };
                back_up(&options, &sender);
            }
            let _ = sender.send(WorkerEvent::Done);
        });
        self.begin_run(receiver, hook, count, false);
        context.request_repaint();
    }

    fn start_workshop(&mut self, context: &egui::Context) {
        let jobs = self.workshop_queue.jobs();
        self.start_workshop_jobs(jobs, context, true);
    }

    fn start_workshop_jobs(
        &mut self,
        jobs: Vec<WorkshopJob>,
        context: &egui::Context,
        reset_statuses: bool,
    ) {
        if self.running {
            return;
        }
        let job_count = jobs.len();
        if jobs.is_empty() {
            self.error = Some("The workshop queue is empty.".to_string());
            return;
        }
        let options = match self.pack_options() {
            Ok(options) => options,
            Err(error) => {
                self.error = Some(error);
                return;
            }
        };

        let (sender, receiver) = mpsc::channel();
        let sink_sender = sender.clone();
        let sink = EventSink::new(move |event| {
            let _ = sink_sender.send(WorkerEvent::Event(event));
        });
        let hook: SharedHook = Arc::new(Mutex::new(None));
        let thread_hook = hook.clone();
        self.cancel_requested.store(false, Ordering::SeqCst);
        let cancel_requested = self.cancel_requested.clone();

        std::thread::spawn(move || {
            for job in jobs {
                if cancel_requested.load(Ordering::SeqCst) {
                    break;
                }
                let packer = Arc::new(WorkshopPacker::new(options.clone()));
                if let Ok(mut slot) = thread_hook.lock() {
                    let packer = packer.clone();
                    *slot = Some(Box::new(move || packer.cancel()));
                }
                let _ = packer.run(&job, sink.clone());
                if cancel_requested.load(Ordering::SeqCst) {
                    break;
                }
            }
            if let Ok(mut slot) = thread_hook.lock() {
                *slot = None;
            }
            let _ = sender.send(WorkerEvent::Done);
        });

        self.begin_run(receiver, hook, job_count, reset_statuses);
        context.request_repaint();
    }

    fn begin_run(
        &mut self,
        receiver: Receiver<WorkerEvent>,
        hook: SharedHook,
        count: usize,
        reset_statuses: bool,
    ) {
        self.error = None;
        self.status_message = None;
        self.guard_retry = None;
        self.progress = 0.0;
        self.stage = "Starting".to_string();
        self.log.clear();
        self.activity_open = true;
        self.running = true;
        if reset_statuses {
            self.game_queue.reset_statuses();
            self.workshop_queue.reset_statuses();
        }
        self.receiver = Some(receiver);
        self.cancel_hook = Some(hook);
        self.push_log(
            LogLevel::Info,
            format!("Starting queue with {count} job(s)."),
        );
    }

    fn cancel(&mut self) {
        self.cancel_requested.store(true, Ordering::SeqCst);
        if let Some(hook) = &self.cancel_hook {
            if let Ok(slot) = hook.lock() {
                if let Some(cancel) = slot.as_ref() {
                    cancel();
                }
            }
        }
        self.stage = "Cancelling".to_string();
        self.push_log(
            LogLevel::Warning,
            "Cancellation requested; stopping the queue.",
        );
    }

    fn poll(&mut self) {
        let mut messages = Vec::new();
        if let Some(receiver) = &self.receiver {
            while let Ok(message) = receiver.try_recv() {
                messages.push(message);
            }
        }

        let mut done = false;
        for message in messages {
            match message {
                WorkerEvent::Event(event) => self.handle_event(event),
                WorkerEvent::Done => done = true,
            }
        }

        if done {
            self.running = false;
            self.receiver = None;
            self.cancel_hook = None;
            if self.cancel_requested.load(Ordering::SeqCst) {
                self.game_queue.cancel_unfinished();
                self.workshop_queue.cancel_unfinished();
                self.installed_status
                    .retain(|_, status| !matches!(status, EntryStatus::Ready));
                self.stage = "Cancelled".to_string();
                self.push_log(LogLevel::Warning, "Queue cancelled.");
            } else {
                self.stage = "Finished".to_string();
                self.progress = 1.0;
                self.push_log(LogLevel::Success, "Queue finished.");
            }
        }
    }

    fn handle_event(&mut self, event: PackEvent) {
        match event {
            PackEvent::Stage {
                job,
                stage,
                message,
            } => {
                self.stage = message.clone();
                self.progress = progress_for(stage);
                if let Some(appid) = job.strip_prefix(BACKUP_JOB) {
                    self.installed_status
                        .insert(appid.to_string(), EntryStatus::Running);
                }
                if matches!(stage, Stage::Preflight | Stage::Download) {
                    self.game_queue
                        .set_status(|entry| entry.encode() == job, EntryStatus::Running);
                    self.workshop_queue
                        .set_status(|entry| workshop_stem(entry) == job, EntryStatus::Running);
                }
                self.push_log(LogLevel::Step, format!("{} - {message}", stage.label()));
            }
            PackEvent::Progress {
                message, percent, ..
            } => {
                self.stage = message;
                if let Some(percent) = percent {
                    self.progress = percent;
                }
            }
            PackEvent::Log(line) => self.push_log(LogLevel::Info, line),
            PackEvent::Finished {
                job,
                status,
                outcome,
                output,
            } => {
                let entry_status = match status {
                    FinishStatus::Completed => EntryStatus::Done,
                    FinishStatus::Skipped => EntryStatus::Skipped,
                    FinishStatus::Cancelled => EntryStatus::Cancelled,
                    FinishStatus::Failed => EntryStatus::Failed(outcome.clone()),
                };
                let backed_up = job.strip_prefix(BACKUP_JOB).map(|appid| {
                    self.installed_status
                        .insert(appid.to_string(), entry_status.clone());
                    self.installed
                        .iter()
                        .find(|game| game.appid == appid)
                        .map_or_else(|| appid.to_string(), |game| game.name.clone())
                });
                self.game_queue
                    .set_status(|entry| entry.encode() == job, entry_status.clone());
                self.workshop_queue
                    .set_status(|entry| workshop_stem(entry) == job, entry_status);
                let level = match status {
                    FinishStatus::Completed => LogLevel::Success,
                    FinishStatus::Skipped => LogLevel::Warning,
                    FinishStatus::Cancelled => LogLevel::Warning,
                    FinishStatus::Failed => LogLevel::Error,
                };
                let game = self
                    .game_queue
                    .entries()
                    .iter()
                    .find(|entry| entry.job.encode() == job)
                    .map(|entry| entry.job.clone());
                let workshop = self
                    .workshop_queue
                    .entries()
                    .iter()
                    .find(|entry| workshop_stem(&entry.job) == job)
                    .map(|entry| entry.job.clone());
                let status_key = match status {
                    FinishStatus::Completed => "completed",
                    FinishStatus::Skipped => "skipped",
                    FinishStatus::Cancelled => "cancelled",
                    FinishStatus::Failed => "failed",
                };
                let guard_failure = status == FinishStatus::Failed
                    && outcome
                        .to_ascii_lowercase()
                        .contains("steam guard code required");
                self.record_history(
                    game.clone(),
                    workshop.clone(),
                    backed_up.clone(),
                    status_key,
                    &outcome,
                    output.clone(),
                );
                let text = match (status, output) {
                    (FinishStatus::Failed, _) => format!("Failed: {outcome}"),
                    (_, Some(path)) => format!("{} - {}", status.label(), path.display()),
                    (_, None) => format!("{} - {}", status.label(), outcome),
                };
                self.push_log(level, text);
                if matches!(status, FinishStatus::Completed | FinishStatus::Skipped) {
                    self.reload_library();
                    if backed_up.is_some() {
                        self.reload_installed();
                    }
                }
                if guard_failure && (game.is_some() || workshop.is_some()) {
                    self.guard_retry = Some(GuardRetry {
                        game: game.clone(),
                        workshop: workshop.clone(),
                    });
                } else if self.guard_retry.as_ref().is_some_and(|retry| {
                    retry
                        .game
                        .as_ref()
                        .is_some_and(|entry| entry.encode() == job)
                        || retry
                            .workshop
                            .as_ref()
                            .is_some_and(|entry| workshop_stem(entry) == job)
                }) {
                    self.guard_retry = None;
                }
                if status == FinishStatus::Failed {
                    self.error = Some(outcome);
                }
            }
        }
    }

    fn record_history(
        &mut self,
        game: Option<GameJob>,
        workshop: Option<WorkshopJob>,
        installed: Option<String>,
        status: &str,
        outcome: &str,
        output: Option<PathBuf>,
    ) {
        let mut entry = HistoryEntry::new(game, workshop, status, outcome, output);
        entry.installed = installed;
        entry.log = self
            .log
            .iter()
            .rev()
            .take(80)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .map(|line| format!("[{}] {}", line.level.tag(), line.text))
            .collect();
        self.history.insert(0, entry);
        self.history.truncate(200);
        if let Err(error) = save_history(&self.history_path, &self.history) {
            self.push_log(LogLevel::Warning, format!("History save: {error}"));
        }
    }

    /// Settings with the edits that are not saved yet.
    fn edited_settings(&self) -> Settings {
        let kind = self.downloader_kind;
        let custom = self.custom_options_text.trim();
        Settings {
            output_dir: path_or_none(&self.output_dir_text),
            work_dir: path_or_none(&self.work_dir_text),
            steamcmd_path: path_or_none(&self.steamcmd_text),
            depotdownloader_path: path_or_none(&self.depotdownloader_text),
            sevenzip_path: path_or_none(&self.sevenzip_text),
            rar_path: path_or_none(&self.rar_text),
            xdelta_path: path_or_none(&self.xdelta_text),
            template: path_or_none(&self.template_text),
            custom_compress_options: (!custom.is_empty()).then(|| custom.to_string()),
            // A QR sign-in decides by itself; it is not a preference.
            downloader: if self.login.uses_qr()
                || kind == self.saved_settings.downloader.unwrap_or_default()
            {
                self.saved_settings.downloader
            } else {
                Some(kind)
            },
            ..self.settings.clone()
        }
    }

    fn has_unsaved_settings(&self) -> bool {
        self.edited_settings() != self.saved_settings
    }

    fn store_settings(&mut self) -> std::io::Result<()> {
        self.settings.save(&self.paths)?;
        self.saved_settings = self.settings.clone();
        Ok(())
    }

    /// Saves a choice made outside the Settings page, and nothing else.
    fn store_choice(&mut self, change: impl FnOnce(&mut Settings)) {
        change(&mut self.saved_settings);
        if let Err(error) = self.saved_settings.save(&self.paths) {
            self.error = Some(format!("Settings: {error}"));
        }
    }

    fn save_settings(&mut self) {
        let edited = self.edited_settings();
        for (name, folder) in [
            ("Output directory", &edited.output_dir),
            ("Work directory", &edited.work_dir),
        ] {
            let Some(folder) = folder else { continue };
            let problem = if folder.is_absolute() {
                std::fs::create_dir_all(folder)
                    .err()
                    .map(|error| error.to_string())
            } else {
                Some("give the full path".to_string())
            };
            if let Some(problem) = problem {
                self.error = Some(format!("{name} {}: {problem}", folder.display()));
                return;
            }
        }
        self.settings = edited;
        self.settings.ensure_key();
        self.paths.work_dir.clone_from(&self.default_work_dir);
        self.settings.apply(&mut self.paths);
        match self.store_settings() {
            Ok(()) => self.status_message = Some("Settings saved.".to_string()),
            Err(error) => self.error = Some(format!("Settings: {error}")),
        }
        self.reload_library();
    }

    fn discard_settings(&mut self) {
        let saved = self.saved_settings.clone();
        self.output_dir_text = path_text(saved.output_dir.as_ref());
        self.work_dir_text = path_text(saved.work_dir.as_ref());
        self.steamcmd_text = path_text(saved.steamcmd_path.as_ref());
        self.depotdownloader_text = path_text(saved.depotdownloader_path.as_ref());
        self.sevenzip_text = path_text(saved.sevenzip_path.as_ref());
        self.rar_text = path_text(saved.rar_path.as_ref());
        self.xdelta_text = path_text(saved.xdelta_path.as_ref());
        self.template_text = path_text(saved.template.as_ref());
        self.custom_options_text = saved.custom_compress_options.clone().unwrap_or_default();
        if !self.login.uses_qr() {
            self.downloader_kind = saved.downloader.unwrap_or_default();
        }
        self.settings = saved;
    }

    fn pick_folder(&mut self, setting: FolderSetting) {
        if self.folder_pick.is_some() {
            return;
        }
        let current = match setting {
            FolderSetting::Output => {
                path_or_none(&self.output_dir_text).unwrap_or_else(|| self.output_dir())
            }
            FolderSetting::Work => {
                path_or_none(&self.work_dir_text).unwrap_or_else(|| self.default_work_dir.clone())
            }
        };
        let (sender, receiver) = mpsc::channel();
        let pick = move || {
            let dialog = rfd::FileDialog::new().set_directory(current);
            let _ = sender.send(dialog.pick_folder());
        };
        // macOS only shows dialogs from the main thread. Elsewhere, waiting
        // there would freeze the window.
        if cfg!(target_os = "macos") {
            pick();
        } else {
            std::thread::spawn(pick);
        }
        self.folder_pick = Some((setting, receiver));
    }

    fn poll_folder_pick(&mut self) {
        let Some((setting, receiver)) = &self.folder_pick else {
            return;
        };
        let picked = match receiver.try_recv() {
            Ok(picked) => picked,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => None,
        };
        if let Some(folder) = picked {
            let text = folder.to_string_lossy().into_owned();
            match setting {
                FolderSetting::Output => self.output_dir_text = text,
                FolderSetting::Work => self.work_dir_text = text,
            }
        }
        self.folder_pick = None;
    }

    fn save_login(&mut self) {
        let username = self.login.username.trim().to_string();
        if username.is_empty() {
            self.error = Some("Username is empty.".to_string());
            return;
        }
        self.settings.ensure_key();
        if let Err(error) = self.store_settings() {
            self.error = Some(format!("Settings: {error}"));
            return;
        }
        if username.eq_ignore_ascii_case("anonymous") {
            let _ = CredentialStore::new(&self.paths).clear();
            self.login.password.clear();
            self.login.steam_guard_code.clear();
            self.status_message = Some("Anonymous mode: credentials removed.".to_string());
            return;
        }
        let credentials = SavedCredentials {
            username,
            password: if self.login.password.is_empty() {
                None
            } else {
                Some(self.login.password.clone())
            },
            qr_session: self.login.uses_qr(),
        };
        match CredentialStore::new(&self.paths).save(&credentials, &self.settings.key) {
            Ok(()) => self.status_message = Some("Credentials saved.".to_string()),
            Err(error) => self.error = Some(error),
        }
    }

    fn start_qr_login(&mut self) {
        let (sender, receiver) = mpsc::channel();
        let cancel = CancellationToken::new();
        let (settings, paths, token) = (self.settings.clone(), self.paths.clone(), cancel.clone());
        std::thread::spawn(move || {
            let codes = sender.clone();
            let result = qr_login::sign_in(&settings, &paths, &token, move |code| {
                let _ = codes.send(QrMessage::Code(code));
            });
            let _ = sender.send(QrMessage::Finished(
                result.map_err(|error| error.to_string()),
            ));
        });
        self.error = None;
        self.status_message = None;
        self.qr_login = Some(QrLogin {
            receiver,
            cancel,
            code: None,
        });
    }

    fn poll_qr_login(&mut self) {
        let Some(login) = &mut self.qr_login else {
            return;
        };
        let mut finished = None;
        while let Ok(message) = login.receiver.try_recv() {
            match message {
                QrMessage::Code(code) => login.code = Some(code),
                QrMessage::Finished(result) => finished = Some(result),
            }
        }
        match finished {
            None => {}
            Some(Ok(account)) => {
                self.qr_login = None;
                self.login.username = account.clone();
                self.login.password.clear();
                self.login.steam_guard_code.clear();
                self.login.qr_account = Some(account.clone());
                self.downloader_kind = DownloaderKind::DepotDownloader;
                self.save_login();
                if self.error.is_none() {
                    self.status_message = Some(format!(
                        "Signed in as {account}. Downloads will use DepotDownloader."
                    ));
                }
            }
            Some(Err(error)) => {
                self.qr_login = None;
                self.error = Some(error);
            }
        }
    }

    fn delete_login(&mut self) {
        match CredentialStore::new(&self.paths).clear() {
            Ok(()) => {
                self.login.username.clear();
                self.login.password.clear();
                self.login.steam_guard_code.clear();
                self.login.qr_account = None;
                self.status_message = Some("Credentials removed.".to_string());
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn sync_depots(&mut self) {
        let mut names = self.depot_names.clone();
        match names.sync() {
            Ok(added) => match names.save(self.paths.depots_file()) {
                Ok(()) => {
                    let count = names.len();
                    self.depot_names = names;
                    self.depot_notice =
                        Some(format!("{count} depot names synchronized ({added} new)."));
                }
                Err(error) => self.depot_notice = Some(format!("Write failed: {error}")),
            },
            Err(error) => self.depot_notice = Some(error),
        }
    }

    fn persist_queues(&mut self) {
        if let Err(error) =
            steam_press_core::queue::save_game_queue(&self.queue_io_path, &self.game_queue.jobs())
        {
            self.error = Some(format!("Queue save: {error}"));
        }
        if let Err(error) = steam_press_core::queue::save_workshop_queue(
            &self.workshop_io_path,
            &self.workshop_queue.jobs(),
        ) {
            self.error = Some(format!("Queue save: {error}"));
        }
    }

    fn import_games(&mut self) {
        match steam_press_core::queue::load_game_queue(&self.queue_io_path) {
            Ok(load) => {
                let mut added = 0;
                for job in load.jobs {
                    if self.game_queue.push(job) {
                        added += 1;
                    }
                }
                self.status_message = Some(format!("{added} job(s) imported."));
                for warning in load.warnings {
                    self.push_log(LogLevel::Warning, format!("warning: {warning}"));
                }
                self.persist_queues();
            }
            Err(error) => self.error = Some(error),
        }
    }

    fn export_games(&mut self) {
        let jobs = self.game_queue.jobs();
        match steam_press_core::queue::save_game_queue(&self.queue_io_path, &jobs) {
            Ok(()) => self.status_message = Some("Queue exported.".to_string()),
            Err(error) => self.error = Some(error),
        }
    }

    fn import_workshop(&mut self) {
        match steam_press_core::queue::load_workshop_queue(&self.workshop_io_path) {
            Ok(load) => {
                let mut added = 0;
                for job in load.jobs {
                    if self.workshop_queue.push(job) {
                        added += 1;
                    }
                }
                self.status_message = Some(format!("{added} item(s) imported."));
                self.persist_queues();
            }
            Err(error) => self.error = Some(error),
        }
    }

    fn export_workshop(&mut self) {
        let jobs = self.workshop_queue.jobs();
        match steam_press_core::queue::save_workshop_queue(&self.workshop_io_path, &jobs) {
            Ok(()) => self.status_message = Some("Queue exported.".to_string()),
            Err(error) => self.error = Some(error),
        }
    }

    fn apply_action(&mut self, action: UiAction, context: &egui::Context) {
        match action {
            UiAction::StartGames => self.start_games(context),
            UiAction::StartWorkshop => self.start_workshop(context),
            UiAction::Cancel => self.cancel(),
            UiAction::SaveSettings => self.save_settings(),
            UiAction::SaveLogin => self.save_login(),
            UiAction::DeleteLogin => self.delete_login(),
            UiAction::StartQrLogin => self.start_qr_login(),
            UiAction::CancelQrLogin => self.qr_login = None,
            UiAction::SyncDepots => self.sync_depots(),
            UiAction::ImportGames => self.import_games(),
            UiAction::ExportGames => self.export_games(),
            UiAction::ImportWorkshop => self.import_workshop(),
            UiAction::ExportWorkshop => self.export_workshop(),
        }
    }

    fn apply_style(&self, context: &egui::Context, palette: &Palette) {
        let mut style = (*context.style()).clone();
        style.spacing.item_spacing = egui::vec2(10.0, 9.0);
        style.spacing.button_padding = egui::vec2(12.0, 7.0);
        style.spacing.interact_size.y = 28.0;
        style.visuals = if palette.dark {
            egui::Visuals::dark()
        } else {
            egui::Visuals::light()
        };
        let visuals = &mut style.visuals;
        visuals.panel_fill = palette.bg;
        visuals.window_fill = palette.panel;
        visuals.extreme_bg_color = palette.input;
        visuals.faint_bg_color = palette.card;
        visuals.override_text_color = Some(palette.text);
        visuals.hyperlink_color = palette.accent;
        visuals.window_stroke = egui::Stroke::new(1.0_f32, palette.border);
        visuals.selection.bg_fill = palette.hover;
        visuals.selection.stroke = egui::Stroke::new(1.0_f32, palette.accent);
        visuals.widgets.noninteractive.bg_fill = palette.panel;
        visuals.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0_f32, palette.border);
        visuals.widgets.inactive.bg_fill = palette.input;
        visuals.widgets.inactive.weak_bg_fill = palette.input;
        visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0_f32, palette.border);
        visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.0_f32, palette.text);
        visuals.widgets.hovered.bg_fill = palette.hover;
        visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.0_f32, palette.accent);
        visuals.widgets.active.bg_fill = palette.card;
        visuals.widgets.active.bg_stroke = egui::Stroke::new(1.0_f32, palette.accent);
        for widget in [
            &mut visuals.widgets.noninteractive,
            &mut visuals.widgets.inactive,
            &mut visuals.widgets.hovered,
            &mut visuals.widgets.active,
            &mut visuals.widgets.open,
        ] {
            widget.corner_radius = egui::CornerRadius::same(8);
        }
        context.set_style(style);
    }

    fn sidebar(&mut self, context: &egui::Context, palette: &Palette) {
        egui::SidePanel::left("sidebar")
            .exact_width(236.0)
            .resizable(false)
            .frame(
                egui::Frame::new()
                    .fill(palette.panel)
                    .inner_margin(egui::Margin::symmetric(16, 20)),
            )
            .show(context, |ui| {
                ui.horizontal(|ui| {
                    let (rect, _) =
                        ui.allocate_exact_size(egui::vec2(34.0, 34.0), egui::Sense::hover());
                    ui.painter()
                        .rect_filled(rect, egui::CornerRadius::same(9), palette.accent);
                    ui.painter().text(
                        rect.center(),
                        egui::Align2::CENTER_CENTER,
                        icons::PACKAGE,
                        egui::FontId::proportional(16.0),
                        palette.accent_text,
                    );
                    ui.add_space(6.0);
                    ui.vertical(|ui| {
                        ui.label(
                            egui::RichText::new("Steam Press")
                                .size(16.0)
                                .strong()
                                .color(palette.text),
                        );
                        ui.label(
                            egui::RichText::new("Release builder")
                                .size(10.5)
                                .color(palette.muted),
                        );
                    });
                });

                ui.add_space(26.0);
                ui.label(
                    egui::RichText::new("WORKSPACE")
                        .size(9.5)
                        .strong()
                        .color(palette.muted),
                );
                ui.add_space(6.0);

                let updates = self
                    .library
                    .iter()
                    .filter(|game| game.is_outdated())
                    .count();
                let library_hint = match updates {
                    0 => "Archived games".to_string(),
                    1 => "1 update available".to_string(),
                    count => format!("{count} updates available"),
                };
                let items = [
                    (
                        Tab::Library,
                        icons::LIBRARY,
                        "Library",
                        library_hint.as_str(),
                    ),
                    (
                        Tab::Installed,
                        icons::DRIVE,
                        "Installed games",
                        "Back up from Steam",
                    ),
                    (
                        Tab::Pack,
                        icons::PACKAGE,
                        "Pack games",
                        "Games and branches",
                    ),
                    (
                        Tab::Workshop,
                        icons::WORKSHOP,
                        "Workshop",
                        "Community items",
                    ),
                    (Tab::History, icons::CLOCK, "History", "Finished jobs"),
                    (Tab::Depots, icons::DEPOTS, "Depots", "Steam metadata"),
                    (
                        Tab::Settings,
                        icons::SETTINGS,
                        "Settings",
                        if self.has_unsaved_settings() {
                            "Unsaved changes"
                        } else {
                            "Tools and paths"
                        },
                    ),
                ];
                for (tab, icon, label, hint) in items {
                    if nav_item(ui, palette, icon, label, hint, self.tab == tab).clicked() {
                        self.tab = tab;
                        if tab == Tab::Library {
                            // Archives may have been moved or deleted meanwhile.
                            self.reload_library();
                        }
                        if tab == Tab::Installed {
                            self.reload_installed();
                        }
                    }
                    ui.add_space(3.0);
                }

                ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                    ui.label(
                        egui::RichText::new(format!("v{}", env!("CARGO_PKG_VERSION")))
                            .size(10.0)
                            .color(palette.muted),
                    );
                    ui.add_space(8.0);
                    egui::Frame::new()
                        .fill(palette.card)
                        .stroke(egui::Stroke::new(1.0_f32, palette.border))
                        .corner_radius(egui::CornerRadius::same(11))
                        .inner_margin(egui::Margin::same(12))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(
                                egui::RichText::new("ENGINE")
                                    .size(9.0)
                                    .strong()
                                    .color(palette.muted),
                            );
                            ui.label(
                                egui::RichText::new(self.downloader_kind.label())
                                    .size(12.5)
                                    .color(palette.text),
                            );
                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                if small_labeled_button(
                                    ui,
                                    palette,
                                    if self.settings.dark_mode {
                                        icons::SUN
                                    } else {
                                        icons::MOON
                                    },
                                    if self.settings.dark_mode {
                                        "Light theme"
                                    } else {
                                        "Dark theme"
                                    },
                                )
                                .clicked()
                                {
                                    self.settings.dark_mode = !self.settings.dark_mode;
                                    let dark = self.settings.dark_mode;
                                    self.store_choice(|settings| settings.dark_mode = dark);
                                }
                            });
                            if let Some(update) =
                                self.update.available.clone().filter(|_| !self.running)
                            {
                                ui.add_space(4.0);
                                if small_labeled_button(
                                    ui,
                                    palette,
                                    icons::DOWNLOAD,
                                    &format!("Install v{}", update.version),
                                )
                                .clicked()
                                {
                                    self.start_update_install(ui.ctx());
                                }
                            }
                        });
                });
            });
    }

    fn feedback(&mut self, ui: &mut egui::Ui, palette: &Palette) {
        let message = self
            .error
            .clone()
            .map(|text| (text, palette.danger, icons::ALERT))
            .or_else(|| {
                self.status_message
                    .clone()
                    .map(|text| (text, palette.success, icons::CHECK))
            });
        let Some((text, color, glyph)) = message else {
            return;
        };
        let mut dismiss = false;
        let mut retry_clicked = false;
        let show_retry = self.guard_retry.is_some();
        let can_retry = !self.running;
        let mut code = self.login.steam_guard_code.clone();
        egui::Frame::new()
            .fill(palette.soft(color, 24))
            .stroke(egui::Stroke::new(1.0_f32, palette.soft(color, 90)))
            .corner_radius(egui::CornerRadius::same(9))
            .inner_margin(egui::Margin::symmetric(12, 8))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(icon_text(glyph, 13.0, color));
                    ui.label(egui::RichText::new(text).size(12.0).color(color));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if small_labeled_button(ui, palette, icons::X, "Dismiss").clicked() {
                            dismiss = true;
                        }
                    });
                });
                if show_retry {
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new("Steam Guard code")
                                .size(11.0)
                                .color(palette.text),
                        );
                        ui.add(
                            egui::TextEdit::singleline(&mut code)
                                .hint_text("email or authenticator code")
                                .desired_width(180.0),
                        );
                        if primary_button(ui, palette, icons::REFRESH, "Retry", can_retry).clicked()
                        {
                            retry_clicked = true;
                        }
                    });
                }
            });
        self.login.steam_guard_code = code;
        if dismiss {
            self.error = None;
            self.status_message = None;
            self.guard_retry = None;
        }
        if retry_clicked {
            if let Some(retry) = self.guard_retry.take() {
                self.error = None;
                if let Some(job) = retry.game {
                    self.start_game_jobs(vec![job], ui.ctx(), false);
                } else if let Some(job) = retry.workshop {
                    self.start_workshop_jobs(vec![job], ui.ctx(), false);
                }
            }
        }
        ui.add_space(14.0);
    }

    fn activity_panel(&mut self, context: &egui::Context, palette: &Palette) {
        egui::TopBottomPanel::bottom("activity")
            .resizable(false)
            .frame(
                egui::Frame::new()
                    .fill(palette.panel)
                    .stroke(egui::Stroke::new(1.0_f32, palette.border))
                    .inner_margin(egui::Margin::symmetric(24, 9)),
            )
            .show(context, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new("Activity")
                            .size(12.5)
                            .strong()
                            .color(palette.text),
                    );
                    let status_color = if self.running {
                        palette.accent
                    } else {
                        palette.muted
                    };
                    ui.label(icon_text(
                        if self.running {
                            icons::LOADER
                        } else {
                            icons::CLOCK
                        },
                        10.5,
                        status_color,
                    ));
                    ui.label(
                        egui::RichText::new(if self.running { "Live" } else { "Idle" })
                            .size(10.5)
                            .color(status_color),
                    );
                    ui.label(
                        egui::RichText::new(&self.stage)
                            .size(10.5)
                            .color(palette.muted),
                    );
                    ui.with_layout(
                        egui::Layout::right_to_left(egui::Align::Center),
                        |ui| {
                            if small_labeled_button(
                                ui,
                                palette,
                                if self.activity_open {
                                    icons::CHEVRON_DOWN
                                } else {
                                    icons::CHEVRON_UP
                                },
                                if self.activity_open { "Hide" } else { "Show" },
                            )
                            .clicked()
                            {
                                self.activity_open = !self.activity_open;
                            }
                            if self.activity_open
                                && small_labeled_button(ui, palette, icons::TRASH, "Clear")
                                    .clicked()
                            {
                                self.log.clear();
                            }
                            if small_labeled_button(ui, palette, icons::FOLDER, "Open output")
                                .clicked()
                            {
                                let output = self.output_dir();
                                let _ = std::fs::create_dir_all(&output);
                                let _ = tooling::open_folder(&output);
                            }
                            if self.running {
                                if small_labeled_button(ui, palette, icons::STOP, "Cancel")
                                    .clicked()
                                {
                                    self.cancel();
                                }
                                ui.spinner();
                            }
                        },
                    );
                });

                if self.activity_open {
                    ui.add_space(5.0);
                    ui.add(
                        egui::ProgressBar::new(self.progress)
                            .fill(palette.accent)
                            .desired_width(f32::INFINITY),
                    );
                    ui.add_space(4.0);
                    if self.log.is_empty() {
                        ui.label(
                            egui::RichText::new(
                                "No activity yet. Start a queue to stream download and archive output here.",
                            )
                            .size(11.0)
                            .color(palette.muted),
                        );
                    }
                    egui::ScrollArea::vertical()
                        .stick_to_bottom(true)
                        .max_height(168.0)
                        .show_rows(ui, 18.0, self.log.len(), |ui, range| {
                            for entry in &self.log[range] {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        egui::RichText::new(entry.level.tag())
                                            .monospace()
                                            .size(9.0)
                                            .color(palette.level_color(entry.level)),
                                    );
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(&entry.text)
                                                .monospace()
                                                .size(11.0)
                                                .color(palette.text),
                                        )
                                        .truncate(),
                                    );
                                });
                            }
                        });
                }
            });
    }

    fn library_page(&mut self, ui: &mut egui::Ui, palette: &Palette) -> Option<UiAction> {
        let mut check = None;
        let mut updates = Vec::new();
        let mut ignore = None;
        let mut verify = None;
        let mut restore = None;
        let mut delta_chain = None;
        let verifying = self.archive_check.as_ref().map(|check| check.left);
        let checking = self.library_check.as_ref().map(|check| check.progress);
        let outdated: Vec<GameJob> = self
            .library
            .iter()
            .flat_map(LibraryGame::update_jobs)
            .collect();

        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label(page_title(palette, "Library"));
                ui.label(
                    egui::RichText::new("Games you archived, compared with Steam.")
                        .size(12.5)
                        .color(palette.muted),
                );
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if !outdated.is_empty()
                    && primary_button(ui, palette, icons::DOWNLOAD, "Queue all updates", true)
                        .clicked()
                {
                    updates.clone_from(&outdated);
                }
                if let Some((done, total)) = checking {
                    ui.label(
                        egui::RichText::new(format!("Checking {done} of {total}"))
                            .size(11.0)
                            .color(palette.muted),
                    );
                    ui.spinner();
                } else if !self.library.is_empty()
                    && secondary_button(ui, palette, icons::REFRESH, "Check now").clicked()
                {
                    check = Some(self.library.iter().map(LibraryGame::key).collect());
                }
                let due: Vec<ArchiveKey> = self
                    .library
                    .iter()
                    .flat_map(|game| &game.systems)
                    .filter(|system| system.verification_due)
                    .map(|system| (system.directory.clone(), system.archive.clone()))
                    .collect();
                if verifying.is_none()
                    && !due.is_empty()
                    && secondary_button(
                        ui,
                        palette,
                        icons::CHECK,
                        &format!("Verify old archives ({})", due.len()),
                    )
                    .on_hover_text("Those neither packed nor verified in the last 90 days")
                    .clicked()
                {
                    verify = Some(due);
                }
                if let Some(left) = verifying {
                    if secondary_button(ui, palette, icons::X, "Stop verifying").clicked() {
                        if let Some(check) = &self.archive_check {
                            check.cancel.cancel();
                        }
                    }
                    ui.label(
                        egui::RichText::new(format!("Verifying, {left} left"))
                            .size(11.0)
                            .color(palette.muted),
                    );
                    ui.spinner();
                }
            });
        });
        ui.add_space(12.0);
        ui.horizontal(|ui| {
            ui.label(icon_text(icons::SEARCH, 12.0, palette.muted));
            ui.add(
                egui::TextEdit::singleline(&mut self.library_filter)
                    .hint_text("Filter by name or App ID")
                    .desired_width(240.0),
            );
            ui.add_space(10.0);
            if ui
                .checkbox(&mut self.settings.check_library, "Check once a day")
                .on_hover_text("While Steam Press is open")
                .changed()
            {
                let check = self.settings.check_library;
                self.store_choice(|settings| settings.check_library = check);
            }
        });
        let other_password = self
            .archive_errors
            .values()
            .any(|error| error == check::WRONG_PASSWORD);
        if other_password || self.library.iter().any(LibraryGame::has_script_archive) {
            ui.horizontal(|ui| {
                ui.label(field_label(palette, "Password to verify archives"));
                ui.add(
                    egui::TextEdit::singleline(&mut self.archive_password)
                        .password(true)
                        .hint_text("if it is not the one in Settings")
                        .desired_width(240.0),
                );
            });
        }
        ui.add_space(12.0);

        let filter = self.library_filter.trim().to_lowercase();
        let mut shown = 0;
        for game in &self.library {
            if !game.name.to_lowercase().contains(&filter) && !game.appid.contains(&filter) {
                continue;
            }
            shown += 1;
            card(ui, palette, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(&game.name)
                            .size(14.0)
                            .strong()
                            .color(palette.text),
                    );
                    badge(ui, palette, &game.appid);
                    if !game.branch.eq_ignore_ascii_case("public") {
                        badge(ui, palette, &game.branch);
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if game.is_outdated()
                            && primary_button(ui, palette, icons::DOWNLOAD, "Queue update", true)
                                .clicked()
                        {
                            updates = game.update_jobs();
                        }
                        if game.is_outdated()
                            && secondary_button(ui, palette, icons::BAN, "Ignore this update")
                                .on_hover_text("Hide it until Steam has a newer build")
                                .clicked()
                        {
                            ignore = Some((game.key(), game.latest_build.clone()));
                        }
                        if game.has_ignored_update()
                            && secondary_button(ui, palette, icons::REFRESH, "Stop ignoring")
                                .clicked()
                        {
                            ignore = Some((game.key(), None));
                        }
                        if self.restore.is_none()
                            && secondary_button(ui, palette, icons::UPLOAD, "Restore")
                                .on_hover_text("Put the game back into a Steam library")
                                .clicked()
                        {
                            restore = Some(RestoreDialog::new(game, &self.paths));
                        }
                        if self.delta_chain.is_none()
                            && (game.older_archives > 0
                                || game.systems.iter().any(|s| s.delta_chain_len > 0))
                            && secondary_button(ui, palette, icons::PACKAGE, "XDelta")
                                .on_hover_text(
                                    "Convert multiple builds into a sequential XDelta3 patch chain",
                                )
                                .clicked()
                        {
                            delta_chain = Some(DeltaChainDialog::new(game, &self.paths));
                        }
                        if verifying.is_none()
                            && secondary_button(ui, palette, icons::CHECK, "Verify")
                                .on_hover_text(
                                    "Unpack the archives aside and compare every file with Steam's manifests",
                                )
                                .clicked()
                        {
                            verify = Some(
                                game.systems
                                    .iter()
                                    .map(|system| (system.directory.clone(), system.archive.clone()))
                                    .collect(),
                            );
                        }
                        if let Some(system) = game.systems.first() {
                            if secondary_button(ui, palette, icons::FOLDER, "Open").clicked() {
                                let _ = tooling::open_folder(&system.directory);
                            }
                        }
                    });
                });
                ui.add_space(4.0);
                let mut details = vec![match game.checked_at {
                    Some(checked_at) => format!("Checked {}", local_time(checked_at)),
                    None => "Not checked yet".to_string(),
                }];
                if let Some(build) = &game.latest_build {
                    details.push(format!("latest build {build}"));
                }
                if game.older_archives > 0 {
                    details.push(format!("{} older archives on disk", game.older_archives));
                }
                ui.label(
                    egui::RichText::new(details.join(" - "))
                        .size(10.5)
                        .color(palette.muted),
                );
                if let Some(error) = &game.error {
                    ui.label(
                        egui::RichText::new(format!("Last check failed: {error}"))
                            .size(10.5)
                            .color(palette.danger),
                    );
                }
                ui.add_space(8.0);
                egui::Grid::new(("library", &game.appid, &game.branch))
                    .num_columns(6)
                    .spacing([26.0, 6.0])
                    .show(ui, |ui| {
                        for system in &game.systems {
                            let color = match system.status {
                                ArchiveStatus::NotChecked
                                | ArchiveStatus::Ignored
                                | ArchiveStatus::Unknown => palette.muted,
                                ArchiveStatus::Current | ArchiveStatus::SameFiles => {
                                    palette.success
                                }
                                ArchiveStatus::Outdated | ArchiveStatus::DlcOutdated => {
                                    palette.warning
                                }
                            };
                            let cell = |text: String, color| {
                                egui::RichText::new(text).size(11.5).color(color)
                            };
                            ui.label(cell(system.platform.label().to_string(), palette.text));
                            let build = if system.build_id.is_empty() {
                                "Build unknown".to_string()
                            } else {
                                format!("Build {}", system.build_id)
                            };
                            ui.label(cell(build, palette.muted));
                            ui.label(cell(file_size(system.size), palette.muted));
                            let status = ui.label(cell(system.status.label().to_string(), color));
                            if system.status == ArchiveStatus::DlcOutdated {
                                status.on_hover_text(
                                    "The game itself did not change, so a new archive would have the same name. \
                                     Move or delete this one, then pack the game again.",
                                );
                            }
                            let key = (system.directory.clone(), system.archive.clone());
                            let known = system.verification.as_ref();
                            let date = known.map_or(String::new(), |known| {
                                local_time(known.verified_at)
                            });
                            let failure = self
                                .archive_errors
                                .get(&key)
                                .or(known.and_then(|known| known.result.as_ref().err()));
                            if let Some(error) = failure {
                                let first = error.lines().next().unwrap_or_default();
                                ui.label(cell(format!("Not verified: {first}"), palette.danger))
                                    .on_hover_text(format!("{error}\n{date}"));
                            } else if let Some(Ok(files)) = known.map(|known| &known.result) {
                                ui.label(cell(format!("Verified {date}"), palette.success))
                                    .on_hover_text(format!("{files} files match Steam's manifests"));
                            } else {
                                ui.label("");
                            }
                            let mut origin_parts = Vec::new();
                            if system.delta_chain_len > 0 {
                                let hops = if system.delta_chain_len == 1 {
                                    "1 patch".to_string()
                                } else {
                                    format!("{} patches", system.delta_chain_len)
                                };
                                match &system.base_build_id {
                                    Some(base) => {
                                        origin_parts.push(format!("xdelta ({hops} from {base})"))
                                    }
                                    None => origin_parts.push(format!("xdelta ({hops})")),
                                }
                            }
                            if system.from_script {
                                origin_parts.push("steam-clean-backup.sh".to_string());
                            }
                            ui.label(cell(origin_parts.join(" · "), palette.muted));
                            ui.end_row();
                        }
                    });
            });
            ui.add_space(8.0);
        }
        if shown == 0 {
            card(ui, palette, |ui| {
                if self.library.is_empty() {
                    empty_state(
                        ui,
                        palette,
                        "No archived games yet",
                        "Games appear here once they are packed.",
                    );
                } else {
                    empty_state(ui, palette, "No match", "No archived game has this name.");
                }
            });
        }

        if let Some(games) = check {
            self.start_library_check(games, true);
        }
        if !updates.is_empty() {
            self.queue_updates(updates);
        }
        if let Some((game, build)) = ignore {
            self.ignore_build(&game, build.as_deref());
        }
        if let Some(archives) = verify {
            self.start_archive_check(archives);
        }
        if restore.is_some() {
            self.restore = restore;
        }
        if delta_chain.is_some() {
            self.delta_chain = delta_chain;
        }
        None
    }

    fn installed_page(
        &mut self,
        ui: &mut egui::Ui,
        palette: &Palette,
        context: &egui::Context,
    ) -> Option<UiAction> {
        let mut start = Vec::new();
        let mut refresh = false;
        let waiting: Vec<InstalledGame> = self
            .installed
            .iter()
            .filter(|game| game.archive.needs_backup() && game.blocked.is_none())
            .cloned()
            .collect();
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label(page_title(palette, "Installed games"));
                ui.label(
                    egui::RichText::new(
                        "Archive what Steam installed, without downloading it again.",
                    )
                    .size(12.5)
                    .color(palette.muted),
                );
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                // Cancelling stays in the activity panel: here, a second click could
                // land on this button once the job has stopped.
                if !self.running && !waiting.is_empty() {
                    let size = waiting.iter().map(|game| game.size).sum();
                    let label = format!("Back up all ({})", waiting.len());
                    if primary_button(ui, palette, icons::SAVE, &label, true)
                        .on_hover_text(format!(
                            "Every build without an archive: {} before compression",
                            file_size(size)
                        ))
                        .clicked()
                    {
                        start.clone_from(&waiting);
                    }
                }
                if secondary_button(ui, palette, icons::REFRESH, "Refresh").clicked() {
                    refresh = true;
                }
            });
        });
        ui.add_space(12.0);
        ui.horizontal(|ui| {
            ui.label(icon_text(icons::SEARCH, 12.0, palette.muted));
            ui.add(
                egui::TextEdit::singleline(&mut self.installed_filter)
                    .hint_text("Filter by name or App ID")
                    .desired_width(240.0),
            );
        });
        ui.add_space(12.0);

        let filter = self.installed_filter.trim().to_lowercase();
        let mut shown = 0;
        for game in &self.installed {
            if !game.name.to_lowercase().contains(&filter) && !game.appid.contains(&filter) {
                continue;
            }
            shown += 1;
            let status = self.installed_status.get(&game.appid);
            card(ui, palette, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(&game.name)
                            .size(14.0)
                            .strong()
                            .color(palette.text),
                    );
                    badge(ui, palette, &game.appid);
                    if !game.branch.eq_ignore_ascii_case("public") {
                        badge(ui, palette, &game.branch);
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let busy =
                            matches!(status, Some(EntryStatus::Running | EntryStatus::Ready))
                                && self.running;
                        if busy {
                            ui.label(
                                egui::RichText::new(if status == Some(&EntryStatus::Running) {
                                    "Backing up"
                                } else {
                                    "Waiting"
                                })
                                .size(11.5)
                                .color(palette.accent),
                            );
                        } else if game.archive != ArchiveState::Archived
                            && game.blocked.is_none()
                            && !self.running
                        {
                            let clicked = if game.archive.needs_backup() {
                                primary_button(ui, palette, icons::SAVE, "Back up", true)
                            } else {
                                secondary_button(ui, palette, icons::SAVE, "Back up")
                            }
                            .clicked();
                            if clicked {
                                start = vec![game.clone()];
                            }
                        }
                        if secondary_button(ui, palette, icons::FOLDER, "Open").clicked() {
                            let _ = tooling::open_folder(&game.folder);
                        }
                    });
                });
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let cell =
                        |text: String, color| egui::RichText::new(text).size(11.5).color(color);
                    ui.label(cell(format!("Build {}", game.build_id), palette.muted));
                    ui.label(cell(file_size(game.size), palette.muted));
                    let color = match game.archive {
                        ArchiveState::Archived => palette.success,
                        ArchiveState::Missing | ArchiveState::Older(_) => palette.warning,
                        ArchiveState::OtherFiles | ArchiveState::Newer(_) => palette.muted,
                    };
                    ui.label(cell(game.archive.describe(), color));
                    if game.update_pending {
                        ui.label(cell("Update pending in Steam".to_string(), palette.muted))
                            .on_hover_text(
                                "The installed build can be backed up until Steam updates it.",
                            );
                    }
                });
                let problem = match (&game.blocked, status) {
                    (Some(blocked), _) => Some(blocked),
                    (None, Some(EntryStatus::Failed(error))) => Some(error),
                    _ => None,
                };
                if let Some(problem) = problem {
                    ui.label(
                        egui::RichText::new(problem)
                            .size(10.5)
                            .color(palette.danger),
                    );
                }
            });
            ui.add_space(8.0);
        }
        if shown == 0 {
            card(ui, palette, |ui| {
                if self.installed.is_empty() {
                    empty_state(
                        ui,
                        palette,
                        "No installed games",
                        "Games of the Steam libraries of this computer appear here.",
                    );
                } else {
                    empty_state(ui, palette, "No match", "No installed game has this name.");
                }
            });
        }

        if refresh {
            self.reload_installed();
        }
        self.start_backups(start, context);
        None
    }

    fn pack_page(&mut self, ui: &mut egui::Ui, palette: &Palette) -> Option<UiAction> {
        let mut action = None;

        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label(page_title(palette, "Pack games"));
                ui.label(
                    egui::RichText::new("Download, sanitize and pack Steam games.")
                        .size(12.5)
                        .color(palette.muted),
                );
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if self.running {
                    if primary_button(ui, palette, icons::STOP, "Cancel", true).clicked() {
                        action = Some(UiAction::Cancel);
                    }
                } else if primary_button(
                    ui,
                    palette,
                    icons::PLAY,
                    "Start queue",
                    !self.game_queue.is_empty(),
                )
                .clicked()
                {
                    action = Some(UiAction::StartGames);
                }
            });
        });
        ui.add_space(18.0);

        card(ui, palette, |ui| {
            section_title(
                ui,
                palette,
                "Add a game",
                "Search Steam by name, or enter an App ID directly.",
            );
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.label(icon_text(icons::SEARCH, 13.0, palette.muted));
                let search = ui.add(
                    egui::TextEdit::singleline(&mut self.game_search)
                        .hint_text("Search a game by name")
                        .desired_width(300.0),
                );
                let submitted =
                    search.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
                if secondary_button(ui, palette, icons::SEARCH, "Search").clicked() || submitted {
                    self.start_game_search(ui.ctx());
                }
                if self.searching_games {
                    ui.spinner();
                    ui.label(
                        egui::RichText::new("Searching Steam...")
                            .size(10.5)
                            .color(palette.muted),
                    );
                }
            });
            if let Some(error) = &self.game_search_error {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label(icon_text(icons::ALERT, 11.0, palette.danger));
                    ui.label(egui::RichText::new(error).size(10.5).color(palette.danger));
                });
            }
            if !self.game_search_results.is_empty() {
                ui.add_space(8.0);
                let results = self.game_search_results.clone();
                egui::Frame::new()
                    .fill(palette.input)
                    .corner_radius(egui::CornerRadius::same(9))
                    .inner_margin(egui::Margin::symmetric(12, 8))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        let mut selected = None;
                        for item in results.iter().take(8) {
                            ui.horizontal(|ui| {
                                ui.label(icon_text(icons::PACKAGE, 11.0, palette.muted));
                                ui.label(
                                    egui::RichText::new(&item.appid)
                                        .monospace()
                                        .size(10.0)
                                        .color(palette.muted),
                                );
                                ui.label(
                                    egui::RichText::new(&item.name)
                                        .size(11.5)
                                        .color(palette.text),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if small_labeled_button(ui, palette, icons::CHECK, "Use")
                                            .clicked()
                                        {
                                            selected = Some(item.clone());
                                        }
                                    },
                                );
                            });
                        }
                        if let Some(item) = selected {
                            self.game_form.appid = item.appid;
                            self.game_search = item.name;
                            self.game_search_results.clear();
                            self.game_search_error = None;
                            self.status_message =
                                Some("App ID filled from the Steam store.".to_string());
                        }
                    });
            }
            ui.add_space(10.0);
            ui.horizontal_wrapped(|ui| {
                field(ui, palette, "App ID", 96.0, |ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.game_form.appid)
                            .hint_text("2379780")
                            .desired_width(96.0),
                    );
                });
                field(ui, palette, "Platform", 126.0, |ui| {
                    egui::ComboBox::from_id_salt("game-platform")
                        .selected_text(
                            self.game_form
                                .platform
                                .map_or("All supported", |platform| platform.label()),
                        )
                        .width(126.0)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut self.game_form.platform,
                                None,
                                "All supported",
                            );
                            for platform in Platform::all() {
                                ui.selectable_value(
                                    &mut self.game_form.platform,
                                    Some(*platform),
                                    platform.label(),
                                );
                            }
                        });
                });
                field(ui, palette, "Branch", 116.0, |ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.game_form.branch).desired_width(116.0),
                    );
                });
                field(ui, palette, "Branch password", 130.0, |ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.game_form.branch_password)
                            .password(true)
                            .hint_text("optional")
                            .desired_width(130.0),
                    );
                });
                ui.add_space(2.0);
                let looking_up = self.platform_lookup.is_some();
                if primary_button(ui, palette, icons::PLUS, "Add game", !looking_up).clicked() {
                    self.add_game();
                }
                if looking_up {
                    ui.spinner();
                }
            });
        });

        ui.add_space(14.0);
        card(ui, palette, |ui| {
            ui.horizontal(|ui| {
                section_title(ui, palette, "Queue", "Jobs run from top to bottom.");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(
                            !self.running && !self.game_queue.is_empty(),
                            egui::Button::new(
                                egui::RichText::new(format!("{}  Clear queue", icons::TRASH))
                                    .size(11.0),
                            ),
                        )
                        .clicked()
                    {
                        self.game_queue.clear();
                        self.persist_queues();
                    }
                    ui.label(
                        egui::RichText::new(format!("{} jobs", self.game_queue.len()))
                            .size(10.5)
                            .color(palette.muted),
                    );
                });
            });
            ui.add_space(10.0);
            if self.game_queue.is_empty() {
                empty_state(
                    ui,
                    palette,
                    "No games queued",
                    "Search Steam above, add an App ID, or import a .SSPQ queue file.",
                );
            } else {
                let mut row_action = None;
                egui::ScrollArea::vertical()
                    .max_height(300.0)
                    .show(ui, |ui| {
                        for (index, entry) in self.game_queue.entries().iter().enumerate() {
                            if let Some(action) = game_row(ui, palette, index, entry, self.running)
                            {
                                row_action = Some(action);
                            }
                            ui.add_space(5.0);
                        }
                    });
                if let Some(action) = row_action {
                    match action {
                        RowAction::Up(index) => self.game_queue.move_up(index),
                        RowAction::Down(index) => self.game_queue.move_down(index),
                        RowAction::Remove(index) => {
                            self.game_queue.remove(index);
                        }
                    }
                    self.persist_queues();
                }
            }
            ui.add_space(10.0);
            ui.separator();
            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(icon_text(icons::FOLDER, 11.0, palette.muted));
                ui.label(
                    egui::RichText::new("Queue file")
                        .size(11.0)
                        .color(palette.muted),
                );
                ui.add(egui::TextEdit::singleline(&mut self.queue_io_path).desired_width(250.0));
                if secondary_button(ui, palette, icons::DOWNLOAD, "Import").clicked() {
                    action = Some(UiAction::ImportGames);
                }
                if secondary_button(ui, palette, icons::UPLOAD, "Export").clicked() {
                    action = Some(UiAction::ExportGames);
                }
            });
        });

        action
    }

    fn workshop_page(&mut self, ui: &mut egui::Ui, palette: &Palette) -> Option<UiAction> {
        let mut action = None;

        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label(page_title(palette, "Workshop"));
                ui.label(
                    egui::RichText::new("Archive community items into clean 7-Zip packages.")
                        .size(12.5)
                        .color(palette.muted),
                );
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if self.running {
                    if primary_button(ui, palette, icons::STOP, "Cancel", true).clicked() {
                        action = Some(UiAction::Cancel);
                    }
                } else if primary_button(
                    ui,
                    palette,
                    icons::PLAY,
                    "Start queue",
                    !self.workshop_queue.is_empty(),
                )
                .clicked()
                {
                    action = Some(UiAction::StartWorkshop);
                }
            });
        });
        ui.add_space(18.0);

        card(ui, palette, |ui| {
            section_title(
                ui,
                palette,
                "Add a workshop item",
                "The owning App ID and the published file ID.",
            );
            ui.add_space(10.0);
            ui.horizontal_wrapped(|ui| {
                field(ui, palette, "App ID", 110.0, |ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.workshop_form.appid)
                            .hint_text("730")
                            .desired_width(110.0),
                    );
                });
                field(ui, palette, "Workshop ID", 150.0, |ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.workshop_form.workshop_id)
                            .hint_text("123456789")
                            .desired_width(150.0),
                    );
                });
                ui.add_space(2.0);
                if primary_button(ui, palette, icons::PLUS, "Add item", true).clicked() {
                    let job = WorkshopJob::new(
                        self.workshop_form.appid.trim(),
                        self.workshop_form.workshop_id.trim(),
                    );
                    match job.validate() {
                        Ok(()) if self.workshop_queue.push(job) => {
                            self.workshop_form = WorkshopForm::default();
                            self.error = None;
                            self.status_message =
                                Some("Workshop item added to the queue.".to_string());
                            self.persist_queues();
                        }
                        Ok(()) => {
                            self.error = Some("That item is already queued.".to_string());
                        }
                        Err(error) => self.error = Some(error),
                    }
                }
            });
        });

        ui.add_space(14.0);
        card(ui, palette, |ui| {
            ui.horizontal(|ui| {
                section_title(ui, palette, "Queue", "Workshop jobs run sequentially.");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(
                            !self.running && !self.workshop_queue.is_empty(),
                            egui::Button::new(
                                egui::RichText::new(format!("{}  Clear queue", icons::TRASH))
                                    .size(11.0),
                            ),
                        )
                        .clicked()
                    {
                        self.workshop_queue.clear();
                        self.persist_queues();
                    }
                    ui.label(
                        egui::RichText::new(format!("{} items", self.workshop_queue.len()))
                            .size(10.5)
                            .color(palette.muted),
                    );
                });
            });
            ui.add_space(10.0);
            if self.workshop_queue.is_empty() {
                empty_state(
                    ui,
                    palette,
                    "No workshop items queued",
                    "Add an App ID and workshop ID, or import a .SSWQ file.",
                );
            } else {
                let mut row_action = None;
                egui::ScrollArea::vertical()
                    .max_height(300.0)
                    .show(ui, |ui| {
                        for (index, entry) in self.workshop_queue.entries().iter().enumerate() {
                            if let Some(action) =
                                workshop_row(ui, palette, index, entry, self.running)
                            {
                                row_action = Some(action);
                            }
                            ui.add_space(5.0);
                        }
                    });
                if let Some(action) = row_action {
                    match action {
                        RowAction::Up(index) => self.workshop_queue.move_up(index),
                        RowAction::Down(index) => self.workshop_queue.move_down(index),
                        RowAction::Remove(index) => {
                            self.workshop_queue.remove(index);
                        }
                    }
                    self.persist_queues();
                }
            }
            ui.add_space(10.0);
            ui.separator();
            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(icon_text(icons::FOLDER, 11.0, palette.muted));
                ui.label(
                    egui::RichText::new("Queue file")
                        .size(11.0)
                        .color(palette.muted),
                );
                ui.add(egui::TextEdit::singleline(&mut self.workshop_io_path).desired_width(250.0));
                if secondary_button(ui, palette, icons::DOWNLOAD, "Import").clicked() {
                    action = Some(UiAction::ImportWorkshop);
                }
                if secondary_button(ui, palette, icons::UPLOAD, "Export").clicked() {
                    action = Some(UiAction::ExportWorkshop);
                }
            });
        });

        action
    }

    fn history_page(&mut self, ui: &mut egui::Ui, palette: &Palette) -> Option<UiAction> {
        let mut retry_game = None;
        let mut retry_workshop = None;
        let mut clear = false;
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label(page_title(palette, "History"));
                ui.label(
                    egui::RichText::new("Completed, skipped, failed and cancelled jobs.")
                        .size(12.5)
                        .color(palette.muted),
                );
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if secondary_button(ui, palette, icons::TRASH, "Clear history").clicked() {
                    clear = true;
                }
            });
        });
        ui.add_space(18.0);

        if self.history.is_empty() {
            card(ui, palette, |ui| {
                empty_state(
                    ui,
                    palette,
                    "No finished jobs yet",
                    "Run a game or workshop queue and its result will be kept here.",
                );
            });
        } else {
            let entries = self.history.clone();
            for entry in entries {
                let color = if entry.status == "completed" {
                    palette.success
                } else if entry.is_failed() {
                    palette.danger
                } else {
                    palette.warning
                };
                card(ui, palette, |ui| {
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.label(
                                egui::RichText::new(entry.label())
                                    .size(13.0)
                                    .strong()
                                    .color(palette.text),
                            );
                            ui.label(
                                egui::RichText::new(format!(
                                    "{} - {}",
                                    entry.status, entry.outcome
                                ))
                                .size(11.0)
                                .color(color),
                            );
                            if let Some(output) = &entry.output {
                                ui.label(
                                    egui::RichText::new(output.display().to_string())
                                        .monospace()
                                        .size(9.5)
                                        .color(palette.muted),
                                );
                            }
                            if !entry.log.is_empty() {
                                ui.collapsing(format!("Log ({})", entry.log.len()), |ui| {
                                    egui::ScrollArea::vertical()
                                        .max_height(160.0)
                                        .show(ui, |ui| {
                                            for line in &entry.log {
                                                ui.label(
                                                    egui::RichText::new(line)
                                                        .monospace()
                                                        .size(9.5)
                                                        .color(palette.muted),
                                                );
                                            }
                                        });
                                });
                            }
                        });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if (entry.game.is_some() || entry.workshop.is_some())
                                && secondary_button(ui, palette, icons::REFRESH, "Retry").clicked()
                            {
                                if entry.game.is_some() {
                                    retry_game = entry.game.clone();
                                } else {
                                    retry_workshop = entry.workshop.clone();
                                }
                            }
                            if entry.output.is_some()
                                && secondary_button(ui, palette, icons::FOLDER, "Open").clicked()
                            {
                                if let Some(output) = &entry.output {
                                    let _ = tooling::open_folder(output);
                                }
                            }
                        });
                    });
                });
                ui.add_space(8.0);
            }
        }

        if clear {
            self.history.clear();
            let _ = save_history(&self.history_path, &self.history);
            self.status_message = Some("History cleared.".to_string());
        }
        if let Some(job) = retry_game {
            if self.game_queue.push(job) {
                self.tab = Tab::Pack;
                self.persist_queues();
                self.status_message = Some("Job queued again.".to_string());
            }
        }
        if let Some(job) = retry_workshop {
            if self.workshop_queue.push(job) {
                self.tab = Tab::Workshop;
                self.persist_queues();
                self.status_message = Some("Workshop item queued again.".to_string());
            }
        }
        None
    }

    fn depots_page(&mut self, ui: &mut egui::Ui, palette: &Palette) -> Option<UiAction> {
        let mut action = None;
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label(page_title(palette, "Depots"));
                ui.label(
                    egui::RichText::new("Map depot IDs to readable names for release notes.")
                        .size(12.5)
                        .color(palette.muted),
                );
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if primary_button(ui, palette, icons::REFRESH, "Sync names", true).clicked() {
                    action = Some(UiAction::SyncDepots);
                }
            });
        });
        ui.add_space(18.0);

        card(ui, palette, |ui| {
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.depot_search)
                        .hint_text("Search by depot ID or name")
                        .desired_width(300.0),
                );
                ui.label(
                    egui::RichText::new(format!("{} known names", self.depot_names.len()))
                        .size(10.5)
                        .color(palette.muted),
                );
                if let Some(notice) = &self.depot_notice {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            egui::RichText::new(notice)
                                .size(10.5)
                                .color(palette.success),
                        );
                    });
                }
            });
        });

        ui.add_space(14.0);
        card(ui, palette, |ui| {
            let needle = self.depot_search.trim().to_lowercase();
            let matches: Vec<(u32, String)> = self
                .depot_names
                .entries()
                .filter(|(id, name)| {
                    needle.is_empty()
                        || name.to_lowercase().contains(&needle)
                        || id.to_string().contains(&needle)
                })
                .take(500)
                .map(|(id, name)| (id, name.to_string()))
                .collect();

            if matches.is_empty() {
                empty_state(
                    ui,
                    palette,
                    "No matching depots",
                    "Try another ID or synchronize the depot names.",
                );
            } else {
                egui::ScrollArea::vertical().max_height(460.0).show_rows(
                    ui,
                    25.0,
                    matches.len(),
                    |ui, range| {
                        for (id, name) in &matches[range] {
                            ui.horizontal(|ui| {
                                ui.add_sized(
                                    [76.0, 20.0],
                                    egui::Label::new(
                                        egui::RichText::new(id.to_string())
                                            .monospace()
                                            .size(11.0)
                                            .color(palette.accent),
                                    ),
                                );
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(name).size(12.0).color(palette.text),
                                    )
                                    .truncate(),
                                );
                            });
                        }
                    },
                );
            }
        });

        action
    }

    fn settings_page(&mut self, ui: &mut egui::Ui, palette: &Palette) -> Option<UiAction> {
        let mut action = None;
        let unsaved = self.has_unsaved_settings();
        let mut discard = false;
        let mut pick = None;
        let mut check_update = false;
        let mut install_update = false;
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label(page_title(palette, "Settings"));
                ui.label(
                    egui::RichText::new("Download engine, archive tools and release metadata.")
                        .size(12.5)
                        .color(palette.muted),
                );
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if primary_button(ui, palette, icons::SAVE, "Save settings", unsaved).clicked() {
                    action = Some(UiAction::SaveSettings);
                }
                if unsaved {
                    discard = secondary_button(ui, palette, icons::X, "Discard").clicked();
                    ui.label(
                        egui::RichText::new("Unsaved changes")
                            .size(12.0)
                            .color(palette.warning),
                    );
                }
            });
        });
        ui.add_space(18.0);

        ui.columns(2, |columns| {
            card(&mut columns[0], palette, |ui| {
                section_title(
                    ui,
                    palette,
                    "Download and compression",
                    "Choose the engine and archive defaults.",
                );
                ui.add_space(12.0);
                ui.label(field_label(palette, "Download engine"));
                egui::ComboBox::from_id_salt("downloader")
                    .selected_text(self.downloader_kind.label())
                    .width(220.0)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut self.downloader_kind,
                            DownloaderKind::SteamCmd,
                            "SteamCMD",
                        );
                        ui.selectable_value(
                            &mut self.downloader_kind,
                            DownloaderKind::DepotDownloader,
                            "DepotDownloader",
                        );
                    });
                ui.add_space(10.0);
                ui.label(field_label(palette, "Archiver"));
                egui::ComboBox::from_id_salt("compressor")
                    .selected_text(self.settings.compressor.label())
                    .width(220.0)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut self.settings.compressor,
                            Compressor::SevenZip,
                            "7-Zip",
                        );
                        ui.selectable_value(&mut self.settings.compressor, Compressor::Rar, "RAR");
                    });
                ui.add_space(10.0);
                ui.label(field_label(palette, "Custom archive options"));
                ui.add(
                    egui::TextEdit::singleline(&mut self.custom_options_text)
                        .hint_text("-mx9 -sdel -mhe=on -v5g")
                        .desired_width(f32::INFINITY),
                );
                ui.add_space(10.0);
                ui.label(field_label(palette, "Archive password"));
                ui.add(
                    egui::TextEdit::singleline(&mut self.settings.compress_password)
                        .desired_width(f32::INFINITY),
                );
                ui.add_space(8.0);
                ui.checkbox(
                    &mut self.settings.skip_compression,
                    "Keep the prepared folder (skip archiving)",
                );
                ui.checkbox(
                    &mut self.settings.include_dlc,
                    "Add DLC published as separate apps",
                )
                .on_hover_text(
                    "Only the ones your account owns. Needs DepotDownloader; SteamCMD chooses by itself.",
                );
                ui.checkbox(
                    &mut self.settings.use_delta,
                    "Store updates as sequential XDelta patches",
                )
                .on_hover_text(
                    "Diffs new builds per-file against the latest archived build with xdelta3 instead of storing another full copy.",
                );
            });

            card(&mut columns[1], palette, |ui| {
                section_title(
                    ui,
                    palette,
                    "Paths",
                    "Leave a field empty to use PATH discovery.",
                );
                ui.add_space(12.0);
                let default_output = self.paths.output_dir.display().to_string();
                let default_work = self.default_work_dir.display().to_string();
                for (label, help, text, default, setting) in [
                    (
                        "Output directory",
                        "Where the archives go",
                        &mut self.output_dir_text,
                        default_output,
                        FolderSetting::Output,
                    ),
                    (
                        "Work directory",
                        "Where games are downloaded and unpacked. Needs room for a whole game.",
                        &mut self.work_dir_text,
                        default_work,
                        FolderSetting::Work,
                    ),
                ] {
                    ui.label(field_label(palette, label)).on_hover_text(help);
                    ui.add(
                        egui::TextEdit::singleline(text)
                            .hint_text(default.as_str())
                            .desired_width(f32::INFINITY),
                    );
                    ui.horizontal(|ui| {
                        if small_labeled_button(ui, palette, icons::SEARCH, "Browse").clicked() {
                            pick = Some(setting);
                        }
                        if small_labeled_button(ui, palette, icons::FOLDER, "Open").clicked() {
                            let folder = path_or_none(text).unwrap_or_else(|| default.into());
                            if let Err(error) = tooling::open_folder(&folder) {
                                self.error = Some(format!("{}: {error}", folder.display()));
                            }
                        }
                    });
                    ui.add_space(10.0);
                }
                ui.add_space(10.0);
                ui.label(field_label(palette, "SteamCMD"));
                ui.add(
                    egui::TextEdit::singleline(&mut self.steamcmd_text)
                        .hint_text("steamcmd.sh in PATH")
                        .desired_width(f32::INFINITY),
                );
                ui.add_space(10.0);
                ui.label(field_label(palette, "DepotDownloader"));
                ui.add(
                    egui::TextEdit::singleline(&mut self.depotdownloader_text)
                        .desired_width(f32::INFINITY),
                );
                ui.add_space(10.0);
                ui.label(field_label(palette, "7-Zip"));
                ui.add(
                    egui::TextEdit::singleline(&mut self.sevenzip_text)
                        .hint_text("7z in PATH")
                        .desired_width(f32::INFINITY),
                );
                ui.add_space(10.0);
                ui.label(field_label(palette, "RAR"));
                ui.add(egui::TextEdit::singleline(&mut self.rar_text).desired_width(f32::INFINITY));
                ui.add_space(10.0);
                ui.label(field_label(palette, "XDelta3"));
                ui.add(
                    egui::TextEdit::singleline(&mut self.xdelta_text)
                        .hint_text("xdelta3 in PATH")
                        .desired_width(f32::INFINITY),
                );
                ui.add_space(10.0);
                ui.label(field_label(palette, "Release template"));
                ui.add(
                    egui::TextEdit::singleline(&mut self.template_text)
                        .hint_text("Path to a token template")
                        .desired_width(f32::INFINITY),
                );
            });
        });

        ui.add_space(14.0);
        card(ui, palette, |ui| {
            section_title(
                ui,
                palette,
                "Release metadata",
                "Values written into the generated release notes.",
            );
            ui.add_space(12.0);
            ui.columns(2, |columns| {
                field(&mut columns[0], palette, "Uploader", 240.0, |ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.settings.uploader)
                            .desired_width(f32::INFINITY),
                    );
                });
                field(&mut columns[1], palette, "File host", 240.0, |ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.settings.filehost)
                            .desired_width(f32::INFINITY),
                    );
                });
            });
            ui.add_space(8.0);
            ui.checkbox(
                &mut self.settings.upload_crew_mode,
                "Include Upload Crew metadata in the release notes",
            );
            ui.checkbox(
                &mut self.settings.include_patch_notes,
                "Pull Steam patch notes into the release notes",
            )
            .on_hover_text(
                "Fetches the latest Steam patch notes (or official announcement) and adds them in a spoiler block.",
            );
        });

        ui.add_space(14.0);
        card(ui, palette, |ui| {
            section_title(
                ui,
                palette,
                "Steam account",
                "Credentials are encrypted locally with AES-256-GCM.",
            );
            ui.add_space(12.0);
            ui.columns(2, |columns| {
                field(&mut columns[0], palette, "Username", 240.0, |ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.login.username)
                            .hint_text("anonymous or a Steam account")
                            .desired_width(f32::INFINITY),
                    );
                });
                field(&mut columns[1], palette, "Password", 240.0, |ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.login.password)
                            .password(true)
                            .desired_width(f32::INFINITY),
                    );
                });
            });
            ui.add_space(10.0);
            field(ui, palette, "Steam Guard code", 240.0, |ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.login.steam_guard_code)
                        .hint_text("email or authenticator code, only when Steam asks")
                        .desired_width(f32::INFINITY),
                );
            });
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if secondary_button(ui, palette, icons::SAVE, "Save credentials").clicked() {
                    action = Some(UiAction::SaveLogin);
                }
                if secondary_button(ui, palette, icons::TRASH, "Remove").clicked() {
                    action = Some(UiAction::DeleteLogin);
                }
                if self.qr_login.is_some() {
                    if secondary_button(ui, palette, icons::X, "Cancel QR sign-in").clicked() {
                        action = Some(UiAction::CancelQrLogin);
                    }
                } else if secondary_button(ui, palette, icons::PACKAGE, "Sign in with QR code")
                    .clicked()
                {
                    action = Some(UiAction::StartQrLogin);
                }
            });
            if let Some(login) = &self.qr_login {
                ui.add_space(10.0);
                let hint = if let Some(code) = &login.code {
                    draw_qr(ui, code);
                    "Scan this code with the Steam mobile app, then approve the sign-in."
                } else {
                    ui.spinner();
                    "Connecting to Steam..."
                };
                ui.add_space(4.0);
                ui.label(egui::RichText::new(hint).size(11.5).color(palette.text));
            } else if self.login.uses_qr() {
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new("Signed in with a QR code. Downloads use DepotDownloader.")
                        .size(11.0)
                        .color(palette.success),
                );
            }
            ui.add_space(6.0);
            ui.label(
                egui::RichText::new(
                    "Passwords are never logged and never passed on a command line to DepotDownloader. \
                     A Steam Guard code is one-shot: enter a fresh code, then retry the failed job. \
                     With a QR code, no password is stored: DepotDownloader keeps a sign-in token, \
                     which you can revoke from the Steam mobile app.",
                )
                .size(10.5)
                .color(palette.muted),
            );
        });

        ui.add_space(14.0);
        card(ui, palette, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    section_title(ui, palette, "Appearance", "");
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.checkbox(&mut self.settings.dark_mode, "Dark theme");
                });
            });
        });

        ui.add_space(14.0);
        let available = self.update.available.clone();
        card(ui, palette, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    section_title(
                        ui,
                        palette,
                        "Updates",
                        if updater::ENABLED {
                            "Checks GitHub releases for a newer GUI build."
                        } else {
                            "Turned off: this build never replaces itself."
                        },
                    );
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if self.update.checking || self.update.installing {
                        ui.spinner();
                    }
                });
            });
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.label(icon_text(icons::CHECK, 11.0, palette.success));
                ui.label(
                    egui::RichText::new(format!("Current version: {}", updater::current_version()))
                        .size(11.0)
                        .color(palette.text),
                );
            });
            if let Some(message) = &self.update.message {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label(icon_text(icons::REFRESH, 11.0, palette.muted));
                    ui.label(egui::RichText::new(message).size(10.5).color(palette.muted));
                });
            }
            if let Some(error) = &self.update.error {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label(icon_text(icons::ALERT, 11.0, palette.danger));
                    ui.label(egui::RichText::new(error).size(10.5).color(palette.danger));
                });
            }
            if let Some(update) = &available {
                ui.add_space(8.0);
                egui::Frame::new()
                    .fill(palette.input)
                    .corner_radius(egui::CornerRadius::same(9))
                    .inner_margin(egui::Margin::symmetric(12, 8))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.label(icon_text(icons::DOWNLOAD, 12.0, palette.accent));
                            ui.vertical(|ui| {
                                ui.label(
                                    egui::RichText::new(format!(
                                        "Version {} is available",
                                        update.version
                                    ))
                                    .size(11.5)
                                    .strong()
                                    .color(palette.text),
                                );
                                ui.label(
                                    egui::RichText::new(&update.tag)
                                        .monospace()
                                        .size(9.5)
                                        .color(palette.muted),
                                );
                            });
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if primary_button(
                                        ui,
                                        palette,
                                        icons::DOWNLOAD,
                                        "Install and restart",
                                        !self.update.installing
                                            && !self.update.checking
                                            && !self.running,
                                    )
                                    .clicked()
                                    {
                                        install_update = true;
                                    }
                                },
                            );
                        });
                    });
            }
            ui.add_space(8.0);
            if updater::ENABLED
                && secondary_button(ui, palette, icons::REFRESH, "Check for updates").clicked()
            {
                check_update = true;
            }
        });

        if check_update {
            self.start_update_check(ui.ctx());
        }
        if install_update {
            self.start_update_install(ui.ctx());
        }

        if discard {
            self.discard_settings();
        }
        if let Some(setting) = pick {
            self.pick_folder(setting);
        }
        action
    }

    fn draw(&mut self, context: &egui::Context) {
        ensure_icon_font(context);
        let palette = Palette::for_mode(self.settings.dark_mode);
        if self.applied_dark != Some(palette.dark) {
            self.apply_style(context, &palette);
            self.applied_dark = Some(palette.dark);
        }

        if context.input(|input| input.viewport().close_requested())
            && self.running
            && !self.allow_close
        {
            context.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.close_dialog = true;
        }

        self.poll();
        self.poll_game_search();
        self.poll_platform_lookup();
        self.poll_library();
        self.poll_archive_check();
        self.poll_folder_pick();
        self.restore_dialog(context, &palette);
        self.delta_chain_dialog(context, &palette);
        self.poll_qr_login();
        self.poll_update(context);
        if !self.update_started {
            self.update_started = true;
            self.start_update_check(context);
        }
        self.sidebar(context, &palette);
        self.activity_panel(context, &palette);

        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(palette.bg)
                    .inner_margin(egui::Margin::symmetric(28, 24)),
            )
            .show(context, |ui| {
                let mut action = None;
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        self.feedback(ui, &palette);
                        action = match self.tab {
                            Tab::Library => self.library_page(ui, &palette),
                            Tab::Installed => self.installed_page(ui, &palette, context),
                            Tab::Pack => self.pack_page(ui, &palette),
                            Tab::Workshop => self.workshop_page(ui, &palette),
                            Tab::History => self.history_page(ui, &palette),
                            Tab::Depots => self.depots_page(ui, &palette),
                            Tab::Settings => self.settings_page(ui, &palette),
                        };
                    });
                if let Some(action) = action {
                    self.apply_action(action, context);
                }
            });

        if self.close_dialog {
            let mut quit = false;
            let mut stay = false;
            egui::Window::new("Quit Steam Press?")
                .collapsible(false)
                .resizable(false)
                .show(context, |ui| {
                    ui.label("A job is running. It will be cancelled.");
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if primary_button(ui, &palette, icons::STOP, "Cancel and quit", true)
                            .clicked()
                        {
                            quit = true;
                        }
                        if secondary_button(ui, &palette, icons::PLAY, "Keep running").clicked() {
                            stay = true;
                        }
                    });
                });
            if quit {
                self.cancel();
                self.allow_close = true;
                context.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            if stay {
                self.close_dialog = false;
            }
        }

        if self.running
            || self.searching_games
            || self.qr_login.is_some()
            || self.platform_lookup.is_some()
            || self.library_check.is_some()
            || self.archive_check.is_some()
            || self.folder_pick.is_some()
            || self
                .restore
                .as_ref()
                .is_some_and(|dialog| dialog.running.is_some())
            || self.update.checking
            || self.update.installing
        {
            context.request_repaint_after(Duration::from_millis(120));
        } else {
            // Wakes an idle window up for the daily library check.
            context.request_repaint_after(Duration::from_secs(600));
        }
    }
}

impl eframe::App for SteamPressApp {
    fn update(&mut self, context: &egui::Context, _frame: &mut eframe::Frame) {
        self.draw(context);
    }
}

/// Draws the code dark on white in every theme, as scanners expect.
fn draw_qr(ui: &mut egui::Ui, code: &QrCode) {
    const MODULE: f32 = 6.0;
    let size = egui::Vec2::splat(code.side() as f32 * MODULE);
    let (area, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    let painter = ui.painter_at(area);
    painter.rect_filled(area, 0.0, egui::Color32::WHITE);
    for y in 0..code.side() {
        for x in (0..code.side()).filter(|x| code.is_dark(*x, y)) {
            let corner = area.min + egui::vec2(x as f32, y as f32) * MODULE;
            let module = egui::Rect::from_min_size(corner, egui::Vec2::splat(MODULE));
            painter.rect_filled(module, 0.0, egui::Color32::BLACK);
        }
    }
}

fn ensure_icon_font(context: &egui::Context) {
    let marker = egui::Id::new("steam-press-lucide-font");
    if context.data(|data| data.get_temp::<bool>(marker).unwrap_or(false)) {
        return;
    }
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        "lucide".to_string(),
        egui::FontData::from_static(include_bytes!("../assets/lucide.ttf")).into(),
    );
    fonts
        .families
        .entry(egui::FontFamily::Proportional)
        .or_default()
        .push("lucide".to_string());
    context.set_fonts(fonts);
    context.data_mut(|data| data.insert_temp(marker, true));
}

fn icon_text(glyph: &str, size: f32, color: egui::Color32) -> egui::RichText {
    egui::RichText::new(glyph).size(size).color(color)
}

fn small_icon_button(
    ui: &mut egui::Ui,
    palette: &Palette,
    glyph: &str,
    tooltip: &str,
) -> egui::Response {
    ui.small_button(icon_text(glyph, 12.0, palette.muted))
        .on_hover_text(tooltip)
}

fn small_labeled_button(
    ui: &mut egui::Ui,
    palette: &Palette,
    glyph: &str,
    label: &str,
) -> egui::Response {
    ui.small_button(icon_text(&format!("{glyph}  {label}"), 10.5, palette.muted))
}

fn nav_item(
    ui: &mut egui::Ui,
    palette: &Palette,
    icon: &str,
    label: &str,
    hint: &str,
    selected: bool,
) -> egui::Response {
    let height = 48.0;
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), height),
        egui::Sense::click(),
    );
    if ui.is_rect_visible(rect) {
        let background = if selected {
            palette.card
        } else if response.hovered() {
            palette.hover
        } else {
            egui::Color32::TRANSPARENT
        };
        let painter = ui.painter();
        painter.rect_filled(rect, egui::CornerRadius::same(10), background);
        if selected {
            painter.rect_filled(
                egui::Rect::from_min_size(rect.min + egui::vec2(0.0, 10.0), egui::vec2(3.0, 28.0)),
                egui::CornerRadius::same(2),
                palette.accent,
            );
        }
        let icon_rect =
            egui::Rect::from_min_size(rect.min + egui::vec2(12.0, 12.0), egui::vec2(24.0, 24.0));
        painter.rect_filled(
            icon_rect,
            egui::CornerRadius::same(7),
            if selected {
                palette.accent
            } else {
                palette.input
            },
        );
        painter.text(
            icon_rect.center(),
            egui::Align2::CENTER_CENTER,
            icon,
            egui::FontId::proportional(14.0),
            if selected {
                palette.accent_text
            } else {
                palette.muted
            },
        );
        painter.text(
            rect.min + egui::vec2(46.0, 8.0),
            egui::Align2::LEFT_TOP,
            label,
            egui::FontId::proportional(13.5),
            palette.text,
        );
        painter.text(
            rect.min + egui::vec2(46.0, 26.0),
            egui::Align2::LEFT_TOP,
            hint,
            egui::FontId::proportional(10.0),
            palette.muted,
        );
    }
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn page_title(palette: &Palette, title: &str) -> egui::RichText {
    egui::RichText::new(title)
        .size(29.0)
        .strong()
        .color(palette.text)
}

fn card(ui: &mut egui::Ui, palette: &Palette, add: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(palette.card)
        .stroke(egui::Stroke::new(1.0_f32, palette.border))
        .corner_radius(egui::CornerRadius::same(14))
        .inner_margin(egui::Margin::same(18))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui);
        });
}

fn section_title(ui: &mut egui::Ui, palette: &Palette, title: &str, caption: &str) {
    ui.label(
        egui::RichText::new(title)
            .size(15.0)
            .strong()
            .color(palette.text),
    );
    if !caption.is_empty() {
        ui.label(egui::RichText::new(caption).size(11.0).color(palette.muted));
    }
}

fn field_label(palette: &Palette, label: &str) -> egui::RichText {
    egui::RichText::new(label).size(10.5).color(palette.muted)
}

fn field(
    ui: &mut egui::Ui,
    palette: &Palette,
    label: &str,
    width: f32,
    add: impl FnOnce(&mut egui::Ui),
) {
    ui.vertical(|ui| {
        ui.label(field_label(palette, label));
        ui.add_space(2.0);
        ui.scope(|ui| {
            ui.set_width(width);
            add(ui);
        });
    });
}

fn primary_button(
    ui: &mut egui::Ui,
    palette: &Palette,
    icon: &str,
    label: &str,
    enabled: bool,
) -> egui::Response {
    ui.add_enabled(
        enabled,
        egui::Button::new(
            egui::RichText::new(format!("{icon}  {label}"))
                .size(12.5)
                .strong()
                .color(palette.accent_text),
        )
        .fill(palette.accent)
        .corner_radius(egui::CornerRadius::same(8))
        .min_size(egui::vec2(0.0, 32.0)),
    )
}

fn secondary_button(
    ui: &mut egui::Ui,
    palette: &Palette,
    icon: &str,
    label: &str,
) -> egui::Response {
    ui.add(
        egui::Button::new(
            egui::RichText::new(format!("{icon}  {label}"))
                .size(12.0)
                .color(palette.text),
        )
        .fill(palette.input)
        .stroke(egui::Stroke::new(1.0_f32, palette.border))
        .corner_radius(egui::CornerRadius::same(8))
        .min_size(egui::vec2(0.0, 30.0)),
    )
}

fn empty_state(ui: &mut egui::Ui, palette: &Palette, title: &str, hint: &str) {
    egui::Frame::new()
        .fill(palette.input)
        .corner_radius(egui::CornerRadius::same(10))
        .inner_margin(egui::Margin::symmetric(16, 18))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                egui::RichText::new(title)
                    .size(13.0)
                    .strong()
                    .color(palette.text),
            );
            ui.label(egui::RichText::new(hint).size(11.0).color(palette.muted));
        });
}

fn badge(ui: &mut egui::Ui, palette: &Palette, text: &str) {
    egui::Frame::new()
        .fill(palette.input)
        .corner_radius(egui::CornerRadius::same(6))
        .inner_margin(egui::Margin::symmetric(7, 3))
        .show(ui, |ui| {
            ui.label(egui::RichText::new(text).size(9.5).color(palette.muted));
        });
}

fn status_pill(ui: &mut egui::Ui, palette: &Palette, status: &EntryStatus) {
    let (background, foreground) = palette.status_colors(status);
    egui::Frame::new()
        .fill(background)
        .corner_radius(egui::CornerRadius::same(20))
        .inner_margin(egui::Margin::symmetric(8, 3))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                let glyph = match status {
                    EntryStatus::Ready => icons::CLOCK,
                    EntryStatus::Running => icons::LOADER,
                    EntryStatus::Done => icons::CHECK,
                    EntryStatus::Skipped => icons::BAN,
                    EntryStatus::Failed(_) => icons::ALERT,
                    EntryStatus::Cancelled => icons::BAN,
                };
                ui.label(icon_text(glyph, 9.5, foreground));
                ui.label(
                    egui::RichText::new(status.label())
                        .size(9.5)
                        .strong()
                        .color(foreground),
                );
            });
        });
}

fn game_row(
    ui: &mut egui::Ui,
    palette: &Palette,
    index: usize,
    entry: &crate::state::QueueEntry<GameJob>,
    locked: bool,
) -> Option<RowAction> {
    let mut action = None;
    egui::Frame::new()
        .fill(palette.input)
        .corner_radius(egui::CornerRadius::same(10))
        .inner_margin(egui::Margin::symmetric(12, 9))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(format!("{:02}", index + 1))
                        .monospace()
                        .size(10.0)
                        .color(palette.muted),
                );
                badge(ui, palette, entry.job.platform.label());
                ui.vertical(|ui| {
                    ui.label(
                        egui::RichText::new(&entry.job.appid)
                            .monospace()
                            .size(12.0)
                            .strong()
                            .color(palette.text),
                    );
                    ui.label(
                        egui::RichText::new(format!("Branch {}", entry.job.branch))
                            .size(10.0)
                            .color(palette.muted),
                    );
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.add_enabled_ui(!locked, |ui| {
                        if small_icon_button(ui, palette, icons::X, "Remove").clicked() {
                            action = Some(RowAction::Remove(index));
                        }
                        if small_icon_button(ui, palette, icons::ARROW_DOWN, "Move down").clicked()
                        {
                            action = Some(RowAction::Down(index));
                        }
                        if small_icon_button(ui, palette, icons::ARROW_UP, "Move up").clicked() {
                            action = Some(RowAction::Up(index));
                        }
                    });

                    ui.add_space(4.0);
                    status_pill(ui, palette, &entry.status);
                });
            });
        });
    action
}

fn workshop_row(
    ui: &mut egui::Ui,
    palette: &Palette,
    index: usize,
    entry: &crate::state::QueueEntry<WorkshopJob>,
    locked: bool,
) -> Option<RowAction> {
    let mut action = None;
    egui::Frame::new()
        .fill(palette.input)
        .corner_radius(egui::CornerRadius::same(10))
        .inner_margin(egui::Margin::symmetric(12, 9))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(format!("{:02}", index + 1))
                        .monospace()
                        .size(10.0)
                        .color(palette.muted),
                );
                badge(ui, palette, "WORKSHOP");
                ui.vertical(|ui| {
                    ui.label(
                        egui::RichText::new(&entry.job.workshop_id)
                            .monospace()
                            .size(12.0)
                            .strong()
                            .color(palette.text),
                    );
                    ui.label(
                        egui::RichText::new(format!("App {}", entry.job.appid))
                            .size(10.0)
                            .color(palette.muted),
                    );
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.add_enabled_ui(!locked, |ui| {
                        if small_icon_button(ui, palette, icons::X, "Remove").clicked() {
                            action = Some(RowAction::Remove(index));
                        }
                        if small_icon_button(ui, palette, icons::ARROW_DOWN, "Move down").clicked()
                        {
                            action = Some(RowAction::Down(index));
                        }
                        if small_icon_button(ui, palette, icons::ARROW_UP, "Move up").clicked() {
                            action = Some(RowAction::Up(index));
                        }
                    });
                    ui.add_space(4.0);
                    status_pill(ui, palette, &entry.status);
                });
            });
        });
    action
}

fn local_time(timestamp: i64) -> String {
    chrono::DateTime::from_timestamp(timestamp, 0)
        .map(|time| {
            time.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_default()
}

/// Empty for an archive kept as a plain folder, whose size is not measured.
fn file_size(bytes: u64) -> String {
    match bytes as f64 {
        0.0 => String::new(),
        size if size < 1e9 => format!("{:.0} MB", (size / 1e6).max(1.0)),
        size => format!("{:.2} GB", size / 1e9),
    }
}

fn path_text(path: Option<&PathBuf>) -> String {
    path.map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn path_or_none(text: &str) -> Option<PathBuf> {
    let text = text.trim();
    if text.is_empty() {
        None
    } else {
        Some(PathBuf::from(text))
    }
}

fn workshop_stem(job: &WorkshopJob) -> String {
    format!("Workshop_{}_{}", job.appid.trim(), job.workshop_id.trim())
}

fn progress_for(stage: Stage) -> f32 {
    match stage {
        Stage::Preflight => 0.05,
        Stage::Download => 0.2,
        Stage::Normalize => 0.45,
        Stage::Verify => 0.5,
        Stage::Manifest => 0.55,
        Stage::Archive => 0.7,
        Stage::Template => 0.9,
        Stage::Done => 1.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use steam_press_core::events::PackEvent;

    fn test_app(name: &str) -> SteamPressApp {
        let root = std::env::temp_dir().join(format!(
            "steam-press-gui-test-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        SteamPressApp::for_tests(&root)
    }

    #[test]
    fn cancelled_event_logs_and_marks_the_job() {
        let mut app = test_app("cancel");
        let job = GameJob::new(Platform::Linux64, "10");
        app.game_queue.push(job.clone());
        app.handle_event(PackEvent::Finished {
            job: job.encode(),
            status: FinishStatus::Cancelled,
            outcome: "Cancelled".to_string(),
            output: None,
        });
        assert_eq!(app.game_queue.entries()[0].status, EntryStatus::Cancelled);
        assert!(app.log.iter().any(|entry| entry.text.contains("Cancelled")));
    }

    #[test]
    fn finished_jobs_are_persisted_in_history() {
        let mut app = test_app("history");
        let job = GameJob::new(Platform::Linux64, "40");
        app.game_queue.push(job.clone());
        let output = app.output_dir().join("game.7z");
        app.handle_event(PackEvent::Finished {
            job: job.encode(),
            status: FinishStatus::Completed,
            outcome: "Completed".to_string(),
            output: Some(output),
        });
        assert_eq!(app.history.len(), 1);
        assert_eq!(app.history[0].status, "completed");
        assert!(app.history_path.is_file());
        app.tab = Tab::History;
        let context = egui::Context::default();
        let _ = context.run(egui::RawInput::default(), |context| {
            app.draw(context);
        });
    }

    #[test]
    fn failed_event_sets_error_and_logs() {
        let mut app = test_app("failed");
        let job = GameJob::new(Platform::Linux64, "20");
        app.game_queue.push(job.clone());
        app.handle_event(PackEvent::Finished {
            job: job.encode(),
            status: FinishStatus::Failed,
            outcome: "Steam is rate limiting".to_string(),
            output: None,
        });
        assert!(matches!(
            app.game_queue.entries()[0].status,
            EntryStatus::Failed(_)
        ));
        assert_eq!(app.error.as_deref(), Some("Steam is rate limiting"));
        assert!(app.guard_retry.is_none());
        assert!(app.log.iter().any(|entry| entry.level == LogLevel::Error));
    }

    #[test]
    fn steam_guard_failure_offers_a_retry_with_a_fresh_code() {
        let mut app = test_app("guard-retry");
        let job = GameJob::new(Platform::Linux64, "21");
        app.game_queue.push(job.clone());
        app.handle_event(PackEvent::Finished {
            job: job.encode(),
            status: FinishStatus::Failed,
            outcome: "Steam Guard code required; enter a fresh code and retry".to_string(),
            output: None,
        });
        let retry = app.guard_retry.as_ref().expect("guard retry is offered");
        assert_eq!(retry.game.as_ref().map(GameJob::encode), Some(job.encode()));
        assert!(retry.workshop.is_none());
        assert!(app.login.steam_guard_code.is_empty());
    }

    #[test]
    fn an_unrelated_job_keeps_the_guard_retry() {
        let mut app = test_app("guard-preserve");
        let guard = GameJob::new(Platform::Linux64, "21");
        let other = GameJob::new(Platform::Linux64, "22");
        app.game_queue.push(guard.clone());
        app.game_queue.push(other.clone());

        app.handle_event(PackEvent::Finished {
            job: guard.encode(),
            status: FinishStatus::Failed,
            outcome: "Steam Guard code required; enter a fresh code and retry".to_string(),
            output: None,
        });
        assert!(app.guard_retry.is_some());

        app.handle_event(PackEvent::Finished {
            job: other.encode(),
            status: FinishStatus::Completed,
            outcome: "Completed".to_string(),
            output: None,
        });
        assert!(app.guard_retry.is_some());

        app.handle_event(PackEvent::Finished {
            job: guard.encode(),
            status: FinishStatus::Completed,
            outcome: "Completed".to_string(),
            output: None,
        });
        assert!(app.guard_retry.is_none());
    }

    #[test]
    fn pack_options_carry_a_trimmed_steam_guard_code() {
        let mut app = test_app("guard-options");
        app.login.username = "alice".to_string();
        app.login.password = "secret".to_string();
        app.login.steam_guard_code = "  ABCDE  ".to_string();
        let options = app.pack_options().unwrap();
        assert_eq!(options.steam_guard_code.as_deref(), Some("ABCDE"));
    }

    #[test]
    fn a_finished_qr_login_selects_depotdownloader_and_is_saved() {
        let mut app = test_app("qr-login");
        app.login.password = "old".to_string();
        let (sender, receiver) = mpsc::channel();
        app.qr_login = Some(QrLogin {
            receiver,
            cancel: CancellationToken::new(),
            code: None,
        });
        app.tab = Tab::Settings;
        let context = egui::Context::default();
        let _ = context.run(egui::RawInput::default(), |context| app.draw(context));
        assert!(app.qr_login.is_some());

        sender
            .send(QrMessage::Finished(Ok("alice".to_string())))
            .unwrap();
        drop(sender);
        let _ = context.run(egui::RawInput::default(), |context| app.draw(context));
        assert!(app.qr_login.is_none());
        let options = app.pack_options().unwrap();
        assert_eq!(options.downloader_kind, DownloaderKind::DepotDownloader);
        assert!(options.credentials.qr_session && options.credentials.password.is_none());
        let saved = CredentialStore::new(&app.paths)
            .load(&app.settings.key)
            .unwrap()
            .unwrap();
        assert!(saved.qr_session);

        app.downloader_kind = DownloaderKind::SteamCmd;
        assert!(app.pack_options().is_err());
        app.login.password = "typed".to_string();
        assert!(!app.pack_options().unwrap().credentials.qr_session);
    }

    #[test]
    fn all_supported_systems_become_separate_jobs() {
        let mut app = test_app("all-platforms");
        app.game_queue.push(GameJob::new(Platform::Linux64, "10"));
        let (sender, receiver) = mpsc::channel();
        app.platform_lookup = Some(PlatformLookup {
            form: GameForm {
                appid: "10".to_string(),
                platform: None,
                ..GameForm::default()
            },
            receiver,
        });
        app.poll_platform_lookup();
        assert!(app.platform_lookup.is_some());
        sender
            .send(Ok(vec![Platform::Win64, Platform::Linux64, Platform::Mac]))
            .unwrap();
        app.poll_platform_lookup();
        assert!(app.platform_lookup.is_none());
        let queued: Vec<_> = app
            .game_queue
            .jobs()
            .iter()
            .map(|job| job.platform)
            .collect();
        // Linux was already queued.
        assert_eq!(queued, [Platform::Linux64, Platform::Win64, Platform::Mac]);
    }

    #[test]
    fn unsaved_settings_are_noticed_until_saved_or_discarded() {
        let mut app = test_app("settings-unsaved");
        assert!(!app.has_unsaved_settings());
        let default_work = app.paths.work_dir.clone();
        let chosen = app.paths.config_dir.join("chosen");
        app.work_dir_text = chosen.display().to_string();
        app.downloader_kind = DownloaderKind::DepotDownloader;
        assert!(app.has_unsaved_settings());
        app.discard_settings();
        assert!(!app.has_unsaved_settings());
        assert_eq!(app.downloader_kind, DownloaderKind::SteamCmd);

        app.work_dir_text = "relative".to_string();
        app.save_settings();
        assert!(app.error.take().is_some() && app.has_unsaved_settings());

        app.work_dir_text = chosen.display().to_string();
        app.downloader_kind = DownloaderKind::DepotDownloader;
        app.save_settings();
        assert!(!app.has_unsaved_settings());
        assert_eq!(app.paths.work_dir, chosen);
        let loaded = Settings::load(&app.paths);
        assert_eq!(loaded.downloader, Some(DownloaderKind::DepotDownloader));
        // Other choices do not save what is being edited.
        app.settings.uploader = "someone".to_string();
        app.settings.dark_mode = false;
        app.store_choice(|settings| settings.dark_mode = false);
        assert!(app.has_unsaved_settings());
        let loaded = Settings::load(&app.paths);
        assert!(!loaded.dark_mode && loaded.uploader.is_empty());
        app.work_dir_text.clear();
        app.save_settings();
        assert_eq!(app.paths.work_dir, default_work);
    }

    #[test]
    fn updates_found_by_a_check_can_be_queued() {
        let mut app = test_app("library-updates");
        let release = steam_press_core::template::Release {
            output_dir: &app.output_dir(),
            records_dir: &app.paths.releases_dir(),
            stem: "Game.Build.1.public",
            archive: "Game.Build.1.Win64.public",
            known_depots: &[],
            dlc_apps: &std::collections::BTreeMap::new(),
            delta_from: None,
        };
        std::fs::create_dir_all(release.output_dir.join(release.archive)).unwrap();
        let data = steam_press_core::template::TemplateData {
            game_name: "Game".to_string(),
            app_id: "10".to_string(),
            branch: "public".to_string(),
            os: "Win64".to_string(),
            build_id: "1".to_string(),
            ..Default::default()
        };
        steam_press_core::template::write_info_files(&release, Some(&data), false, None).unwrap();
        app.reload_library();
        assert_eq!(app.library.len(), 1);

        // Without the daily check, nothing starts on its own.
        app.poll_library();
        assert!(app.library_check.is_none());

        app.restore = Some(RestoreDialog::new(&app.library[0], &app.paths));
        app.library[0].systems[0].status = ArchiveStatus::Outdated;
        app.tab = Tab::Library;
        let context = egui::Context::default();
        let _ = context.run(egui::RawInput::default(), |context| app.draw(context));
        app.queue_updates(app.library[0].update_jobs());
        assert_eq!(app.game_queue.jobs(), [GameJob::new(Platform::Win64, "10")]);
        assert_eq!(app.tab, Tab::Pack);
    }

    #[test]
    fn library_sizes_are_readable() {
        assert_eq!(file_size(0), "");
        assert_eq!(file_size(1000), "1 MB");
        assert_eq!(file_size(96_084_305), "96 MB");
        assert_eq!(file_size(2_500_000_000), "2.50 GB");
    }

    #[test]
    fn a_disabled_updater_never_starts() {
        let mut app = test_app("updates-off");
        app.start_update_check(&egui::Context::default());
        assert_eq!(app.update.checking, updater::ENABLED);
    }

    #[test]
    fn finishing_a_cancelled_queue_marks_remaining_jobs() {
        let mut app = test_app("cancel-queue");
        app.game_queue.push(GameJob::new(Platform::Linux64, "30"));
        app.running = true;
        app.cancel_requested.store(true, Ordering::SeqCst);
        let (sender, receiver) = mpsc::channel();
        sender.send(WorkerEvent::Done).unwrap();
        app.receiver = Some(receiver);
        app.poll();
        assert_eq!(app.game_queue.entries()[0].status, EntryStatus::Cancelled);
        assert_eq!(app.stage, "Cancelled");
        assert!(app
            .log
            .iter()
            .any(|entry| entry.text.contains("Queue cancelled")));
    }

    #[test]
    fn log_is_capped_at_two_thousand_entries() {
        let mut app = test_app("log-cap");
        for index in 0..2100 {
            app.push_log(LogLevel::Info, format!("line {index}"));
        }
        assert_eq!(app.log.len(), 2000);
        assert_eq!(app.log[0].text, "line 100");
        assert_eq!(app.log[1999].text, "line 2099");
    }

    #[test]
    fn a_full_activity_log_renders_headlessly() {
        let mut app = test_app("log-render");
        for index in 0..2000 {
            app.push_log(LogLevel::Info, format!("downloader line {index}"));
        }
        let context = egui::Context::default();
        let _ = context.run(egui::RawInput::default(), |context| {
            app.draw(context);
        });
        assert_eq!(app.log.len(), 2000);
    }

    #[test]
    fn restores_queues_saved_in_the_config_dir() {
        let root =
            std::env::temp_dir().join(format!("steam-press-gui-restore-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let paths = Paths::under(&root);
        paths.ensure().unwrap();
        steam_press_core::queue::save_game_queue(
            paths.config_dir.join("queue.sspq"),
            &[GameJob::new(Platform::Linux64, "2379780")],
        )
        .unwrap();
        steam_press_core::queue::save_workshop_queue(
            paths.config_dir.join("queue.sswq"),
            &[WorkshopJob::new("730", "123456")],
        )
        .unwrap();

        let app = SteamPressApp::for_tests(&root);
        assert_eq!(app.game_queue.len(), 1);
        assert_eq!(app.workshop_queue.len(), 1);
        assert_eq!(app.game_queue.entries()[0].job.appid, "2379780");
    }

    #[test]
    fn persists_queue_changes_to_the_configured_file() {
        let mut app = test_app("queue-persist");
        app.game_queue
            .push(GameJob::new(Platform::Linux64, "2379780"));
        app.workshop_queue.push(WorkshopJob::new("730", "42"));
        app.persist_queues();
        let games = steam_press_core::queue::load_game_queue(&app.queue_io_path).unwrap();
        let workshop = steam_press_core::queue::load_workshop_queue(&app.workshop_io_path).unwrap();
        assert_eq!(games.jobs.len(), 1);
        assert_eq!(workshop.jobs.len(), 1);
    }

    #[test]
    fn search_results_render_in_the_library() {
        let mut app = test_app("search-results");
        app.game_search = "balatro".to_string();
        app.game_search_results = vec![StoreSearchItem {
            appid: "2379780".to_string(),
            name: "Balatro".to_string(),
        }];
        app.game_search_error = Some("No games found.".to_string());
        let context = egui::Context::default();
        let _ = context.run(egui::RawInput::default(), |context| {
            app.draw(context);
        });
        assert_eq!(app.game_search_results.len(), 1);
    }

    #[test]
    fn update_card_renders_with_an_available_update() {
        let mut app = test_app("update-card");
        app.update.available = Some(AvailableUpdate {
            version: "0.4.1".to_string(),
            tag: "gui-v0.4.1".to_string(),
            archive_url: "https://example.com/gui.tar.gz".to_string(),
            checksum_url: "https://example.com/gui.tar.gz.sha256".to_string(),
        });
        app.update.message = Some("A new version is available.".to_string());
        app.tab = Tab::Settings;
        let context = egui::Context::default();
        let _ = context.run(egui::RawInput::default(), |context| {
            app.draw(context);
        });
        assert!(app.update.available.is_some());
    }

    #[test]
    fn backups_of_installed_games_always_report_how_they_ended() {
        let mut app = test_app("installed");
        let game = InstalledGame {
            appid: "10".to_string(),
            name: "Game".to_string(),
            branch: "public".to_string(),
            build_id: "1".to_string(),
            folder: app.paths.work_dir.join("missing"),
            size: 1,
            archive: ArchiveState::Missing,
            update_pending: true,
            blocked: None,
        };
        app.installed = vec![game];
        app.tab = Tab::Installed;
        let context = egui::Context::default();
        let _ = context.run(egui::RawInput::default(), |context| app.draw(context));

        for (status, outcome) in [
            (FinishStatus::Failed, "modified"),
            (FinishStatus::Cancelled, "Cancelled"),
        ] {
            app.handle_event(PackEvent::Stage {
                job: format!("{BACKUP_JOB}10"),
                stage: Stage::Verify,
                message: "Copying".to_string(),
            });
            assert_eq!(app.installed_status["10"], EntryStatus::Running);
            app.handle_event(PackEvent::Finished {
                job: format!("{BACKUP_JOB}10"),
                status,
                outcome: outcome.to_string(),
                output: None,
            });
            assert_ne!(app.installed_status["10"], EntryStatus::Running);
            assert_eq!(app.history[0].label(), "Game · installed copy");
        }
        let _ = context.run(egui::RawInput::default(), |context| app.draw(context));
    }

    #[test]
    fn every_tab_renders_headlessly() {
        let mut app = test_app("headless");
        app.game_queue
            .push(GameJob::new(Platform::Linux64, "2379780"));
        app.push_log(LogLevel::Step, "Download - test content");
        let context = egui::Context::default();
        for tab in [
            Tab::Library,
            Tab::Installed,
            Tab::Pack,
            Tab::Workshop,
            Tab::History,
            Tab::Depots,
            Tab::Settings,
        ] {
            app.tab = tab;
            let _ = context.run(egui::RawInput::default(), |context| {
                app.draw(context);
            });
        }
    }
}
