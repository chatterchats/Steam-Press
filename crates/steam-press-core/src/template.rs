//! cs.rin.ru release notes: built-in SuperSteamPacker renders and editable tokens.

use crate::library::{read_records, Record};
use crate::platform::Platform;
use chrono::{DateTime, Datelike, Timelike, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TemplateDepot {
    pub depot_id: String,
    pub depot_name: String,
    pub manifest_id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TemplateData {
    pub game_name: String,
    pub os: String,
    pub branch: String,
    pub build_id: String,
    pub build_datetime: String,
    pub upload_datetime: String,
    pub app_id: String,
    pub description: String,
    pub website: Option<String>,
    pub username: String,
    pub filehost: String,
    pub upload_date: String,
    pub depots: Vec<TemplateDepot>,
    /// Base build ID when this release is an XDelta patch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta_from_build: Option<String>,
}

impl TemplateData {
    pub fn depot_lines(&self) -> Vec<String> {
        self.depots
            .iter()
            .map(|depot| {
                let name = if depot.depot_name.trim().is_empty() {
                    "DepotName"
                } else {
                    depot.depot_name.trim()
                };
                format!(
                    "{} - {} [Manifest {}]",
                    depot.depot_id, name, depot.manifest_id
                )
            })
            .collect()
    }

    fn depot_list(&self) -> String {
        self.depot_lines().join("\n")
    }

    pub fn primary_depot(&self) -> Option<&TemplateDepot> {
        self.depots.first()
    }

    fn display_name(&self) -> String {
        self.game_name.replace(['_', '.'], " ")
    }
}

/// `February 24, 2025 - 22:02:36 UTC`, the timestamp style used by templates.
pub fn format_utc_datetime(when: DateTime<Utc>) -> String {
    format!(
        "{} {}, {} - {:02}:{:02}:{:02} UTC",
        month_name(when.month()),
        when.day(),
        when.year(),
        when.hour(),
        when.minute(),
        when.second()
    )
}

fn month_name(month: u32) -> &'static str {
    match month {
        1 => "January",
        2 => "February",
        3 => "March",
        4 => "April",
        5 => "May",
        6 => "June",
        7 => "July",
        8 => "August",
        9 => "September",
        10 => "October",
        11 => "November",
        12 => "December",
        _ => "Unknown",
    }
}

fn missing_description() -> &'static str {
    "A description could not be found for this game. Please add this manually."
}

/// Contents of the depot spoiler. Several systems each get a titled block; a
/// single one keeps SuperSteamPacker's layout.
fn depot_blocks(builds: &[TemplateData]) -> String {
    if let [build] = builds {
        return format!("[code=text]{}[/code]", build.depot_list());
    }
    let blocks: Vec<String> = builds
        .iter()
        .map(|build| {
            let system = Platform::from_key(&build.os).map_or(&*build.os, |known| known.label());
            format!(
                "[color=white][b]{system}[/b][/color]\n[code=text]{}[/code]",
                build.depot_list()
            )
        })
        .collect();
    format!("\n{}\n", blocks.join("\n"))
}

/// Date of the build, which an import may not know.
fn build_date(builds: &[TemplateData]) -> &str {
    builds
        .iter()
        .map(|build| build.build_datetime.as_str())
        .find(|date| !date.is_empty())
        .unwrap_or_default()
}

/// One post for every packed system of a build.
pub fn render_builtin_rin(builds: &[TemplateData]) -> String {
    let Some(data) = builds.first() else {
        return String::new();
    };
    let systems: Vec<String> = builds
        .iter()
        .map(|build| format!("[{}]", build.os))
        .collect();
    let csf_note = match builds
        .iter()
        .find_map(|build| build.delta_from_build.as_deref())
    {
        Some(from) if !from.is_empty() => {
            format!("(Clean Steam Files - XDelta Patch from Build {from})")
        }
        Some(_) => "(Clean Steam Files - XDelta Patch)".to_string(),
        None => "(Clean Steam Files)".to_string(),
    };
    format!(
        "[url=][color=white][b]{game} {systems} [Branch: {branch}] {csf_note}[/b][/color][/url]\n\
[size=85][color=white][b]Version:[/b] [i]{date} [Build {build}][/i][/color][/size]\n\n\
[spoiler=\"[color=white]Depots & Manifests[/color]\"]{depots}[/spoiler]{gap}\
[color=white][b]Uploaded version:[/b] [i]{date} [Build {build}][/i][/color]",
        game = data.display_name(),
        systems = systems.join("/"),
        branch = data.branch,
        date = build_date(builds),
        build = data.build_id,
        depots = depot_blocks(builds),
        gap = if builds.len() > 1 { "\n" } else { "" },
    )
}

/// Notes for every packed system of one build. The game is described once.
pub fn render_builtin_crew(builds: &[TemplateData]) -> String {
    let Some(data) = builds.first() else {
        return String::new();
    };
    let game = data.display_name();
    let description = if data.description.trim().is_empty() {
        missing_description()
    } else {
        data.description.trim()
    };
    let website_line = data
        .website
        .as_deref()
        .map(|website| format!("[url]{website}[/url]\n"))
        .unwrap_or_default();
    let host = data.filehost.trim();
    let uploader = data.username.trim();

    let patch_suffix = match builds
        .iter()
        .find_map(|build| build.delta_from_build.as_deref())
    {
        Some(from) if !from.is_empty() => format!(" (XDelta Patch from Build {from})"),
        Some(_) => " (XDelta Patch)".to_string(),
        None => String::new(),
    };
    // A single build keeps SuperSteamPacker's wording.
    let several = builds.len() > 1;
    let links: Vec<String> = builds
        .iter()
        .map(|build| {
            let system = if several {
                format!(" [{}]", build.os)
            } else {
                String::new()
            };
            format!(
                "[url=][color=cyan]{game}{system}{patch_suffix}[/color] | [color=#FF8000]#UploadDate#[/color][/url] ({host}) [i]< uploaded by {uploader} / pw: {password} >[/i]",
                password = "cs.rin.ru",
            )
        })
        .collect();
    format!(
        "[img]https://steamcdn-a.akamaihd.net/steam/apps/{appid}/header.jpg[/img]\n\n\n\
[color=red][b]About This Game:[/b][/color]\n\
[img]https://steamstore-a.akamaihd.net/public/images/v6/maincol_gradient_rule.png[/img]\n\
{description}\n\n\
[color=red][b]Official Site:[/b][/color]\n\
[url]https://store.steampowered.com/app/{appid}/[/url]\n\
{website_line}\n\
[color=red][b]Download Links:[/b][/color]\n\
[list][color=yellow][b]Mirror 1[/b][/color]\n\
{links}[/list]\n\n\n\
[color=red][b]{game}[/b][/color]\n\
[spoiler=\"[color=white]Depots & Manifests[/color]\"]{depots}[/spoiler]{gap}\
[color=white][b]Uploaded version:[/b] [i]{date} [Build {build}][/i][/color]",
        appid = data.app_id,
        game = game,
        links = links.join("\n"),
        depots = depot_blocks(builds),
        gap = if several { "\n" } else { "" },
        date = build_date(builds),
        build = data.build_id,
    )
}

fn tokens(data: &TemplateData, depot: Option<&TemplateDepot>) -> Vec<(String, String)> {
    let primary = data.primary_depot();
    let mut tokens = vec![
        ("{{game_name}}".to_string(), data.game_name.clone()),
        ("{{os}}".to_string(), data.os.clone()),
        ("{{branch}}".to_string(), data.branch.clone()),
        ("{{build_id}}".to_string(), data.build_id.clone()),
        (
            "{{build_datetime_utc}}".to_string(),
            data.build_datetime.clone(),
        ),
        (
            "{{upload_datetime_utc}}".to_string(),
            data.upload_datetime.clone(),
        ),
        ("{{app_id}}".to_string(), data.app_id.clone()),
        ("{{description}}".to_string(), data.description.clone()),
        (
            "{{website}}".to_string(),
            data.website.clone().unwrap_or_default(),
        ),
        ("{{username}}".to_string(), data.username.clone()),
        ("{{filehost}}".to_string(), data.filehost.clone()),
        ("{{upload_date}}".to_string(), data.upload_date.clone()),
        ("{{depot_list}}".to_string(), data.depot_list()),
        (
            "{{primary_depot_id}}".to_string(),
            primary
                .map(|depot| depot.depot_id.clone())
                .unwrap_or_default(),
        ),
        (
            "{{primary_manifest_id}}".to_string(),
            primary
                .map(|depot| depot.manifest_id.clone())
                .unwrap_or_default(),
        ),
    ];

    if let Some(depot) = depot {
        tokens.push(("{{depot_id}}".to_string(), depot.depot_id.clone()));
        tokens.push(("{{depot_name}}".to_string(), depot.depot_name.clone()));
        tokens.push(("{{manifest_id}}".to_string(), depot.manifest_id.clone()));
    }

    tokens
}

fn replace_tokens(text: &str, data: &TemplateData, depot: Option<&TemplateDepot>) -> String {
    let mut output = text.to_string();
    for (token, value) in tokens(data, depot) {
        output = output.replace(&token, &value);
    }
    output
}

/// Renders an editable template. Unknown tokens are left untouched.
pub fn render_custom(template: &str, data: &TemplateData) -> String {
    const OPEN: &str = "{{#depots}}";
    const CLOSE: &str = "{{/depots}}";

    let Some(start) = template.find(OPEN) else {
        return replace_tokens(template, data, None);
    };
    let before = &template[..start];
    let after = &template[start + OPEN.len()..];
    let Some(end) = after.find(CLOSE) else {
        return replace_tokens(template, data, None);
    };

    let block = &after[..end];
    let tail = &after[end + CLOSE.len()..];
    let mut output = replace_tokens(before, data, None);
    for depot in &data.depots {
        output.push_str(&replace_tokens(block, data, Some(depot)));
    }
    output.push_str(&render_custom(tail, data));
    output
}

pub fn info_file_name(stem: &str, crew: bool) -> String {
    if crew {
        format!("[Upload Crew Info] {stem}.txt")
    } else {
        format!("[CS.RIN.RU Info] {stem}.txt")
    }
}

/// Where the notes of a build go, and the archive they describe.
pub struct Release<'a> {
    pub output_dir: &'a Path,
    /// See `Paths::releases_dir`.
    pub records_dir: &'a Path,
    /// Name shared by every system of the build.
    pub stem: &'a str,
    pub archive: &'a str,
    /// Every depot of the app when it was packed.
    pub known_depots: &'a [String],
    /// Depots in the archive that belong to separate DLC apps, with the app.
    pub dlc_apps: &'a BTreeMap<String, String>,
    /// Previous archive stem when this build is stored as an XDelta patch.
    pub delta_from: Option<&'a str>,
}

/// Adds a build to the release notes, or only renders them again without one,
/// for example after a template change. One file describes all the systems of a
/// build that are still in the output directory, packed together or not.
pub fn write_info_files(
    release: &Release<'_>,
    data: Option<&TemplateData>,
    upload_crew: bool,
    custom_template: Option<&str>,
) -> Result<Vec<PathBuf>, String> {
    let error = |error: std::io::Error| error.to_string();
    fs::create_dir_all(release.output_dir).map_err(error)?;
    fs::create_dir_all(release.records_dir).map_err(error)?;

    let records_path = release.records_dir.join(format!("{}.json", release.stem));
    let mut records = read_records(&records_path);
    let output_dir = release.output_dir;
    records.retain(|record| {
        let replaced = data.is_some()
            && record.archive == release.archive
            && record.is_in(output_dir, output_dir);
        !replaced && record.exists(output_dir)
    });
    records.extend(data.map(|data| Record {
        archive: release.archive.to_string(),
        directory: Some(output_dir.to_path_buf()),
        packed_at: Utc::now().timestamp(),
        known_depots: release.known_depots.to_vec(),
        dlc_apps: release.dlc_apps.clone(),
        delta_from: release.delta_from.map(str::to_string),
        from_script: false,
        data: data.clone(),
    }));
    if records.is_empty() {
        return Ok(Vec::new());
    }
    records.sort_by_key(|record| {
        Platform::all()
            .iter()
            .position(|platform| platform.os_tag() == record.data.os)
    });
    let text = serde_json::to_string_pretty(&records).map_err(|error| error.to_string())?;
    fs::write(&records_path, text).map_err(error)?;

    let builds: Vec<TemplateData> = records
        .into_iter()
        .filter(|record| record.is_in(output_dir, output_dir))
        .map(|record| record.data)
        .collect();
    if builds.is_empty() {
        return Ok(Vec::new());
    }
    let notes = match custom_template {
        // A custom template describes one system.
        Some(template) => builds
            .iter()
            .map(|build| render_custom(template, build))
            .collect::<Vec<_>>()
            .join("\n\n"),
        None => render_builtin_rin(&builds),
    };
    let main_path = release.output_dir.join(info_file_name(release.stem, false));
    fs::write(&main_path, notes).map_err(error)?;

    let mut paths = vec![main_path];
    if upload_crew {
        let crew_path = release.output_dir.join(info_file_name(release.stem, true));
        fs::write(&crew_path, render_builtin_crew(&builds)).map_err(error)?;
        paths.push(crew_path);
    }
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_template_data() -> TemplateData {
        TemplateData {
            game_name: "Balatro".into(),
            os: "Linux64".into(),
            branch: "public".into(),
            build_id: "18674832".into(),
            build_datetime: "February 24, 2025 - 18:21:58 UTC".into(),
            upload_datetime: "November 13, 2026 - 12:00:00 UTC".into(),
            app_id: "2379780".into(),
            description: "The poker roguelike.".into(),
            website: Some("https://www.playbalatro.com".into()),
            username: "alice".into(),
            filehost: "example.org".into(),
            upload_date: "2026-11-13".into(),
            depots: vec![TemplateDepot {
                depot_id: "2379781".into(),
                depot_name: "Balatro".into(),
                manifest_id: "4851806656204679952".into(),
            }],
            delta_from_build: None,
        }
    }

    #[test]
    fn renders_supersteampacker_template() {
        let data = sample_template_data();
        let text = render_builtin_rin(&[data]);
        assert!(text.contains("[b]Balatro [Linux64] [Branch: public] (Clean Steam Files)[/b]"));
        assert!(text.contains("[Build 18674832]"));
        assert!(text.contains("2379781 - Balatro [Manifest 4851806656204679952]"));
    }

    #[test]
    fn renders_crew_template_with_store_data() {
        let text = render_builtin_crew(&[sample_template_data()]);
        assert!(text.contains("apps/2379780/header.jpg"));
        assert!(text.contains("Official Site"));
        assert!(text.contains("https://www.playbalatro.com"));
        assert!(text.contains("uploaded by alice"));
    }

    #[test]
    fn renders_custom_tokens_and_depot_loop() {
        let data = sample_template_data();
        let template =
            "{{game_name}}/{{build_id}}\n{{#depots}}{{depot_id}}={{manifest_id}}\n{{/depots}}";
        assert_eq!(
            render_custom(template, &data),
            "Balatro/18674832\n2379781=4851806656204679952\n"
        );
    }

    #[test]
    fn unknown_tokens_stay_literal() {
        let data = sample_template_data();
        assert_eq!(render_custom("{{unknown}}", &data), "{{unknown}}");
    }

    #[test]
    fn one_file_describes_every_packed_system() {
        let dir = crate::test_support::temp_dir("templates");
        let output = dir.join("outputs");
        let records = dir.join("releases");
        let write = |os: &str, template: Option<&str>| {
            let archive = format!("Balatro.Build.1.{os}.public");
            fs::create_dir_all(output.join(&archive)).unwrap();
            let data = TemplateData {
                os: os.to_string(),
                ..sample_template_data()
            };
            let release = Release {
                output_dir: &output,
                records_dir: &records,
                stem: "Balatro.Build.1.public",
                archive: &archive,
                known_depots: &[],
                dlc_apps: &BTreeMap::new(),
                delta_from: None,
            };
            let paths = write_info_files(&release, Some(&data), true, template).unwrap();
            assert_eq!(paths.len(), 2);
            assert_eq!(
                paths[0].file_name().unwrap(),
                "[CS.RIN.RU Info] Balatro.Build.1.public.txt"
            );
            [0, 1].map(|index: usize| fs::read_to_string(&paths[index]).unwrap())
        };

        let [single, crew] = write("Linux64", None);
        assert_eq!(single.matches("(Clean Steam Files)").count(), 1);
        assert!(!crew.contains("[Linux64]"));

        write("Mac", None);
        // Packing a system again replaces its section.
        write("Linux64", None);
        let [notes, crew] = write("Win64", None);
        let depot = "[code=text]2379781 - Balatro [Manifest 4851806656204679952][/code]";
        let date = "February 24, 2025 - 18:21:58 UTC [Build 18674832]";
        assert_eq!(
            notes,
            format!(
                "[url=][color=white][b]Balatro [Win64]/[Linux64]/[Mac] [Branch: public] (Clean Steam Files)[/b][/color][/url]\n\
[size=85][color=white][b]Version:[/b] [i]{date}[/i][/color][/size]\n\n\
[spoiler=\"[color=white]Depots & Manifests[/color]\"]\n\
[color=white][b]Windows x64[/b][/color]\n{depot}\n\
[color=white][b]Linux x64[/b][/color]\n{depot}\n\
[color=white][b]Mac[/b][/color]\n{depot}\n\
[/spoiler]\n\
[color=white][b]Uploaded version:[/b] [i]{date}[/i][/color]"
            )
        );
        assert_eq!(crew.matches("About This Game").count(), 1);
        assert_eq!(crew.matches("uploaded by alice").count(), 3);

        // A deleted archive is no longer described.
        fs::remove_dir_all(output.join("Balatro.Build.1.Mac.public")).unwrap();
        let [notes, _] = write("Win64", Some("<{{os}}>"));
        assert_eq!(notes, "<Win64>\n\n<Linux64>");

        // The notes can be rendered again without packing anything.
        let dlc_apps = BTreeMap::new();
        let release = |stem| Release {
            output_dir: &output,
            records_dir: &records,
            stem,
            archive: "Balatro.Build.1.Win64.public",
            known_depots: &[],
            dlc_apps: &dlc_apps,
            delta_from: None,
        };
        let paths =
            write_info_files(&release("Balatro.Build.1.public"), None, false, None).unwrap();
        let notes = fs::read_to_string(&paths[0]).unwrap();
        assert!(notes.contains("[Win64]/[Linux64] [Branch"));
        let unknown = write_info_files(&release("Other.Build.1.public"), None, false, None);
        assert_eq!(unknown, Ok(Vec::new()));
    }

    #[test]
    fn formats_utc_datetimes() {
        use chrono::TimeZone;
        let when = Utc.with_ymd_and_hms(2026, 11, 13, 9, 5, 3).unwrap();
        assert_eq!(
            format_utc_datetime(when),
            "November 13, 2026 - 09:05:03 UTC"
        );
    }
}
