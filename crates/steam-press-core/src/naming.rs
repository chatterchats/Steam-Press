//! Portable, SuperSteamPacker-compatible output naming.

use crate::platform::Platform;
use unicode_normalization::UnicodeNormalization;

const WINDOWS_ILLEGAL: &[char] = &['<', '>', ':', '"', '/', '\\', '|', '?', '*'];

fn sanitize(name: &str, spaces_to_dots: bool) -> String {
    let mut out = String::with_capacity(name.len());
    for character in name.chars() {
        if character == ' ' {
            if spaces_to_dots {
                out.push('.');
            } else {
                out.push(' ');
            }
        } else if character == '\''
            || !character.is_ascii()
            || character.is_control()
            || WINDOWS_ILLEGAL.contains(&character)
        {
            continue;
        } else {
            out.push(character);
        }
    }
    out.trim_end_matches(['.', ' ']).to_string()
}

/// Name used for the archive stem: spaces become dots.
pub fn sanitize_game_name(name: &str) -> String {
    sanitize(name, true)
}

/// Name used for `steamapps/common/<installdir>`: spaces are kept.
pub fn sanitize_install_dir(name: &str) -> String {
    sanitize(name, false)
}

/// Folder name under `steamapps/common`. Steam looks for exactly the name it
/// published, so it is only altered when it is not a plain folder name.
pub fn install_dir(name: &str) -> String {
    let name = name.trim();
    let plain = !matches!(name, "" | "." | "..")
        && !name
            .chars()
            .any(|c| c.is_control() || "/\\:*?\"<>|".contains(c));
    if plain {
        name.to_string()
    } else {
        sanitize_install_dir(name)
    }
}

/// `<Game>-<appid>`, the folder that holds every archive of a game. Same rules as
/// `steam-clean-backup.sh`, so both tools can share an output directory.
pub fn game_folder(name: &str, appid: &str) -> String {
    let mut label = String::new();
    for character in name.nfkc() {
        if character.is_alphanumeric() || matches!(character, '_' | '.') {
            label.push(character);
        } else if !label.ends_with('-') {
            label.push('-');
        }
    }
    let edges = ['.', '-', '_'];
    let mut short = String::new();
    for character in label.trim_matches(edges).chars().take(100) {
        if short.len() + character.len_utf8() > 120 {
            break;
        }
        short.push(character);
    }
    let label = match short.trim_end_matches(edges) {
        "" => "Game",
        label => label,
    };
    let appid = appid.trim();
    if label == format!("App-{appid}") {
        label.to_string()
    } else {
        format!("{label}-{appid}")
    }
}

/// `<Game>.Build.<build>.<OS>.<branch>`, exactly like SuperSteamPacker.
pub fn output_stem(game_name: &str, build_id: &str, platform: Platform, branch: &str) -> String {
    let (game, branch) = stem_parts(game_name, build_id, branch);
    format!("{game}.{}.{branch}", platform.os_tag())
}

/// `<Game>.Build.<from>-to-<to>.<OS>.<branch>.xdelta`, a sequential XDelta patch archive.
pub fn delta_stem(
    game_name: &str,
    from_build: &str,
    to_build: &str,
    platform: Platform,
    branch: &str,
) -> String {
    let from = if from_build.trim().is_empty() {
        "Unknown"
    } else {
        from_build.trim()
    };
    let to = if to_build.trim().is_empty() {
        "Unknown"
    } else {
        to_build.trim()
    };
    let branch = if branch.trim().is_empty() {
        "Public"
    } else {
        branch.trim()
    };
    format!(
        "{}.Build.{from}-to-{to}.{}.{branch}.xdelta",
        sanitize_game_name(game_name),
        platform.os_tag()
    )
}

/// Name shared by the archives of one build for every system.
pub fn release_stem(game_name: &str, build_id: &str, branch: &str) -> String {
    let (game, branch) = stem_parts(game_name, build_id, branch);
    format!("{game}.{branch}")
}

/// Name shared by the XDelta release notes of one transition for every system.
pub fn delta_release_stem(
    game_name: &str,
    from_build: &str,
    to_build: &str,
    branch: &str,
) -> String {
    let from = if from_build.trim().is_empty() {
        "Unknown"
    } else {
        from_build.trim()
    };
    let to = if to_build.trim().is_empty() {
        "Unknown"
    } else {
        to_build.trim()
    };
    let branch = if branch.trim().is_empty() {
        "Public"
    } else {
        branch.trim()
    };
    format!(
        "{}.Build.{from}-to-{to}.{branch}",
        sanitize_game_name(game_name)
    )
}

fn stem_parts(game_name: &str, build_id: &str, branch: &str) -> (String, String) {
    let build = if build_id.trim().is_empty() {
        "Unknown"
    } else {
        build_id.trim()
    };
    let branch = if branch.trim().is_empty() {
        "Public"
    } else {
        branch.trim()
    };
    (
        format!("{}.Build.{build}", sanitize_game_name(game_name)),
        branch.to_string(),
    )
}

pub fn archive_stem(game_name: &str, build_id: &str, platform: Platform, branch: &str) -> String {
    output_stem(game_name, build_id, platform, branch)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_like_supersteampacker() {
        assert_eq!(sanitize_game_name("Half-Life 2"), "Half-Life.2");
        assert_eq!(sanitize_game_name("Assassin's Creed"), "Assassins.Creed");
        assert_eq!(sanitize_game_name("Who's Your Daddy?!"), "Whos.Your.Daddy!");
        assert_eq!(sanitize_game_name("S.T.A.L.K.E.R."), "S.T.A.L.K.E.R");
        assert_eq!(sanitize_game_name("Café Game™"), "Caf.Game");
    }

    #[test]
    fn install_dir_keeps_spaces() {
        assert_eq!(sanitize_install_dir("The Crust"), "The Crust");
        assert_eq!(sanitize_install_dir("Assassin's Creed"), "Assassins Creed");
        assert_eq!(sanitize_install_dir("Game/Name\\Test"), "GameNameTest");
        assert_eq!(install_dir("Assassin's Creed"), "Assassin's Creed");
        assert_eq!(install_dir("../Game"), sanitize_install_dir("../Game"));
    }

    #[test]
    fn game_folders_match_steam_clean_backup() {
        // Expected values come from the script's own `archive_prefix`.
        for (name, appid, expected) in [
            (
                "R.I.P. - Reincarnation Insurance Program",
                "3985950",
                "R.I.P.-Reincarnation-Insurance-Program-3985950",
            ),
            ("X4: Foundations", "392160", "X4-Foundations-392160"),
            (
                "Zombies Aren't Real",
                "5185890",
                "Zombies-Aren-t-Real-5185890",
            ),
            ("Café Game™", "10", "Café-GameTM-10"),
            ("S.T.A.L.K.E.R.", "20", "S.T.A.L.K.E.R-20"),
            ("東方 Project", "30", "東方-Project-30"),
            ("../..", "40", "Game-40"),
            ("App 50", "50", "App-50"),
        ] {
            assert_eq!(game_folder(name, appid), expected);
        }
    }

    #[test]
    fn builds_output_stem() {
        assert_eq!(
            output_stem("Portal 2", "5781", Platform::Linux64, "public"),
            "Portal.2.Build.5781.Linux64.public"
        );
        assert_eq!(
            output_stem("Game", "", Platform::Win64, "beta"),
            "Game.Build.Unknown.Win64.beta"
        );
    }
}
