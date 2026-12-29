mod commands;
mod support;

use clap::{Parser, Subcommand, ValueEnum};
use std::path::PathBuf;
use std::process::ExitCode;

use steam_press_core::downloader::DownloaderKind;
use steam_press_core::Platform;

#[derive(Debug, Parser)]
#[command(
    name = "steam-press",
    version,
    about = "Packing tool for Steam games",
    long_about = "Steam Press downloads Steam depots and prepares clean, compressed release archives."
)]
pub struct Cli {
    /// Configuration directory (defaults to the XDG config directory).
    #[arg(long, global = true, value_name = "DIR")]
    pub config_dir: Option<PathBuf>,
    /// Working directory for downloads (defaults to ~/SteamPress).
    #[arg(long, global = true, value_name = "DIR")]
    pub work_dir: Option<PathBuf>,
    /// Output directory for archives.
    #[arg(long, global = true, value_name = "DIR")]
    pub output: Option<PathBuf>,
    /// Print downloader and compressor output.
    #[arg(short, long, global = true)]
    pub verbose: bool,
    /// Print a machine-readable JSON document.
    #[arg(long, global = true)]
    pub json: bool,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Check tools, directories and depot data.
    Doctor,
    /// Save Steam credentials in the local encrypted vault.
    Login(LoginArgs),
    /// Show Steam metadata for an app.
    Info(InfoArgs),
    /// Search the Steam store by game name.
    Search(SearchArgs),
    /// Manage game queue files.
    Queue {
        #[command(subcommand)]
        action: QueueAction,
    },
    /// Download and pack games.
    Pack(PackArgs),
    /// Generate manifests and an archive from a local installation.
    Import(ImportArgs),
    /// Compare two builds and create an update archive.
    Diff(DiffArgs),
    /// Create, apply, inspect, or convert sequential XDelta3 patch chains.
    Delta {
        #[command(subcommand)]
        action: DeltaAction,
    },
    /// Download and pack workshop items.
    Workshop {
        #[command(subcommand)]
        action: WorkshopAction,
    },
    /// Synchronize or inspect depot names.
    Depots {
        #[command(subcommand)]
        action: DepotsAction,
    },
    /// List archived games and check Steam for newer builds.
    Library {
        #[command(subcommand)]
        action: LibraryAction,
    },
    /// Put an archived game back into a Steam library.
    Restore(RestoreArgs),
    /// Render release notes.
    Template {
        #[command(subcommand)]
        action: TemplateAction,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum DownloaderArg {
    Steamcmd,
    Depotdownloader,
}

impl From<DownloaderArg> for DownloaderKind {
    fn from(value: DownloaderArg) -> Self {
        match value {
            DownloaderArg::Steamcmd => Self::SteamCmd,
            DownloaderArg::Depotdownloader => Self::DepotDownloader,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum OsArg {
    Win64,
    Win32,
    Lin64,
    Lin32,
    Macos,
}

impl From<OsArg> for Platform {
    fn from(value: OsArg) -> Self {
        match value {
            OsArg::Win64 => Platform::Win64,
            OsArg::Win32 => Platform::Win32,
            OsArg::Lin64 => Platform::Linux64,
            OsArg::Lin32 => Platform::Linux32,
            OsArg::Macos => Platform::Mac,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum OsSelection {
    Win64,
    Win32,
    Lin64,
    Lin32,
    Macos,
    /// One build for each system the game supports.
    All,
}

impl OsSelection {
    pub fn platforms(
        self,
        appid: &str,
        lookup: &steam_press_core::downloader::steamcmd::Lookup,
    ) -> Result<Vec<Platform>, String> {
        Ok(vec![match self {
            Self::Win64 => Platform::Win64,
            Self::Win32 => Platform::Win32,
            Self::Lin64 => Platform::Linux64,
            Self::Lin32 => Platform::Linux32,
            Self::Macos => Platform::Mac,
            Self::All => return steam_press_core::steam::fetch_platforms(appid, lookup),
        }])
    }
}

#[derive(Debug, clap::Args)]
pub struct LoginArgs {
    #[arg(long)]
    pub username: Option<String>,
    /// Read the password from standard input instead of prompting.
    #[arg(long)]
    pub password_stdin: bool,
    /// Sign in by scanning a QR code with the Steam mobile app. No password is
    /// stored; downloads then use DepotDownloader.
    #[arg(long, conflicts_with_all = ["username", "password_stdin"])]
    pub qr: bool,
    /// Sign SteamCMD in with the saved account, for the games whose builds Steam
    /// does not publish. SteamCMD asks for the password; it is not stored here.
    #[arg(long, conflicts_with_all = ["username", "password_stdin", "qr"])]
    pub steamcmd: bool,
}

#[derive(Debug, clap::Args)]
pub struct InfoArgs {
    pub appid: String,
    #[arg(long, default_value = "public")]
    pub branch: String,
}

#[derive(Debug, clap::Args)]
pub struct SearchArgs {
    /// Game name to search for.
    pub term: String,
}

#[derive(Debug, Subcommand)]
pub enum QueueAction {
    List {
        #[arg(long)]
        file: Option<PathBuf>,
    },
    Add {
        appid: String,
        /// System to queue; `all` adds one job per supported system.
        #[arg(long, value_enum, default_value = "lin64")]
        os: OsSelection,
        #[arg(long, default_value = "public")]
        branch: String,
        #[arg(long)]
        branch_password: Option<String>,
        #[arg(long)]
        file: Option<PathBuf>,
    },
    Remove {
        index: usize,
        #[arg(long)]
        file: Option<PathBuf>,
    },
    Move {
        from: usize,
        to: usize,
        #[arg(long)]
        file: Option<PathBuf>,
    },
    Clear {
        #[arg(long)]
        file: Option<PathBuf>,
    },
    Import {
        source: PathBuf,
        #[arg(long)]
        file: Option<PathBuf>,
    },
    Export {
        destination: PathBuf,
        #[arg(long)]
        file: Option<PathBuf>,
    },
}

#[derive(Debug, clap::Args)]
pub struct PackArgs {
    #[arg(long = "queue", value_name = "FILE")]
    pub queue_files: Vec<PathBuf>,
    #[arg(long)]
    pub appid: Option<String>,
    /// System to pack; `all` makes one archive per supported system.
    #[arg(long, value_enum, default_value = "lin64")]
    pub os: OsSelection,
    #[arg(long, default_value = "public")]
    pub branch: String,
    #[arg(long)]
    pub branch_password: Option<String>,
    #[arg(long, value_enum)]
    pub downloader: Option<DownloaderArg>,
    /// `7z`, `rar` or `none`.
    #[arg(long)]
    pub compressor: Option<String>,
    #[arg(long)]
    pub no_compress: bool,
    #[arg(long)]
    pub dry_run: bool,
    /// Do not look for DLC published as separate apps.
    #[arg(long)]
    pub no_dlc: bool,
    /// Delete any previous work directory instead of resuming it.
    #[arg(long)]
    pub fresh: bool,
    #[arg(long)]
    pub anonymous: bool,
    /// Steam Guard code from the email or the authenticator app.
    #[arg(long)]
    pub steam_guard_code: Option<String>,
    /// Store as an XDelta patch against the latest archived build when one exists.
    #[arg(long)]
    pub delta: bool,
    /// Pull Steam patch notes into the generated release info files.
    #[arg(long, conflicts_with = "no_patch_notes")]
    pub patch_notes: bool,
    /// Do not pull Steam patch notes into the generated release info files.
    #[arg(long, conflicts_with = "patch_notes")]
    pub no_patch_notes: bool,
}

#[derive(Debug, clap::Args)]
pub struct ImportArgs {
    /// Installed game folder in a Steam library (steamapps/common/<game>).
    /// Found from the App ID when omitted.
    pub path: Option<PathBuf>,
    #[arg(long)]
    pub appid: String,
    /// Branch it is installed from; read from Steam when omitted.
    #[arg(long)]
    pub branch: Option<String>,
    /// Platform of the build; detected from its executables by default.
    #[arg(long, value_enum)]
    pub os: Option<OsArg>,
    #[arg(long)]
    pub name: Option<String>,
    /// Additional directory holding depot manifests (repeatable).
    #[arg(long, value_name = "DIR")]
    pub depotcache: Vec<PathBuf>,
    #[arg(long)]
    pub compressor: Option<String>,
    #[arg(long)]
    pub no_compress: bool,
    #[arg(long)]
    pub fresh: bool,
    /// Store as an XDelta patch against the latest archived build when one exists.
    #[arg(long)]
    pub delta: bool,
    /// Pull Steam patch notes into the generated release info files.
    #[arg(long, conflicts_with = "no_patch_notes")]
    pub patch_notes: bool,
    /// Do not pull Steam patch notes into the generated release info files.
    #[arg(long, conflicts_with = "patch_notes")]
    pub no_patch_notes: bool,
}

#[derive(Debug, clap::Args)]
pub struct RestoreArgs {
    /// App ID of an archived game, or path of a .7z or .rar archive.
    pub target: String,
    /// System to restore, when the game was archived for several.
    #[arg(long, value_enum)]
    pub os: Option<OsArg>,
    #[arg(long, default_value = "public")]
    pub branch: String,
    /// Specific build ID to restore from the archive chain (latest by default).
    #[arg(long, value_name = "BUILD")]
    pub build: Option<String>,
    /// Steam library to use, when there are several.
    #[arg(long, value_name = "DIR")]
    pub library: Option<PathBuf>,
    /// Password, when it is not the one of the settings.
    #[arg(long)]
    pub password: Option<String>,
    /// Folder Steam uses for the game, when the archive does not tell.
    #[arg(long, value_name = "NAME")]
    pub install_dir: Option<String>,
    /// Do not ask for confirmation.
    #[arg(short, long)]
    pub yes: bool,
}

#[derive(Debug, clap::Args)]
pub struct DiffArgs {
    /// Directory containing the old build.
    pub old: PathBuf,
    /// Directory containing the new build.
    pub new: PathBuf,
    /// Also create an archive containing added and modified files.
    #[arg(long)]
    pub archive: bool,
    /// Create a per-file XDelta3 patch archive instead of copying full modified files.
    #[arg(long)]
    pub xdelta: bool,
    #[arg(long)]
    pub stem: Option<String>,
    #[arg(long)]
    pub compressor: Option<String>,
    #[arg(long)]
    pub no_compress: bool,
}

#[derive(Debug, Subcommand)]
pub enum DeltaAction {
    /// Create a per-file XDelta3 patch archive from two build directories.
    Create {
        /// Directory containing the old (base) build.
        old: PathBuf,
        /// Directory containing the new (target) build.
        new: PathBuf,
        /// Output archive stem (without compressor extension).
        #[arg(long)]
        stem: Option<String>,
        #[arg(long)]
        compressor: Option<String>,
        #[arg(long)]
        no_compress: bool,
    },
    /// Apply one or more sequential XDelta3 patches onto a base directory or archive.
    Apply {
        /// Base build directory or full archive (.7z / .rar).
        base: PathBuf,
        /// Patch directories or .xdelta archives to apply in order.
        #[arg(required = true)]
        patches: Vec<PathBuf>,
        /// Destination directory for the reconstructed build.
        #[arg(long = "into", value_name = "DIR")]
        into: PathBuf,
        /// Archive password, when different from settings.
        #[arg(long)]
        password: Option<String>,
        /// Verify the reconstructed files against Steam depot manifests.
        #[arg(long)]
        verify: bool,
    },
    /// Progressively convert full archives into a sequential XDelta3 chain starting from a base build.
    Chain {
        /// App ID of an archived game, or path to a game archive folder.
        target: String,
        /// Starting base build ID (defaults to the oldest full archive).
        #[arg(long, value_name = "BUILD")]
        base: Option<String>,
        /// System to convert, when the game has archives for several.
        #[arg(long, value_enum)]
        os: Option<OsArg>,
        /// Branch to convert (defaults to public when using an App ID).
        #[arg(long)]
        branch: Option<String>,
        /// Archive password, when different from settings.
        #[arg(long)]
        password: Option<String>,
        /// Delete each replaced full archive after verifying the delta round-trip.
        #[arg(long)]
        prune: bool,
    },
    /// Show the archived builds and XDelta patch chain for a game or patch archive.
    Info {
        /// App ID, game archive folder, or path to a .xdelta archive.
        target: String,
        /// Filter by system.
        #[arg(long, value_enum)]
        os: Option<OsArg>,
        /// Filter by branch.
        #[arg(long)]
        branch: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum WorkshopAction {
    Add {
        appid: String,
        workshop_id: String,
        #[arg(long)]
        file: Option<PathBuf>,
    },
    List {
        #[arg(long)]
        file: Option<PathBuf>,
    },
    Import {
        source: PathBuf,
        #[arg(long)]
        file: Option<PathBuf>,
    },
    Export {
        destination: PathBuf,
        #[arg(long)]
        file: Option<PathBuf>,
    },
    Run {
        #[arg(long = "queue", value_name = "FILE")]
        queue_files: Vec<PathBuf>,
        #[arg(long, value_enum)]
        downloader: Option<DownloaderArg>,
        #[arg(long)]
        compressor: Option<String>,
        #[arg(long)]
        no_compress: bool,
        #[arg(long)]
        anonymous: bool,
        /// Steam Guard code from the email or the authenticator app.
        #[arg(long)]
        steam_guard_code: Option<String>,
    },
}

#[derive(Debug, Clone, Subcommand)]
pub enum LibraryAction {
    /// Show the archived games and the result of the last check.
    List,
    /// Ask Steam whether the archived games changed.
    Check,
    /// Show the games installed by Steam, and which are archived.
    Installed,
    /// Unpack archives aside and compare every file with Steam's manifests.
    /// Also reads the archives of steam-clean-backup.sh.
    Verify {
        /// App ID or path of a .7z or .rar archive; every game by default.
        target: Option<String>,
        /// Password, when it is not the one of the settings.
        #[arg(long)]
        password: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum DepotsAction {
    Sync,
    Lookup {
        depot_id: String,
    },
    List {
        #[arg(long)]
        search: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum TemplateAction {
    Render {
        /// JSON file containing a TemplateData object.
        job: PathBuf,
        template: PathBuf,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let json = cli.json;
    match commands::dispatch(cli) {
        Ok(code) => code,
        Err(message) => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "schemaVersion": commands::JSON_SCHEMA_VERSION,
                        "ok": false,
                        "error": message
                    })
                );
            } else {
                eprintln!("steam-press : {message}");
            }
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
        let matches = Cli::try_parse_from(["steam-press", "depots", "lookup", "10"]).unwrap();
        assert!(matches!(matches.command, Command::Depots { .. }));
    }

    #[test]
    fn unknown_commands_use_the_usage_exit_code() {
        let error = Cli::try_parse_from(["steam-press", "not-a-command"]).unwrap_err();
        assert_eq!(error.exit_code(), 2);
    }

    #[test]
    fn search_takes_a_game_name() {
        let matches =
            Cli::try_parse_from(["steam-press", "search", "half-life", "--json"]).unwrap();
        assert!(matches.json);
        match matches.command {
            Command::Search(args) => {
                assert_eq!(args.term, "half-life");
            }
            _ => panic!("expected search"),
        }
    }

    #[test]
    fn pack_defaults_to_linux64() {
        let matches = Cli::try_parse_from(["steam-press", "pack", "--appid", "10"]).unwrap();
        match matches.command {
            Command::Pack(args) => {
                assert_eq!(args.os, OsSelection::Lin64);
                assert_eq!(args.branch, "public");
            }
            _ => panic!("expected pack"),
        }
    }

    #[test]
    fn pack_accepts_every_system_at_once() {
        let matches =
            Cli::try_parse_from(["steam-press", "pack", "--appid", "10", "--os", "all"]).unwrap();
        match matches.command {
            Command::Pack(args) => assert_eq!(args.os, OsSelection::All),
            _ => panic!("expected pack"),
        }
    }
}
