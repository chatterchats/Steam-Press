//! Steam app metadata from `api.steamcmd.net` and the public store API.

use crate::downloader::steamcmd::{self, Lookup};
use crate::platform::Platform;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const INFO_URL: &str = "https://api.steamcmd.net/v1/info";
const STORE_URL: &str = "https://store.steampowered.com/api/appdetails";
const SEARCH_URL: &str = "https://store.steampowered.com/api/storesearch";
const NEWS_URL: &str = "https://api.steampowered.com/ISteamNews/GetNewsForApp/v2/";
const USER_AGENT: &str = "SteamPress/0.5";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DepotEntry {
    pub depot_id: String,
    pub name: String,
    pub manifest_id: String,
    pub dlc_appid: Option<String>,
    pub size_bytes: Option<u64>,
    pub shared_owner: Option<String>,
    #[serde(default)]
    pub os_list: Option<String>,
    #[serde(default)]
    pub os_arch: Option<String>,
    #[serde(default)]
    pub language: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppInfo {
    pub appid: String,
    pub name: String,
    pub install_dir: Option<String>,
    pub build_id: String,
    pub build_time: Option<DateTime<Utc>>,
    pub depots: Vec<DepotEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreSearchItem {
    pub appid: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreInfo {
    pub name: String,
    pub short_description: String,
    pub website: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PatchNotes {
    pub title: String,
    pub url: String,
    pub date: Option<DateTime<Utc>>,
    pub contents: String,
}

fn client() -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .map_err(|error| format!("HTTP client failed: {error}"))
}

/// Checks that the Steam Web API is reachable. Used by `doctor`; failures are
/// reported as a diagnostic, not as a hard error.
pub fn check_network() -> Result<(), String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(8))
        .build()
        .map_err(|error| format!("HTTP client failed: {error}"))?;
    let response = client
        .get("https://api.steampowered.com/ISteamWebAPIUtil/GetServerInfo/v1/")
        .header(reqwest::header::USER_AGENT, USER_AGENT)
        .send()
        .map_err(|error| format!("Steam network check failed: {error}"))?;
    if response.status().is_success() {
        Ok(())
    } else {
        Err(format!("Steam network check: HTTP {}", response.status()))
    }
}

/// Waits before each new attempt when the service limits requests.
const RETRY_DELAYS: [u64; 3] = [3, 8, 20];

/// Packing every system of a game reads the same metadata several times in a
/// row. Short enough for a new build to be noticed.
const APP_INFO_LIFETIME: Duration = Duration::from_secs(60);

static APP_INFO: Mutex<Option<HashMap<String, (Instant, String)>>> = Mutex::new(None);

fn app_info_text(appid: &str, lookup: &Lookup) -> Result<String, StateError> {
    if let Ok(mut cache) = APP_INFO.lock() {
        let cache = cache.get_or_insert_default();
        cache.retain(|_, (fetched, _)| fetched.elapsed() < APP_INFO_LIFETIME);
        if let Some((_, text)) = cache.get(appid) {
            return Ok(text.clone());
        }
    }
    let text = complete_app_info(appid, get_text(&format!("{INFO_URL}/{appid}"))?, || {
        steamcmd::app_info(lookup, appid)
    });
    if let Ok(mut cache) = APP_INFO.lock() {
        let entry = (Instant::now(), text.clone());
        cache
            .get_or_insert_default()
            .insert(appid.to_string(), entry);
    }
    Ok(text)
}

/// Why the builds of an app are unknown, kept next to its public metadata.
const LOOKUP_ERROR: &str = "_steam_press_error";

/// The public service has no builds or depots for some apps. SteamCMD does.
fn complete_app_info(
    appid: &str,
    text: String,
    lookup: impl FnOnce() -> Result<Value, String>,
) -> String {
    let Ok(mut app) = app_object(appid, &text) else {
        return text;
    };
    if app.pointer("/depots/branches").is_some() {
        return text;
    }
    match lookup() {
        Ok(found) => app = found,
        Err(error) => app[LOOKUP_ERROR] = Value::String(error),
    }
    serde_json::json!({"status": "success", "data": {appid: app}}).to_string()
}

fn get_text(url: &str) -> Result<String, StateError> {
    let client = client().map_err(StateError::Unreachable)?;
    let mut delays = RETRY_DELAYS.iter();
    let response = loop {
        let response = client
            .get(url)
            .header(reqwest::header::USER_AGENT, USER_AGENT)
            .send()
            .map_err(|error| StateError::Unreachable(format!("Steam request failed: {error}")))?;
        if response.status() != reqwest::StatusCode::TOO_MANY_REQUESTS {
            break response;
        }
        let Some(delay) = delays.next() else {
            return Err(StateError::Unreachable(
                "the Steam metadata service is limiting requests; wait a minute and try again"
                    .to_string(),
            ));
        };
        std::thread::sleep(Duration::from_secs(*delay));
    };
    if !response.status().is_success() {
        let status = response.status();
        let message = format!("Steam returned HTTP {status}");
        // A client error is about this app; the others may be fine.
        return Err(if status.is_client_error() {
            StateError::Invalid(message)
        } else {
            StateError::Unreachable(message)
        });
    }
    response
        .text()
        .map_err(|error| StateError::Unreachable(format!("unreadable Steam response: {error}")))
}

fn number_or_string(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn depot_config_field(depot: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    depot
        .get("config")
        .and_then(|config| config.get(key))
        .and_then(number_or_string)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn app_object(appid: &str, json: &str) -> Result<Value, String> {
    let mut root: Value =
        serde_json::from_str(json).map_err(|error| format!("invalid appinfo JSON: {error}"))?;

    if let Some(status) = root.get("status").and_then(Value::as_str) {
        if status != "success" {
            return Err(format!("appinfo indisponible pour {appid}"));
        }
    }

    root.get_mut("data")
        .and_then(|data| data.get_mut(appid))
        .map(Value::take)
        .ok_or_else(|| format!("no appinfo data for {appid}"))
}

/// Everything Steam publishes about an app.
pub(crate) fn fetch_app(appid: &str, lookup: &Lookup) -> Result<Value, String> {
    app_object(appid, &app_info_text(appid, lookup)?)
}

/// Games can have hundreds of DLC, whose list of depots seldom changes.
const DLC_LIFETIME: Duration = Duration::from_secs(60 * 60);

static DLC_INFO: Mutex<Option<HashMap<String, (Instant, Value)>>> = Mutex::new(None);

/// Public metadata of a DLC. Most have no depots, which is not worth asking
/// SteamCMD about.
pub(crate) fn fetch_dlc(appid: &str) -> Result<Value, StateError> {
    if let Ok(mut cache) = DLC_INFO.lock() {
        let cache = cache.get_or_insert_default();
        cache.retain(|_, (fetched, _)| fetched.elapsed() < DLC_LIFETIME);
        if let Some((_, app)) = cache.get(appid) {
            return Ok(app.clone());
        }
    }
    // Requests are spread to stay clear of the service's limit.
    std::thread::sleep(Duration::from_millis(300));
    let text = get_text(&format!("{INFO_URL}/{appid}"))?;
    let app = app_object(appid, &text).map_err(StateError::Invalid)?;
    if let Ok(mut cache) = DLC_INFO.lock() {
        let entry = (Instant::now(), app.clone());
        cache
            .get_or_insert_default()
            .insert(appid.to_string(), entry);
    }
    Ok(app)
}

/// Manifest of every depot of an app in a branch, or in the public one.
pub(crate) fn depot_manifests(app: &Value, branch: &str) -> BTreeMap<String, String> {
    let depots = app.get("depots").and_then(Value::as_object);
    depots
        .into_iter()
        .flatten()
        .filter_map(|(depot_id, depot)| {
            let manifests = depot.get("manifests")?;
            let manifest = manifests.get(branch).or_else(|| manifests.get("public"))?;
            Some((depot_id.clone(), number_or_string(manifest.get("gid")?)?))
        })
        .collect()
}

/// Splits an `oslist` value.
fn systems(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_str)
        .unwrap_or_default()
        .split(',')
        .map(|system| system.trim().to_ascii_lowercase())
        .filter(|system| !system.is_empty())
        .collect()
}

/// Steamworks redistributables belong to app 228980, whichever game brings them.
pub const REDIST_APPID: &str = "228980";

pub fn is_redistributable(depot_id: &str) -> bool {
    depot_id
        .parse()
        .is_ok_and(|id: u64| (228_980..=229_099).contains(&id))
}

/// What a branch currently contains.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchState {
    pub build_id: String,
    pub depots: BTreeMap<String, DepotState>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DepotState {
    /// Empty for a depot shared by another app.
    pub manifest_id: String,
    /// Empty when the depot is for every system.
    pub systems: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StateError {
    /// The service did not answer, so other requests would fail too.
    Unreachable(String),
    Invalid(String),
}

impl From<StateError> for String {
    fn from(error: StateError) -> Self {
        error.to_string()
    }
}

impl fmt::Display for StateError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (Self::Unreachable(message) | Self::Invalid(message)) = self;
        formatter.write_str(message)
    }
}

pub fn parse_branch_state(appid: &str, branch: &str, json: &str) -> Result<BranchState, String> {
    let app = app_object(appid, json)?;
    let build_id = app
        .get("depots")
        .and_then(|depots| depots.get("branches")?.get(branch)?.get("buildid"))
        .and_then(number_or_string)
        .filter(|build| !build.is_empty())
        .ok_or_else(|| match app.get(LOOKUP_ERROR).and_then(Value::as_str) {
            Some(error) => format!(
                "the public metadata of {appid} has no build, and SteamCMD could not \
                 provide it: {error}"
            ),
            None => format!("the branch {branch} does not exist"),
        })?;
    let depots = app
        .get("depots")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter(|(depot_id, _)| depot_id.parse::<u64>().is_ok())
        .map(|(depot_id, depot)| {
            let state = DepotState {
                manifest_id: depot
                    .get("manifests")
                    .and_then(|manifests| manifests.get(branch).or_else(|| manifests.get("public")))
                    .and_then(|manifest| manifest.get("gid"))
                    .and_then(number_or_string)
                    .unwrap_or_default(),
                systems: systems(depot.pointer("/config/oslist")),
            };
            (depot_id.clone(), state)
        })
        .collect();
    Ok(BranchState { build_id, depots })
}

pub fn fetch_branch_state(
    appid: &str,
    branch: &str,
    lookup: &Lookup,
) -> Result<BranchState, StateError> {
    let text = app_info_text(appid, lookup)?;
    parse_branch_state(appid, branch, &text).map_err(StateError::Invalid)
}

/// One build per operating system the app supports: 64-bit when there is one.
pub fn parse_platforms(appid: &str, json: &str) -> Result<Vec<Platform>, String> {
    let app = app_object(appid, json)?;
    // (systems, architecture) of the depots that depend on them.
    let depots: Vec<(Vec<String>, String)> = app
        .get("depots")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter(|(depot_id, _)| depot_id.parse::<u64>().is_ok())
        .filter_map(|(_, depot)| {
            let config = depot.get("config")?;
            let arch = config.get("osarch").and_then(number_or_string);
            Some((systems(config.get("oslist")), arch.unwrap_or_default()))
        })
        .collect();

    let mut supported = systems(app.pointer("/common/oslist"));
    if supported.is_empty() {
        // Tools and servers often only describe their depots.
        supported = depots.iter().flat_map(|depot| depot.0.clone()).collect();
    }
    let mut platforms = Vec::new();
    for (system, wide, narrow) in [
        ("windows", Platform::Win64, Platform::Win32),
        ("linux", Platform::Linux64, Platform::Linux32),
        ("macos", Platform::Mac, Platform::Mac),
    ] {
        if !supported.iter().any(|name| name == system) {
            continue;
        }
        let mut arches = depots
            .iter()
            .filter(|(systems, _)| systems.iter().any(|name| name == system))
            .map(|(_, arch)| arch.as_str())
            .peekable();
        let only_narrow = arches.peek().is_some() && arches.all(|arch| arch == "32");
        platforms.push(if only_narrow { narrow } else { wide });
    }
    if platforms.is_empty() {
        return Err(format!(
            "Steam does not say which systems {appid} supports; choose one"
        ));
    }
    Ok(platforms)
}

pub fn fetch_platforms(appid: &str, lookup: &Lookup) -> Result<Vec<Platform>, String> {
    let appid = appid.trim();
    parse_platforms(appid, &app_info_text(appid, lookup)?)
}

pub fn parse_app_info(appid: &str, branch: &str, json: &str) -> Result<AppInfo, String> {
    let app = app_object(appid, json)?;

    let name = app
        .pointer("/common/name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if name.is_empty() {
        return Err(format!("game name not found for {appid}"));
    }

    let install_dir = app
        .pointer("/config/installdir")
        .and_then(Value::as_str)
        .map(str::to_string);

    let depots_object = app.get("depots");
    let branch_object = depots_object
        .and_then(|depots| depots.get("branches"))
        .and_then(|branches| branches.get(branch));

    let build_id = branch_object
        .and_then(|branch| branch.get("buildid"))
        .and_then(number_or_string)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "Unknown".to_string());

    let build_time = branch_object
        .and_then(|branch| branch.get("timeupdated"))
        .and_then(number_or_string)
        .and_then(|seconds| seconds.parse::<i64>().ok())
        .and_then(|seconds| DateTime::from_timestamp(seconds, 0));

    let shared = app
        .get("shareddepots")
        .or_else(|| depots_object.and_then(|depots| depots.get("shareddepots")))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let mut depots = Vec::new();
    if let Some(depots_object) = depots_object.and_then(Value::as_object) {
        for (depot_id, depot) in depots_object {
            if depot_id.eq_ignore_ascii_case("branches")
                || depot_id.eq_ignore_ascii_case("shareddepots")
                || depot_id.parse::<u64>().is_err()
            {
                continue;
            }
            let Some(depot_object) = depot.as_object() else {
                continue;
            };
            let manifest = depot_object
                .get("manifests")
                .and_then(|manifests| manifests.get(branch).or_else(|| manifests.get("public")));
            let manifest_id = manifest
                .and_then(|manifest| manifest.get("gid"))
                .and_then(number_or_string)
                .unwrap_or_default();
            if manifest_id.is_empty() {
                continue;
            }
            depots.push(DepotEntry {
                depot_id: depot_id.clone(),
                name: depot_object
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                manifest_id,
                dlc_appid: depot_object.get("dlcappid").and_then(number_or_string),
                size_bytes: manifest
                    .and_then(|manifest| manifest.get("size"))
                    .and_then(number_or_string)
                    .and_then(|size| size.parse::<u64>().ok()),
                shared_owner: shared
                    .get(depot_id)
                    .and_then(number_or_string)
                    .filter(|owner| !owner.is_empty()),
                os_list: depot_config_field(depot_object, "oslist"),
                os_arch: depot_config_field(depot_object, "osarch"),
                language: depot_config_field(depot_object, "language"),
            });
        }
    }

    for (depot_id, owner) in &shared {
        if depots.iter().any(|depot| &depot.depot_id == depot_id) {
            continue;
        }
        let Some(owner) = number_or_string(owner).filter(|owner| !owner.is_empty()) else {
            continue;
        };
        let depot_object = depots_object
            .and_then(|depots| depots.get(depot_id))
            .and_then(Value::as_object);
        let manifest = depot_object
            .and_then(|depot| depot.get("manifests"))
            .and_then(|manifests| manifests.get(branch).or_else(|| manifests.get("public")));
        let manifest_id = manifest
            .and_then(|manifest| manifest.get("gid"))
            .and_then(number_or_string)
            .unwrap_or_default();
        if manifest_id.is_empty() {
            continue;
        }
        depots.push(DepotEntry {
            depot_id: depot_id.clone(),
            name: depot_object
                .and_then(|depot| depot.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            manifest_id,
            dlc_appid: depot_object
                .and_then(|depot| depot.get("dlcappid"))
                .and_then(number_or_string),
            size_bytes: manifest
                .and_then(|manifest| manifest.get("size"))
                .and_then(number_or_string)
                .and_then(|size| size.parse::<u64>().ok()),
            shared_owner: Some(owner),
            os_list: depot_object.and_then(|depot| depot_config_field(depot, "oslist")),
            os_arch: depot_object.and_then(|depot| depot_config_field(depot, "osarch")),
            language: depot_object.and_then(|depot| depot_config_field(depot, "language")),
        });
    }
    depots.sort_by_key(|depot| depot.depot_id.parse::<u64>().unwrap_or(u64::MAX));

    Ok(AppInfo {
        appid: appid.to_string(),
        name,
        install_dir,
        build_id,
        build_time,
        depots,
    })
}

pub fn fetch_app_info(appid: &str, branch: &str, lookup: &Lookup) -> Result<AppInfo, String> {
    let body = app_info_text(appid, lookup)?;
    parse_app_info(appid, branch, &body)
}

pub fn parse_app_name(appid: &str, json: &str) -> Result<String, String> {
    let root: Value =
        serde_json::from_str(json).map_err(|error| format!("invalid appinfo JSON: {error}"))?;
    if let Some(status) = root.get("status").and_then(Value::as_str) {
        if status != "success" {
            return Err(format!("appinfo unavailable for {appid}"));
        }
    }
    let name = root
        .get("data")
        .and_then(|data| data.get(appid))
        .and_then(|app| app.pointer("/common/name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| format!("app name not found for {appid}"))?;
    Ok(name.to_string())
}

pub fn fetch_app_name(appid: &str) -> Result<String, String> {
    let url = format!("{INFO_URL}/{appid}");
    let body = get_text(&url)?;
    parse_app_name(appid, &body)
}

/// Fetches Steam app names for unnamed DLC depots that are absent from `known`.
/// Network errors for individual DLCs are ignored so packing can continue.
pub fn resolve_dlc_names(
    depots: &[DepotEntry],
    known: &crate::depots::DepotNames,
) -> HashMap<String, String> {
    let mut names = HashMap::new();
    for depot in depots {
        if known.get(&depot.depot_id).is_some() || !depot.name.trim().is_empty() {
            continue;
        }
        let Some(dlc_appid) = depot.dlc_appid.as_deref().filter(|id| !id.is_empty()) else {
            continue;
        };
        if names.contains_key(dlc_appid) {
            continue;
        }
        if let Ok(name) = fetch_app_name(dlc_appid) {
            names.insert(dlc_appid.to_string(), name);
        }
    }
    names
}

pub fn parse_store_info(appid: &str, json: &str) -> Result<StoreInfo, String> {
    let root: Value =
        serde_json::from_str(json).map_err(|error| format!("invalid store JSON: {error}"))?;
    let app = root
        .get(appid)
        .ok_or_else(|| format!("no store data for {appid}"))?;
    if !app.get("success").and_then(Value::as_bool).unwrap_or(false) {
        return Err(format!("store entry unavailable for {appid}"));
    }
    let data = app
        .get("data")
        .ok_or_else(|| format!("empty store entry for {appid}"))?;
    Ok(StoreInfo {
        name: data
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        short_description: data
            .get("short_description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        website: data
            .get("website")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .map(normalize_https),
    })
}

pub fn fetch_store_info(appid: &str) -> Result<StoreInfo, String> {
    let url = format!("{STORE_URL}?appids={appid}");
    let body = get_text(&url)?;
    parse_store_info(appid, &body)
}

fn parse_news_item(item: &Value) -> Option<PatchNotes> {
    let title = item
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let contents = item
        .get("contents")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if title.is_empty() && contents.is_empty() {
        return None;
    }
    let url = item
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(normalize_https)
        .unwrap_or_default();
    let date = item
        .get("date")
        .and_then(number_or_string)
        .and_then(|seconds| seconds.parse::<i64>().ok())
        .filter(|&seconds| seconds > 0)
        .and_then(|seconds| DateTime::from_timestamp(seconds, 0));
    Some(PatchNotes {
        title,
        url,
        date,
        contents,
    })
}

fn has_patchnotes_tag(item: &Value) -> bool {
    item.get("tags")
        .and_then(Value::as_array)
        .is_some_and(|tags| {
            tags.iter()
                .filter_map(Value::as_str)
                .any(|tag| tag.eq_ignore_ascii_case("patchnotes"))
        })
}

/// Picks the latest announcement tagged as `patchnotes`, falling back to the
/// latest official announcement when none carry that tag.
pub fn parse_patch_notes(json: &str) -> Result<Option<PatchNotes>, String> {
    let root: Value =
        serde_json::from_str(json).map_err(|error| format!("invalid news JSON: {error}"))?;
    let Some(items) = root.pointer("/appnews/newsitems").and_then(Value::as_array) else {
        return Ok(None);
    };
    let tagged = items
        .iter()
        .filter(|item| has_patchnotes_tag(item))
        .find_map(parse_news_item);
    if tagged.is_some() {
        return Ok(tagged);
    }
    Ok(items.iter().find_map(parse_news_item))
}

/// Fetches the latest Steam Community patch notes (or official announcement)
/// for an app.
pub fn fetch_patch_notes(appid: &str) -> Result<Option<PatchNotes>, String> {
    let appid = appid.trim();
    let url = format!(
        "{NEWS_URL}?appid={appid}&count=10&maxlength=0&feeds=steam_community_announcements"
    );
    let body = get_text(&url)?;
    parse_patch_notes(&body)
}

/// Searches the public Steam store by game name.
pub fn search_store(term: &str) -> Result<Vec<StoreSearchItem>, String> {
    let term = term.trim();
    if term.len() < 2 {
        return Ok(Vec::new());
    }
    let response = client()?
        .get(SEARCH_URL)
        .query(&[("term", term), ("l", "english"), ("cc", "US")])
        .header(reqwest::header::USER_AGENT, USER_AGENT)
        .send()
        .map_err(|error| format!("Steam search failed: {error}"))?;
    if !response.status().is_success() {
        return Err(format!("Steam search returned HTTP {}", response.status()));
    }
    let body = response
        .text()
        .map_err(|error| format!("unreadable Steam search response: {error}"))?;
    parse_store_search(&body)
}

pub fn parse_store_search(json: &str) -> Result<Vec<StoreSearchItem>, String> {
    let root: Value =
        serde_json::from_str(json).map_err(|error| format!("invalid search JSON: {error}"))?;
    let items = root
        .get("items")
        .and_then(Value::as_array)
        .ok_or_else(|| "Steam search returned no items".to_string())?;
    let mut results = Vec::new();
    for item in items {
        let Some(appid) = item
            .get("id")
            .and_then(number_or_string)
            .filter(|value| value.parse::<u64>().is_ok())
        else {
            continue;
        };
        let name = item.get("name").and_then(Value::as_str).unwrap_or("");
        if name.is_empty()
            || results
                .iter()
                .any(|entry: &StoreSearchItem| entry.appid == appid)
        {
            continue;
        }
        results.push(StoreSearchItem {
            appid,
            name: name.to_string(),
        });
    }
    Ok(results)
}

/// Upgrades a bare `http://` URL without mangling an existing `https://`.
pub fn normalize_https(url: &str) -> String {
    match url.strip_prefix("http://") {
        Some(rest) => format!("https://{rest}"),
        None => url.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steamcmd_completes_metadata_without_builds() {
        let public = r#"{"status":"success","data":{"10":{"common":{"name":"Game"}}}}"#;
        let text = complete_app_info("10", public.to_string(), || {
            Ok(serde_json::json!({
                "common": {"name": "Game"},
                "depots": {"branches": {"public": {"buildid": "42"}}},
            }))
        });
        assert_eq!(
            parse_app_info("10", "public", &text).unwrap().build_id,
            "42"
        );
        // What it provides is enough on its own.
        let same = complete_app_info("10", text.clone(), || panic!("not needed"));
        assert_eq!(same, text);

        let text = complete_app_info("10", public.to_string(), || Err("offline".into()));
        assert_eq!(parse_app_info("10", "public", &text).unwrap().name, "Game");
        let error = parse_branch_state("10", "public", &text).unwrap_err();
        assert!(error.ends_with("could not provide it: offline"), "{error}");
    }

    #[test]
    fn parses_balatro_appinfo() {
        let json = include_str!("../tests/fixtures/appinfo.json");
        let info = parse_app_info("2379780", "public", json).unwrap();
        assert_eq!(info.name, "Balatro");
        assert_eq!(info.install_dir.as_deref(), Some("Balatro"));
        assert_eq!(info.build_id, "18674832");
        assert_eq!(info.depots.len(), 2);
        assert_eq!(info.depots[1].depot_id, "2379781");
        assert_eq!(info.depots[1].manifest_id, "4851806656204679952");
        assert!(info.build_time.is_some());
    }

    #[test]
    fn lists_one_build_per_supported_system() {
        let platforms = |common: &str, depots: &str| {
            parse_platforms(
                "10",
                &format!(
                    r#"{{"status":"success","data":{{"10":{{"common":{{"oslist":"{common}"}},"depots":{{{depots}}}}}}}}}"#
                ),
            )
        };
        let mixed = r#""11":{"config":{"oslist":"windows","osarch":"64"}},
            "12":{"config":{"oslist":"windows","osarch":"32"}},
            "13":{"config":{"oslist":"linux","osarch":"32"}},
            "14":{"config":{"oslist":"macos"}},
            "15":{"config":{"language":"french"}},
            "branches":{"public":{}}"#;
        assert_eq!(
            platforms("windows,macos,linux", mixed).unwrap(),
            [Platform::Win64, Platform::Linux32, Platform::Mac]
        );
        assert_eq!(platforms("windows", "").unwrap(), [Platform::Win64]);
        assert_eq!(
            platforms("", r#""11":{"config":{"oslist":"linux"}}"#).unwrap(),
            [Platform::Linux64]
        );
        assert!(platforms("", "").is_err());
    }

    #[test]
    fn reads_the_current_state_of_a_branch() {
        let json = r#"{"status":"success","data":{"10":{"depots":{
            "11":{"config":{"oslist":"windows"},"manifests":{"public":{"gid":"1"},"beta":{"gid":"2"}}},
            "12":{"manifests":{"public":{"gid":"3"}}},
            "228989":{"depotfromapp":"228980"},
            "branches":{"public":{"buildid":"5"},"beta":{"buildid":6}}}}}}"#;
        let state = parse_branch_state("10", "beta", json).unwrap();
        assert_eq!(state.build_id, "6");
        assert_eq!(state.depots["11"].manifest_id, "2");
        assert_eq!(state.depots["11"].systems, ["windows"]);
        assert_eq!(state.depots["12"].manifest_id, "3");
        assert!(state.depots["228989"].manifest_id.is_empty());
        assert!(is_redistributable("228989") && !is_redistributable("11"));
        assert!(parse_branch_state("10", "gone", json).is_err());
    }

    #[test]
    fn unknown_branch_keeps_unknown_build() {
        let json = include_str!("../tests/fixtures/appinfo.json");
        let info = parse_app_info("2379780", "beta", json).unwrap();
        assert_eq!(info.build_id, "Unknown");
        assert!(info.build_time.is_none());
    }

    #[test]
    fn parses_store_info_and_normalizes_website() {
        let json = include_str!("../tests/fixtures/store.json");
        let store = parse_store_info("2379780", json).unwrap();
        assert_eq!(store.name, "Balatro");
        assert_eq!(
            store.website.as_deref(),
            Some("https://www.playbalatro.com")
        );
        assert!(store.short_description.starts_with("The poker"));
    }

    #[test]
    fn parses_store_search_results() {
        let json = r#"{
            "total": 2,
            "items": [
                {"type": "app", "name": "Balatro", "id": 2379780},
                {"type": "app", "name": "Balatro Soundtrack", "id": 2834460},
                {"type": "app", "name": "Broken", "id": "not-a-number"}
            ]
        }"#;
        let results = parse_store_search(json).unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].appid, "2379780");
        assert_eq!(results[0].name, "Balatro");
        assert_eq!(results[1].name, "Balatro Soundtrack");
    }

    #[test]
    fn parses_shared_depots_and_manifest_sizes() {
        let json = r#"{
          "status": "success",
          "data": { "42": {
            "common": {"name": "Shared Game"},
            "config": {"installdir": "SharedGame"},
            "shareddepots": {"100": "228980"},
            "depots": {
              "branches": {"public": {"buildid": "7", "timeupdated": "0"}},
              "10": {"name": "Game", "manifests": {"public": {"gid": "11", "size": "1000"}}},
              "100": {"name": "Redistributable", "manifests": {"public": {"gid": "22", "size": "2000"}}}
            }
          }}
        }"#;
        let info = parse_app_info("42", "public", json).unwrap();
        assert_eq!(info.depots.len(), 2);
        assert_eq!(info.depots[0].size_bytes, Some(1000));
        assert_eq!(info.depots[1].manifest_id, "22");
        assert_eq!(info.depots[1].shared_owner.as_deref(), Some("228980"));
    }

    #[test]
    fn parses_depot_config_and_app_name() {
        let json = r#"{
          "status": "success",
          "data": { "392160": {
            "common": {"name": "X4: Foundations"},
            "depots": {
              "branches": {"public": {"buildid": "10", "timeupdated": "0"}},
              "392164": {
                "config": {"oslist": "linux", "osarch": "64", "language": "french"},
                "manifests": {"public": {"gid": "11"}}
              },
              "1990040": {
                "dlcappid": "1990040",
                "manifests": {"public": {"gid": "22"}}
              }
            }
          }}
        }"#;
        let info = parse_app_info("392160", "public", json).unwrap();
        assert_eq!(info.depots[0].os_list.as_deref(), Some("linux"));
        assert_eq!(info.depots[0].os_arch.as_deref(), Some("64"));
        assert_eq!(info.depots[0].language.as_deref(), Some("french"));
        assert_eq!(info.depots[1].dlc_appid.as_deref(), Some("1990040"));
        assert_eq!(parse_app_name("392160", json).unwrap(), "X4: Foundations");
    }

    #[test]
    fn normalize_https_only_rewrites_the_scheme() {
        assert_eq!(normalize_https("http://example.com"), "https://example.com");
        assert_eq!(
            normalize_https("https://example.com"),
            "https://example.com"
        );
        assert_eq!(
            normalize_https("https://example.com/http-guide"),
            "https://example.com/http-guide"
        );
    }

    #[test]
    fn parses_patch_notes_preferring_patchnotes_tag() {
        let json = r#"{
            "appnews": {
                "appid": 2379780,
                "newsitems": [
                    {
                        "title": "Community Spotlight",
                        "url": "http://store.steampowered.com/news/app/2379780/view/1",
                        "contents": "Some promo post",
                        "date": 1709100000,
                        "tags": ["mod_reviewed"]
                    },
                    {
                        "title": "Update 1.0.1g",
                        "url": "http://store.steampowered.com/news/app/2379780/view/2",
                        "contents": "[h2]Fixes[/h2]\n[list][*]Fixed crash[/list]",
                        "date": 1709000000,
                        "tags": ["patchnotes", "mod_reviewed"]
                    }
                ]
            }
        }"#;
        let notes = parse_patch_notes(json).unwrap().unwrap();
        assert_eq!(notes.title, "Update 1.0.1g");
        assert_eq!(
            notes.url,
            "https://store.steampowered.com/news/app/2379780/view/2"
        );
        assert!(notes.date.is_some());
        assert!(notes.contents.contains("Fixed crash"));
    }

    #[test]
    fn parses_patch_notes_falling_back_to_latest_announcement() {
        let json = r#"{
            "appnews": {
                "appid": 2379780,
                "newsitems": [
                    {
                        "title": "Release Announcement",
                        "url": "https://store.steampowered.com/news/app/2379780/view/3",
                        "contents": "Now available!",
                        "date": 1709200000
                    }
                ]
            }
        }"#;
        let notes = parse_patch_notes(json).unwrap().unwrap();
        assert_eq!(notes.title, "Release Announcement");
        assert_eq!(notes.contents, "Now available!");

        let empty = r#"{"appnews": {"appid": 2379780, "newsitems": []}}"#;
        assert_eq!(parse_patch_notes(empty).unwrap(), None);
    }
}
