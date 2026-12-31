//! Read-only, non-destructive importer & validator for legacy Rainmeter SlateHUD data.
//! NEVER writes to, modifies, or deletes any legacy Rainmeter files.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

/// Parsed summary of a history CSV (`disk-history.csv` / `net-history.csv`).
#[derive(Debug, Clone, Default)]
pub struct HistoryCsvSummary {
    pub path: String,
    pub exists: bool,
    pub rows: usize,
    pub first_date: Option<String>,
    pub last_date: Option<String>,
    pub total_col_a: u64,
    pub total_col_b: u64,
}

/// Parsed summary of a single `Notes/Data/Page{1..3}.inc` file.
#[derive(Debug, Clone, Default)]
pub struct NotesPageSummary {
    pub page: u8,
    pub exists: bool,
    pub title: String,
    pub encoding: &'static str,
    pub non_empty_items: usize,
}

/// Parsed entry from `Apps/Preferences.txt`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPrefEntry {
    pub key: String,
    pub favorite: bool,
    pub category: String,
    pub hidden: bool,
    pub rank: u32,
}

/// Parsed entry from `Games/Favorites.txt`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameFavoriteEntry {
    pub id: String,
    pub title: String,
    pub path: String,
    pub legacy_format: bool,
}

/// Parsed entry from `Games/Preferences.txt`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GamePrefEntry {
    pub id: String,
    pub hidden: bool,
    pub category: Option<String>,
}

/// Parsed rule from `Games/Overrides.txt`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameOverrideEntry {
    pub matcher: String,
    pub display_title: Option<String>,
    pub category: Option<String>,
    pub custom_exe_or_uri: Option<String>,
    pub arguments: Option<String>,
    pub working_dir: Option<String>,
}

/// Full dry-run validation report for a Rainmeter SlateHUD skin directory.
#[derive(Debug, Clone, Default)]
pub struct MigrationReport {
    pub skin_dir: String,
    pub disk_history: HistoryCsvSummary,
    pub net_history: HistoryCsvSummary,
    pub notes_pages: Vec<NotesPageSummary>,
    pub app_prefs: Vec<AppPrefEntry>,
    pub game_favorites: Vec<GameFavoriteEntry>,
    pub game_prefs: Vec<GamePrefEntry>,
    pub game_recents: Vec<String>,
    pub game_overrides: Vec<GameOverrideEntry>,
    pub warnings: Vec<String>,
}

/// Decodes UTF-16 LE/BE, UTF-8 BOM, or plain UTF-8 bytes cleanly into native Rust `String`.
pub(crate) fn decode_text_bytes(bytes: &[u8]) -> Result<(String, &'static str), String> {
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let rest = &bytes[2..];
        if !rest.len().is_multiple_of(2) {
            return Err("odd byte count in UTF-16LE file".to_string());
        }
        let (chunks, _) = rest.as_chunks::<2>();
        let units: Vec<u16> = chunks.iter().map(|&c| u16::from_le_bytes(c)).collect();
        return Ok((String::from_utf16_lossy(&units), "utf-16le"));
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        let rest = &bytes[2..];
        if !rest.len().is_multiple_of(2) {
            return Err("odd byte count in UTF-16BE file".to_string());
        }
        let (chunks, _) = rest.as_chunks::<2>();
        let units: Vec<u16> = chunks.iter().map(|&c| u16::from_be_bytes(c)).collect();
        return Ok((String::from_utf16_lossy(&units), "utf-16be"));
    }
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return Ok((String::from_utf8_lossy(rest).into_owned(), "utf-8-bom"));
    }
    Ok((String::from_utf8_lossy(bytes).into_owned(), "utf-8"))
}

/// Parses CSV history rows merging duplicate dates via `max`.
pub fn parse_history_csv(text: &str) -> BTreeMap<String, [u64; 2]> {
    let mut map = BTreeMap::new();
    for line in text.lines() {
        let trimmed = line.trim_start_matches('\u{feff}').trim();
        let mut parts = trimmed.split(',');
        let Some(date) = parts.next().map(str::trim) else {
            continue;
        };
        if crate::usage::civil_day_index(date).is_none() {
            continue;
        }
        let a = parts
            .next()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);
        let b = parts
            .next()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);
        map.entry(date.to_string())
            .and_modify(|prev: &mut [u64; 2]| {
                prev[0] = prev[0].max(a);
                prev[1] = prev[1].max(b);
            })
            .or_insert([a, b]);
    }
    map
}

/// Merges two history CSV maps taking the per-date maximum for each column.
pub fn merge_history_csv_max(
    base: &BTreeMap<String, [u64; 2]>,
    incoming: &BTreeMap<String, [u64; 2]>,
) -> BTreeMap<String, [u64; 2]> {
    let mut merged = base.clone();
    for (date, &[a, b]) in incoming {
        merged
            .entry(date.clone())
            .and_modify(|prev| {
                prev[0] = prev[0].max(a);
                prev[1] = prev[1].max(b);
            })
            .or_insert([a, b]);
    }
    merged
}

/// Parses a `Notes/Data/PageN.inc` raw byte slice into a `NotesPageSummary`.
pub fn parse_notes_page_bytes(page: u8, bytes: &[u8]) -> Result<NotesPageSummary, String> {
    let (text, encoding) = decode_text_bytes(bytes)?;
    let mut in_vars = false;
    let mut title = String::new();
    let mut non_empty_items = 0usize;

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with(';') {
            continue;
        }
        if let Some(sec) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            in_vars = sec.eq_ignore_ascii_case("Variables");
            continue;
        }
        if !in_vars {
            continue;
        }
        if let Some((key, val)) = trimmed.split_once('=') {
            let k = key.trim().to_ascii_lowercase();
            let v = val.trim();
            if k == "pagetitle" || k == "title" {
                title = v.to_string();
            } else if k.starts_with("note")
                && k[4..].chars().all(|c| c.is_ascii_digit())
                && !k[4..].is_empty()
                && !v.is_empty()
            {
                non_empty_items += 1;
            }
        }
    }

    Ok(NotesPageSummary {
        page,
        exists: true,
        title,
        encoding,
        non_empty_items,
    })
}

/// Parses `Apps/Preferences.txt` (tab-separated v2 format).
pub fn parse_apps_preferences(text: &str) -> Vec<AppPrefEntry> {
    let mut entries = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim_start_matches('\u{feff}').trim_end();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let cols: Vec<&str> = trimmed.split('\t').collect();
        if cols.len() < 4 {
            continue;
        }
        let key = cols[0].trim();
        if key.is_empty() {
            continue;
        }
        let favorite = cols[1].trim() == "1";
        let category = cols[2].trim().to_string();
        let hidden = cols[3].trim() == "1";
        let rank = cols
            .get(4)
            .and_then(|s| s.trim().parse::<u32>().ok())
            .unwrap_or(0);
        entries.push(AppPrefEntry {
            key: key.to_string(),
            favorite,
            category,
            hidden,
            rank,
        });
    }
    entries
}

/// Parses `Games/Favorites.txt` (tab-separated v2 with legacy single-path fallback).
pub fn parse_game_favorites(text: &str) -> Vec<GameFavoriteEntry> {
    let mut entries = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim_start_matches('\u{feff}').trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let cols: Vec<&str> = trimmed.split('\t').collect();
        if cols.len() >= 3 {
            entries.push(GameFavoriteEntry {
                id: cols[0].trim().to_string(),
                title: cols[1].trim().to_string(),
                path: cols[2].trim().to_string(),
                legacy_format: false,
            });
        } else {
            let title = trimmed
                .rsplit(['\\', '/'])
                .next()
                .unwrap_or(trimmed)
                .to_string();
            entries.push(GameFavoriteEntry {
                id: format!("legacy:{}", trimmed.replace('/', "\\").to_ascii_lowercase()),
                title,
                path: trimmed.to_string(),
                legacy_format: true,
            });
        }
    }
    entries
}

/// Parses `Games/Preferences.txt` (`id\thidden\tcategory`).
pub fn parse_game_preferences(text: &str) -> Vec<GamePrefEntry> {
    let mut entries = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim_start_matches('\u{feff}').trim_end();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let cols: Vec<&str> = trimmed.split('\t').collect();
        if cols.len() < 2 {
            continue;
        }
        let id = cols[0].trim();
        if id.is_empty() {
            continue;
        }
        let hidden = cols[1].trim() == "1";
        let cat = cols
            .get(2)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        entries.push(GamePrefEntry {
            id: id.to_string(),
            hidden,
            category: cat,
        });
    }
    entries
}

/// Parses `Games/Overrides.txt` pipe-delimited rules (4 to 6 fields, skipping `#` comments).
pub fn parse_game_overrides(text: &str) -> Vec<GameOverrideEntry> {
    let mut entries = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim_start_matches('\u{feff}').trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let cols: Vec<&str> = trimmed.split('|').map(str::trim).collect();
        let matcher = cols.first().copied().unwrap_or("");
        if matcher.is_empty() {
            continue;
        }
        let opt = |idx: usize| -> Option<String> {
            cols.get(idx)
                .copied()
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        };
        entries.push(GameOverrideEntry {
            matcher: matcher.to_string(),
            display_title: opt(1),
            category: opt(2),
            custom_exe_or_uri: opt(3),
            arguments: opt(4),
            working_dir: opt(5),
        });
    }
    entries
}

fn summarize_csv(path: &Path) -> HistoryCsvSummary {
    let mut summary = HistoryCsvSummary {
        path: path.display().to_string(),
        exists: path.exists(),
        ..Default::default()
    };
    if !summary.exists {
        return summary;
    }
    if let Ok(bytes) = fs::read(path)
        && let Ok((text, _)) = decode_text_bytes(&bytes)
    {
        let map = parse_history_csv(&text);
        summary.rows = map.len();
        summary.first_date = map.keys().next().cloned();
        summary.last_date = map.keys().next_back().cloned();
        summary.total_col_a = map.values().map(|v| v[0]).sum();
        summary.total_col_b = map.values().map(|v| v[1]).sum();
    }
    summary
}

fn read_text_file(path: &Path, warnings: &mut Vec<String>) -> Option<String> {
    if !path.exists() {
        return None;
    }
    match fs::read(path).map_err(|e| e.to_string()).and_then(|b| decode_text_bytes(&b)) {
        Ok((text, _)) => Some(text),
        Err(err) => {
            warnings.push(format!("{}: {err}", path.display()));
            None
        }
    }
}

/// Strictly read-only inspection of an existing Rainmeter SlateHUD skin directory.
pub fn inspect_rainmeter_dir(skin_dir: &Path) -> MigrationReport {
    let mut report = MigrationReport {
        skin_dir: skin_dir.display().to_string(),
        ..Default::default()
    };

    // Check legacy @Resources\Cache first, falling back to %LOCALAPPDATA%\SlateHUD\Cache.
    let legacy_cache = skin_dir.join("@Resources").join("Cache");
    let local_cache = crate::config::default_cache_dir();

    let disk_csv = if legacy_cache.join("disk-history.csv").exists() {
        legacy_cache.join("disk-history.csv")
    } else {
        local_cache.join("disk-history.csv")
    };
    let net_csv = if legacy_cache.join("net-history.csv").exists() {
        legacy_cache.join("net-history.csv")
    } else {
        local_cache.join("net-history.csv")
    };
    report.disk_history = summarize_csv(&disk_csv);
    report.net_history = summarize_csv(&net_csv);

    for page in 1u8..=3 {
        let p = skin_dir.join("Notes").join("Data").join(format!("Page{page}.inc"));
        if !p.exists() {
            report.notes_pages.push(NotesPageSummary {
                page,
                exists: false,
                ..Default::default()
            });
            continue;
        }
        match fs::read(&p)
            .map_err(|e| e.to_string())
            .and_then(|bytes| parse_notes_page_bytes(page, &bytes))
        {
            Ok(summary) => report.notes_pages.push(summary),
            Err(err) => report.warnings.push(format!("{}: {err}", p.display())),
        }
    }

    let app_prefs_path = skin_dir.join("Apps").join("Preferences.txt");
    if let Some(text) = read_text_file(&app_prefs_path, &mut report.warnings) {
        report.app_prefs = parse_apps_preferences(&text);
    }

    let favs_path = skin_dir.join("Games").join("Favorites.txt");
    if let Some(text) = read_text_file(&favs_path, &mut report.warnings) {
        report.game_favorites = parse_game_favorites(&text);
    }

    let gprefs_path = skin_dir.join("Games").join("Preferences.txt");
    if let Some(text) = read_text_file(&gprefs_path, &mut report.warnings) {
        report.game_prefs = parse_game_preferences(&text);
    }

    let recents_path = skin_dir.join("Games").join("Recent.txt");
    if let Some(text) = read_text_file(&recents_path, &mut report.warnings) {
        report.game_recents = text
            .lines()
            .map(|l| l.trim_start_matches('\u{feff}').trim())
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .take(4)
            .map(ToOwned::to_owned)
            .collect();
    }

    let overrides_path = skin_dir.join("Games").join("Overrides.txt");
    if let Some(text) = read_text_file(&overrides_path, &mut report.warnings) {
        report.game_overrides = parse_game_overrides(&text);
    }

    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csv_merge_by_max_keeps_largest_value_per_date() {
        let a = parse_history_csv("Date,ReadBytes,WriteBytes,ReadGiB,WriteGiB\n2026-12-20,100,500,0,0\n");
        let b = parse_history_csv("Date,ReadBytes,WriteBytes,ReadGiB,WriteGiB\n2026-12-20,300,200,0,0\n2026-12-21,50,60,0,0\n");
        let merged = merge_history_csv_max(&a, &b);
        assert_eq!(merged.get("2026-12-20"), Some(&[300, 500]));
        assert_eq!(merged.get("2026-12-21"), Some(&[50, 60]));
    }

    #[test]
    fn parse_notes_utf16le_and_game_files() {
        let src = "[Variables]\r\nPageTitle=Tasks\r\nNote1=Buy milk\r\nNote2=\r\nNote3=Ship Phase 1\r\n";
        let mut utf16le = vec![0xFFu8, 0xFE];
        for u in src.encode_utf16() {
            utf16le.extend_from_slice(&u.to_le_bytes());
        }
        let summary = parse_notes_page_bytes(1, &utf16le).unwrap();
        assert_eq!(summary.encoding, "utf-16le");
        assert_eq!(summary.title, "Tasks");
        assert_eq!(summary.non_empty_items, 2);

        let overrides = parse_game_overrides(
            "# comment\nACE COMBAT 8 WINGS OF THEVE | | | Game\\Binaries\\Win64\\AceCombat8.exe\nFoo | Bar | ACTION | exe | --flag | .\n",
        );
        assert_eq!(overrides.len(), 2);
        assert_eq!(overrides[0].custom_exe_or_uri.as_deref(), Some("Game\\Binaries\\Win64\\AceCombat8.exe"));
        assert_eq!(overrides[1].arguments.as_deref(), Some("--flag"));
        assert_eq!(overrides[1].working_dir.as_deref(), Some("."));

        let app_prefs = parse_apps_preferences("# hdr\nvscode.lnk\t1\tDevelopment\t0\t2\n");
        assert_eq!(app_prefs.len(), 1);
        assert!(app_prefs[0].favorite);
        assert_eq!(app_prefs[0].rank, 2);

        let favs = parse_game_favorites("# v2\nsteam:620\tPortal 2\tsteam://rungameid/620\nC:\\Games\\Old.exe\n");
        assert_eq!(favs.len(), 2);
        assert!(!favs[0].legacy_format);
        assert!(favs[1].legacy_format);
    }
}
