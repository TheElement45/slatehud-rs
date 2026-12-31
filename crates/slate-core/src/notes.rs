//! Tasks / Notes backend: 3 pages, 5 rows per page, customizable titles, active tab state,
//! DST-safe daily rollover (`daily_reset_hour`), single-step `.undo` snapshot swap,
//! atomic UTF-8 JSON persistence in `%LOCALAPPDATA%\SlateHUD\Data\notes.json`, and
//! one-time non-destructive import from legacy Rainmeter `Notes\Data\Page{1..3}.inc`.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use jiff::Zoned;
use serde::{Deserialize, Serialize};

use crate::config::write_bytes_atomic;
use crate::migrate::decode_text_bytes;
use crate::usage::{civil_day_index, compute_usage_day};

pub const NOTES_SCHEMA_VERSION: u32 = 1;
pub const NOTES_PAGE_COUNT: usize = 3;
pub const NOTES_ROWS_PER_PAGE: usize = 5;
pub const NOTES_DEFAULT_RESET_HOUR: u8 = 4;

const DEFAULT_PAGE_TITLES: [&str; NOTES_PAGE_COUNT] = ["TASKS", "NOTES", "IDEAS"];

/// A single task/note row (`Note1..5`, `Status1..5`, `Daily1..5`, `DailyDay1..5`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct NoteItem {
    pub text: String,
    pub completed: bool,
    pub daily: bool,
    pub daily_day: String,
}

impl NoteItem {
    pub fn is_empty(&self) -> bool {
        self.text.trim().is_empty()
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.completed = false;
        self.daily = false;
        self.daily_day.clear();
    }
}

/// One page (`1..=3`) containing a customizable title and exactly 5 rows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotePage {
    pub page: u8,
    pub title: String,
    pub items: [NoteItem; NOTES_ROWS_PER_PAGE],
}

impl NotePage {
    pub fn default_for(page: u8) -> Self {
        let idx = usize::from(page.saturating_sub(1)).min(NOTES_PAGE_COUNT - 1);
        Self {
            page: (idx + 1) as u8,
            title: DEFAULT_PAGE_TITLES[idx].to_string(),
            items: std::array::from_fn(|_| NoteItem::default()),
        }
    }

    pub fn non_empty_count(&self) -> usize {
        self.items.iter().filter(|i| !i.is_empty()).count()
    }

    pub fn completed_count(&self) -> usize {
        self.items
            .iter()
            .filter(|i| !i.is_empty() && i.completed)
            .count()
    }

    pub fn daily_count(&self) -> usize {
        self.items.iter().filter(|i| !i.is_empty() && i.daily).count()
    }
}

/// Complete persisted Notes state (`%LOCALAPPDATA%\SlateHUD\Data\notes.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotesDocument {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default = "default_active_page")]
    pub active_page: u8,
    pub pages: [NotePage; NOTES_PAGE_COUNT],
}

fn default_version() -> u32 {
    NOTES_SCHEMA_VERSION
}

fn default_active_page() -> u8 {
    1
}

impl Default for NotesDocument {
    fn default() -> Self {
        Self {
            version: NOTES_SCHEMA_VERSION,
            active_page: 1,
            pages: [
                NotePage::default_for(1),
                NotePage::default_for(2),
                NotePage::default_for(3),
            ],
        }
    }
}

/// Typed error returned when appending a note into a fixed 5-slot page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotesAppendError {
    EmptyText,
    InvalidPage(u8),
    PageFull { page: u8, title: String },
    Storage(String),
}

impl fmt::Display for NotesAppendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyText => write!(f, "note text is empty"),
            Self::InvalidPage(page) => {
                write!(f, "notes page must be in 1..={NOTES_PAGE_COUNT}, got {page}")
            }
            Self::PageFull { page, title } => {
                write!(
                    f,
                    "{title} (page {page}) is full ({NOTES_ROWS_PER_PAGE}/{NOTES_ROWS_PER_PAGE})"
                )
            }
            Self::Storage(msg) => write!(f, "failed to save notes: {msg}"),
        }
    }
}

impl std::error::Error for NotesAppendError {}

/// Summary of how a rollover check affects a `NotesDocument`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NotesRolloverReport {
    pub today: String,
    pub initialized_days: usize,
    pub reset_completed: usize,
}

impl NotesRolloverReport {
    pub fn changed(&self) -> bool {
        self.initialized_days > 0 || self.reset_completed > 0
    }
}

/// Computes the DST-safe logical calendar day (`YYYY-MM-DD`) using `daily_reset_hour`.
pub fn notes_day(reset_hour: u8, local_now: &Zoned) -> String {
    compute_usage_day(reset_hour, local_now)
}

/// Default `%LOCALAPPDATA%\SlateHUD\Data` directory.
pub fn default_data_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("SlateHUD").join("Data")
}

/// Default `%LOCALAPPDATA%\SlateHUD\Data\notes.json` path.
pub fn default_notes_path() -> PathBuf {
    default_data_dir().join("notes.json")
}

/// Sibling `.undo` snapshot path (`notes.json.undo`).
pub fn notes_undo_path(notes_path: &Path) -> PathBuf {
    let mut name = notes_path
        .file_name()
        .map(|s| s.to_os_string())
        .unwrap_or_else(|| "notes.json".into());
    name.push(".undo");
    notes_path.with_file_name(name)
}

fn sanitize_single_line(input: &str) -> String {
    input
        .replace(['\r', '\n', '\t'], " ")
        .trim()
        .to_string()
}

fn is_valid_iso_day(value: &str) -> bool {
    civil_day_index(value).is_some()
}

fn page_index(page: u8) -> Result<usize> {
    if (1..=NOTES_PAGE_COUNT as u8).contains(&page) {
        Ok((page - 1) as usize)
    } else {
        bail!("notes page must be in 1..={NOTES_PAGE_COUNT}, got {page}");
    }
}

fn row_index(row: u8) -> Result<usize> {
    if (1..=NOTES_ROWS_PER_PAGE as u8).contains(&row) {
        Ok((row - 1) as usize)
    } else {
        bail!("notes row must be in 1..={NOTES_ROWS_PER_PAGE}, got {row}");
    }
}

impl NotesDocument {
    pub fn normalized(mut self) -> Self {
        self.version = NOTES_SCHEMA_VERSION;
        self.active_page = self.active_page.clamp(1, NOTES_PAGE_COUNT as u8);
        for (idx, page) in self.pages.iter_mut().enumerate() {
            page.page = (idx + 1) as u8;
            if page.title.trim().is_empty() {
                page.title = DEFAULT_PAGE_TITLES[idx].to_string();
            } else {
                page.title = sanitize_single_line(&page.title);
            }
        }
        self
    }

    pub fn page(&self, page: u8) -> Result<&NotePage> {
        Ok(&self.pages[page_index(page)?])
    }

    pub fn page_mut(&mut self, page: u8) -> Result<&mut NotePage> {
        Ok(&mut self.pages[page_index(page)?])
    }

    /// Counts non-empty (trimmed) items on `page` (`0` for out-of-range pages).
    pub fn page_used_count(&self, page: u8) -> usize {
        page_index(page)
            .map(|idx| self.pages[idx].non_empty_count())
            .unwrap_or(0)
    }

    /// Returns the first `1..=5` row slot on `page` whose trimmed text is empty.
    pub fn first_empty_row(&self, page: u8) -> Option<u8> {
        let idx = page_index(page).ok()?;
        self.pages[idx]
            .items
            .iter()
            .position(NoteItem::is_empty)
            .map(|row_idx| (row_idx + 1) as u8)
    }

    /// Chooses the default destination page for quick-capture:
    /// prefers `active_page` if it has a free slot; otherwise picks the first page in `1..=3`
    /// with a free slot; if all 3 pages are `5/5`, stays on `active_page`.
    pub fn pick_quick_capture_page(&self) -> u8 {
        let active = self.active_page.clamp(1, NOTES_PAGE_COUNT as u8);
        if self.first_empty_row(active).is_some() {
            return active;
        }
        for page in 1..=(NOTES_PAGE_COUNT as u8) {
            if self.first_empty_row(page).is_some() {
                return page;
            }
        }
        active
    }

    /// Appends a single-line note into the first empty `1..=5` slot on `page` with
    /// `completed = false` and `daily = false`, returning the filled row number (`1..=5`).
    pub fn append_to_page(
        &mut self,
        page: u8,
        text: &str,
    ) -> std::result::Result<u8, NotesAppendError> {
        let clean = sanitize_single_line(text);
        if clean.is_empty() {
            return Err(NotesAppendError::EmptyText);
        }
        let idx = page_index(page).map_err(|_| NotesAppendError::InvalidPage(page))?;
        let Some(row) = self.first_empty_row(page) else {
            return Err(NotesAppendError::PageFull {
                page,
                title: self.pages[idx].title.clone(),
            });
        };
        let item = &mut self.pages[idx].items[(row - 1) as usize];
        item.text = clean;
        item.completed = false;
        item.daily = false;
        item.daily_day.clear();
        Ok(row)
    }

    /// Evaluates DST-safe daily rollover without mutating `self`.
    pub fn preview_rollover(&self, today: &str) -> NotesRolloverReport {
        let mut clone = self.clone();
        clone.apply_rollover(today)
    }

    /// Applies daily rollover matching `NotesData.lua`:
    /// - Daily non-empty items with missing/invalid `daily_day` get `today` (preserving `completed`).
    /// - Daily non-empty items with `daily_day < today` reset `completed = false` and update `daily_day = today`.
    pub fn apply_rollover(&mut self, today: &str) -> NotesRolloverReport {
        let mut report = NotesRolloverReport {
            today: today.to_string(),
            ..Default::default()
        };
        if !is_valid_iso_day(today) {
            return report;
        }
        for page in &mut self.pages {
            for item in &mut page.items {
                if !item.daily || item.is_empty() {
                    continue;
                }
                if !is_valid_iso_day(&item.daily_day) {
                    item.daily_day = today.to_string();
                    report.initialized_days += 1;
                } else if item.daily_day.as_str() < today {
                    item.completed = false;
                    item.daily_day = today.to_string();
                    report.reset_completed += 1;
                }
            }
        }
        report
    }

    pub fn set_active_page(&mut self, page: u8) -> Result<()> {
        let _ = page_index(page)?;
        self.active_page = page;
        Ok(())
    }

    pub fn set_page_title(&mut self, page: u8, title: &str) -> Result<()> {
        let idx = page_index(page)?;
        let clean = sanitize_single_line(title);
        self.pages[idx].title = if clean.is_empty() {
            DEFAULT_PAGE_TITLES[idx].to_string()
        } else {
            clean
        };
        Ok(())
    }

    pub fn toggle(&mut self, page: u8, row: u8) -> Result<bool> {
        let item = &mut self.pages[page_index(page)?].items[row_index(row)?];
        if item.is_empty() {
            item.completed = false;
            return Ok(false);
        }
        item.completed = !item.completed;
        Ok(item.completed)
    }

    pub fn edit(&mut self, page: u8, row: u8, text: &str, today: &str) -> Result<()> {
        let item = &mut self.pages[page_index(page)?].items[row_index(row)?];
        let clean = sanitize_single_line(text);
        if clean.is_empty() {
            item.clear();
            return Ok(());
        }
        item.text = clean;
        if item.daily && !is_valid_iso_day(&item.daily_day) && is_valid_iso_day(today) {
            item.daily_day = today.to_string();
        }
        Ok(())
    }

    pub fn delete(&mut self, page: u8, row: u8) -> Result<()> {
        let item = &mut self.pages[page_index(page)?].items[row_index(row)?];
        item.clear();
        Ok(())
    }

    pub fn toggle_daily(&mut self, page: u8, row: u8, today: &str) -> Result<bool> {
        let item = &mut self.pages[page_index(page)?].items[row_index(row)?];
        if item.is_empty() {
            item.daily = false;
            item.daily_day.clear();
            return Ok(false);
        }
        item.daily = !item.daily;
        if item.daily {
            if !is_valid_iso_day(&item.daily_day) && is_valid_iso_day(today) {
                item.daily_day = today.to_string();
            }
        } else {
            item.daily_day.clear();
        }
        Ok(item.daily)
    }

    pub fn move_up(&mut self, page: u8, row: u8) -> Result<bool> {
        let r = row_index(row)?;
        if r == 0 {
            return Ok(false);
        }
        self.pages[page_index(page)?].items.swap(r, r - 1);
        Ok(true)
    }

    pub fn move_down(&mut self, page: u8, row: u8) -> Result<bool> {
        let r = row_index(row)?;
        if r + 1 >= NOTES_ROWS_PER_PAGE {
            return Ok(false);
        }
        self.pages[page_index(page)?].items.swap(r, r + 1);
        Ok(true)
    }

    /// Clears completed one-time tasks only; daily tasks are preserved.
    pub fn clear_completed(&mut self, page: u8) -> Result<usize> {
        let mut cleared = 0usize;
        for item in &mut self.pages[page_index(page)?].items {
            if !item.is_empty() && item.completed && !item.daily {
                item.clear();
                cleared += 1;
            }
        }
        Ok(cleared)
    }

    /// Clears every row on the selected page.
    pub fn clear_all(&mut self, page: u8) -> Result<usize> {
        let mut cleared = 0usize;
        for item in &mut self.pages[page_index(page)?].items {
            if !item.is_empty() {
                cleared += 1;
            }
            item.clear();
        }
        Ok(cleared)
    }
}

/// Parses a single legacy Rainmeter `Notes\Data\Page{1..3}.inc` file (read-only).
pub fn parse_legacy_notes_page_bytes(page: u8, bytes: &[u8]) -> Result<NotePage> {
    let _ = page_index(page)?;
    let (text, _encoding) = decode_text_bytes(bytes).map_err(anyhow::Error::msg)?;
    let mut parsed = NotePage::default_for(page);
    let mut in_vars = false;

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
        let Some((raw_key, raw_val)) = trimmed.split_once('=') else {
            continue;
        };
        let key = raw_key.trim().to_ascii_lowercase();
        let val = raw_val.trim_end_matches(['\r', '\n']);

        if key == "pagetitle" || key == "title" {
            let clean = sanitize_single_line(val);
            if !clean.is_empty() {
                parsed.title = clean;
            }
        } else if let Some(idx_str) = key.strip_prefix("note")
            && let Ok(row) = idx_str.parse::<u8>()
            && let Ok(r) = row_index(row)
        {
            parsed.items[r].text = sanitize_single_line(val);
        } else if let Some(idx_str) = key.strip_prefix("status")
            && let Ok(row) = idx_str.parse::<u8>()
            && let Ok(r) = row_index(row)
        {
            parsed.items[r].completed = val.trim() == "1";
        } else if let Some(idx_str) = key.strip_prefix("dailyday")
            && let Ok(row) = idx_str.parse::<u8>()
            && let Ok(r) = row_index(row)
        {
            let trimmed_day = val.trim();
            parsed.items[r].daily_day = if is_valid_iso_day(trimmed_day) {
                trimmed_day.to_string()
            } else {
                String::new()
            };
        } else if let Some(idx_str) = key.strip_prefix("daily")
            && let Ok(row) = idx_str.parse::<u8>()
            && let Ok(r) = row_index(row)
        {
            parsed.items[r].daily = val.trim() == "1";
        }
    }

    Ok(parsed)
}

/// Non-destructively reads legacy Rainmeter `Notes\Data\Page{1..3}.inc` into a `NotesDocument`.
pub fn import_legacy_notes_dir(legacy_data_dir: &Path) -> Result<(NotesDocument, usize)> {
    let mut doc = NotesDocument::default();
    let mut imported_pages = 0usize;
    for page in 1..=NOTES_PAGE_COUNT as u8 {
        let path = legacy_data_dir.join(format!("Page{page}.inc"));
        if !path.is_file() {
            continue;
        }
        let bytes =
            fs::read(&path).with_context(|| format!("reading legacy {}", path.display()))?;
        doc.pages[(page - 1) as usize] = parse_legacy_notes_page_bytes(page, &bytes)?;
        imported_pages += 1;
    }
    Ok((doc.normalized(), imported_pages))
}

/// Read-only inspection source descriptor for diagnostics (`--dump-notes`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotesSource {
    Json,
    LegacyRainmeter,
    DefaultEmpty,
}

impl NotesSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Json => "notes.json",
            Self::LegacyRainmeter => "legacy Page{1..3}.inc (read-only)",
            Self::DefaultEmpty => "default empty",
        }
    }
}

/// Loads `notes.json` read-only if present; otherwise inspects legacy Rainmeter pages without writing.
pub fn load_notes_readonly(
    notes_path: &Path,
    legacy_data_dir: Option<&Path>,
) -> Result<(NotesDocument, NotesSource)> {
    if notes_path.is_file() {
        let bytes =
            fs::read(notes_path).with_context(|| format!("reading {}", notes_path.display()))?;
        let doc: NotesDocument = serde_json::from_slice(&bytes)
            .with_context(|| format!("parsing {}", notes_path.display()))?;
        return Ok((doc.normalized(), NotesSource::Json));
    }
    if let Some(dir) = legacy_data_dir
        && dir.is_dir()
    {
        let (doc, imported_pages) = import_legacy_notes_dir(dir)?;
        if imported_pages > 0 {
            return Ok((doc, NotesSource::LegacyRainmeter));
        }
    }
    Ok((NotesDocument::default(), NotesSource::DefaultEmpty))
}

/// Atomic file-backed Notes store with single-step `.undo` snapshot swap.
#[derive(Debug, Clone)]
pub struct NotesStore {
    path: PathBuf,
    undo_path: PathBuf,
    doc: NotesDocument,
    reset_hour: u8,
}

impl NotesStore {
    /// Opens `path`, importing non-destructively from `legacy_data_dir` if `path` does not exist yet.
    /// Applies DST-safe rollover for `local_now` and persists atomically if imported or rolled over.
    pub fn load_or_import(
        path: PathBuf,
        legacy_data_dir: Option<&Path>,
        reset_hour: u8,
        local_now: &Zoned,
    ) -> Result<Self> {
        let undo_path = notes_undo_path(&path);
        let reset_hour = reset_hour.min(23);
        let today = notes_day(reset_hour, local_now);

        let (mut doc, should_save) = if path.is_file() {
            let bytes = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
            let parsed: NotesDocument = serde_json::from_slice(&bytes)
                .with_context(|| format!("parsing {}", path.display()))?;
            (parsed.normalized(), false)
        } else if let Some(dir) = legacy_data_dir
            && dir.is_dir()
        {
            let (imported, pages_found) = import_legacy_notes_dir(dir)?;
            (imported, pages_found > 0)
        } else {
            (NotesDocument::default(), false)
        };

        let rollover = doc.apply_rollover(&today);
        let store = Self {
            path,
            undo_path,
            doc,
            reset_hour,
        };
        if should_save || rollover.changed() {
            store.save_current_atomic()?;
        }
        Ok(store)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn undo_path(&self) -> &Path {
        &self.undo_path
    }

    pub fn document(&self) -> &NotesDocument {
        &self.doc
    }

    pub fn reset_hour(&self) -> u8 {
        self.reset_hour
    }

    pub fn set_reset_hour(&mut self, hour: u8) {
        self.reset_hour = hour.min(23);
    }

    pub fn has_undo(&self) -> bool {
        self.undo_path.is_file()
    }

    /// Counts non-empty (trimmed) items on `page` (`0` for out-of-range pages).
    pub fn page_used_count(&self, page: u8) -> usize {
        self.doc.page_used_count(page)
    }

    /// Returns the first `1..=5` row slot on `page` whose trimmed text is empty.
    pub fn first_empty_row(&self, page: u8) -> Option<u8> {
        self.doc.first_empty_row(page)
    }

    /// Chooses the default destination page for quick-capture (`active_page` if free,
    /// else first non-full page in `1..=3`, else `active_page`).
    pub fn pick_quick_capture_page(&self) -> u8 {
        self.doc.pick_quick_capture_page()
    }

    /// Appends a note into the first empty `1..=5` slot on `page` (`completed = false`,
    /// `daily = false`) and persists via `commit_with_undo` (`.undo` + atomic `notes.json`).
    pub fn append_to_page(
        &mut self,
        page: u8,
        text: &str,
        _local_now: &Zoned,
    ) -> std::result::Result<u8, NotesAppendError> {
        let prev = self.doc.clone();
        let mut next = prev.clone();
        let row = next.append_to_page(page, text)?;
        self.commit_with_undo(prev, next)
            .map_err(|err| NotesAppendError::Storage(format!("{err:#}")))?;
        Ok(row)
    }

    /// Checks and applies daily rollover; persists atomically only when a field changed.
    pub fn rollover_if_needed(&mut self, local_now: &Zoned) -> Result<NotesRolloverReport> {
        let today = notes_day(self.reset_hour, local_now);
        let report = self.doc.apply_rollover(&today);
        if report.changed() {
            self.save_current_atomic()?;
        }
        Ok(report)
    }

    pub fn set_active_page(&mut self, page: u8) -> Result<()> {
        let prev = self.doc.clone();
        self.doc.set_active_page(page)?;
        if self.doc != prev {
            self.save_current_atomic()?;
        }
        Ok(())
    }

    pub fn set_page_title(&mut self, page: u8, title: &str) -> Result<()> {
        let prev = self.doc.clone();
        let mut next = prev.clone();
        next.set_page_title(page, title)?;
        if next != prev {
            self.commit_with_undo(prev, next)?;
        }
        Ok(())
    }

    pub fn toggle(&mut self, page: u8, row: u8) -> Result<bool> {
        let prev = self.doc.clone();
        let mut next = prev.clone();
        let state = next.toggle(page, row)?;
        if next != prev {
            self.commit_with_undo(prev, next)?;
        }
        Ok(state)
    }

    pub fn edit(&mut self, page: u8, row: u8, text: &str, local_now: &Zoned) -> Result<()> {
        let today = notes_day(self.reset_hour, local_now);
        let prev = self.doc.clone();
        let mut next = prev.clone();
        next.edit(page, row, text, &today)?;
        if next != prev {
            self.commit_with_undo(prev, next)?;
        }
        Ok(())
    }

    pub fn delete(&mut self, page: u8, row: u8) -> Result<()> {
        let prev = self.doc.clone();
        let mut next = prev.clone();
        next.delete(page, row)?;
        if next != prev {
            self.commit_with_undo(prev, next)?;
        }
        Ok(())
    }

    pub fn toggle_daily(&mut self, page: u8, row: u8, local_now: &Zoned) -> Result<bool> {
        let today = notes_day(self.reset_hour, local_now);
        let prev = self.doc.clone();
        let mut next = prev.clone();
        let daily = next.toggle_daily(page, row, &today)?;
        if next != prev {
            self.commit_with_undo(prev, next)?;
        }
        Ok(daily)
    }

    pub fn move_up(&mut self, page: u8, row: u8) -> Result<bool> {
        let prev = self.doc.clone();
        let mut next = prev.clone();
        let moved = next.move_up(page, row)?;
        if moved && next != prev {
            self.commit_with_undo(prev, next)?;
        }
        Ok(moved)
    }

    pub fn move_down(&mut self, page: u8, row: u8) -> Result<bool> {
        let prev = self.doc.clone();
        let mut next = prev.clone();
        let moved = next.move_down(page, row)?;
        if moved && next != prev {
            self.commit_with_undo(prev, next)?;
        }
        Ok(moved)
    }

    pub fn clear_completed(&mut self, page: u8) -> Result<usize> {
        let prev = self.doc.clone();
        let mut next = prev.clone();
        let cleared = next.clear_completed(page)?;
        if cleared > 0 {
            self.commit_with_undo(prev, next)?;
        }
        Ok(cleared)
    }

    pub fn clear_all(&mut self, page: u8) -> Result<usize> {
        let prev = self.doc.clone();
        let mut next = prev.clone();
        let cleared = next.clear_all(page)?;
        if cleared > 0 {
            self.commit_with_undo(prev, next)?;
        }
        Ok(cleared)
    }

    /// Single-step `.undo` snapshot swap: swaps `notes.json` and `notes.json.undo`.
    /// Calling `undo()` again swaps back (redo).
    pub fn undo(&mut self) -> Result<bool> {
        if !self.undo_path.is_file() {
            return Ok(false);
        }
        let undo_bytes = fs::read(&self.undo_path)
            .with_context(|| format!("reading undo snapshot {}", self.undo_path.display()))?;
        let restored: NotesDocument = serde_json::from_slice(&undo_bytes)
            .with_context(|| format!("parsing undo snapshot {}", self.undo_path.display()))?;
        let restored = restored.normalized();

        let current_bytes = serde_json::to_vec_pretty(&self.doc)?;
        write_bytes_atomic(&self.undo_path, &current_bytes)?;
        let restored_bytes = serde_json::to_vec_pretty(&restored)?;
        write_bytes_atomic(&self.path, &restored_bytes)?;
        self.doc = restored;
        Ok(true)
    }

    fn commit_with_undo(&mut self, prev: NotesDocument, next: NotesDocument) -> Result<()> {
        let prev_bytes = serde_json::to_vec_pretty(&prev)?;
        write_bytes_atomic(&self.undo_path, &prev_bytes)?;
        let next_bytes = serde_json::to_vec_pretty(&next)?;
        write_bytes_atomic(&self.path, &next_bytes)?;
        self.doc = next;
        Ok(())
    }

    fn save_current_atomic(&self) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(&self.doc)?;
        write_bytes_atomic(&self.path, &bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_ID: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let n = TEST_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "slatehud_notes_test_{label}_{}_{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn zoned_utc(s: &str) -> Zoned {
        s.parse::<jiff::civil::DateTime>()
            .unwrap()
            .to_zoned(jiff::tz::TimeZone::UTC)
            .unwrap()
    }

    #[test]
    fn daily_rollover_at_04_00_preserves_first_use_and_resets_stale_daily() {
        let before_4 = zoned_utc("2026-12-25T03:59:59");
        let at_4 = zoned_utc("2026-12-25T04:00:00");
        assert_eq!(notes_day(4, &before_4), "2026-12-24");
        assert_eq!(notes_day(4, &at_4), "2026-12-25");

        let mut doc = NotesDocument::default();
        doc.pages[0].items[0] = NoteItem {
            text: "Hydrate".to_string(),
            completed: true,
            daily: true,
            daily_day: "2026-12-24".to_string(),
        };
        doc.pages[0].items[1] = NoteItem {
            text: "Stretch".to_string(),
            completed: true,
            daily: true,
            daily_day: String::new(), // first use
        };
        doc.pages[0].items[2] = NoteItem {
            text: "One-time task".to_string(),
            completed: true,
            daily: false,
            daily_day: String::new(),
        };

        let r1 = doc.apply_rollover(&notes_day(4, &before_4));
        assert_eq!(r1.reset_completed, 0);
        assert_eq!(r1.initialized_days, 1);
        assert!(doc.pages[0].items[0].completed);
        assert!(doc.pages[0].items[1].completed); // first use preserved
        assert_eq!(doc.pages[0].items[1].daily_day, "2026-12-24");

        let r2 = doc.apply_rollover(&notes_day(4, &at_4));
        assert_eq!(r2.reset_completed, 2);
        assert!(!doc.pages[0].items[0].completed);
        assert_eq!(doc.pages[0].items[0].daily_day, "2026-12-25");
        assert!(!doc.pages[0].items[1].completed);
        assert_eq!(doc.pages[0].items[1].daily_day, "2026-12-25");
        assert!(doc.pages[0].items[2].completed); // non-daily untouched
    }

    #[test]
    fn clear_completed_preserves_daily_tasks() {
        let mut doc = NotesDocument::default();
        doc.pages[0].items[0] = NoteItem {
            text: "One-time done".to_string(),
            completed: true,
            daily: false,
            daily_day: String::new(),
        };
        doc.pages[0].items[1] = NoteItem {
            text: "Daily done".to_string(),
            completed: true,
            daily: true,
            daily_day: "2026-12-25".to_string(),
        };
        doc.pages[0].items[2] = NoteItem {
            text: "One-time open".to_string(),
            completed: false,
            daily: false,
            daily_day: String::new(),
        };

        let cleared = doc.clear_completed(1).unwrap();
        assert_eq!(cleared, 1);
        assert!(doc.pages[0].items[0].is_empty());
        assert_eq!(doc.pages[0].items[1].text, "Daily done");
        assert!(doc.pages[0].items[1].completed);
        assert_eq!(doc.pages[0].items[2].text, "One-time open");
    }

    #[test]
    fn undo_snapshot_swaps_and_supports_toggle_redo() {
        let dir = temp_dir("undo");
        let path = dir.join("notes.json");
        let t = zoned_utc("2026-12-25T10:00:00");
        let mut store = NotesStore::load_or_import(path.clone(), None, 4, &t).unwrap();

        store.edit(1, 1, "Write Rust", &t).unwrap();
        store.toggle_daily(1, 1, &t).unwrap();
        store.edit(1, 2, "Test undo", &t).unwrap();
        store.move_down(1, 1).unwrap();
        assert_eq!(store.document().pages[0].items[0].text, "Test undo");
        assert_eq!(store.document().pages[0].items[1].text, "Write Rust");
        assert!(store.has_undo());

        store.clear_all(1).unwrap();
        assert_eq!(store.document().pages[0].non_empty_count(), 0);

        assert!(store.undo().unwrap());
        assert_eq!(store.document().pages[0].non_empty_count(), 2);
        assert_eq!(store.document().pages[0].items[1].text, "Write Rust");

        // Second undo swaps back (redo).
        assert!(store.undo().unwrap());
        assert_eq!(store.document().pages[0].non_empty_count(), 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_utf16le_notes_import_is_non_destructive() {
        let dir = temp_dir("legacy");
        let legacy = dir.join("legacy");
        fs::create_dir_all(&legacy).unwrap();
        let p1 = "[Variables]\r\nPageTitle=TODAY\r\nNote1=Morning run\r\nStatus1=1\r\nDaily1=1\r\nDailyDay1=2026-12-24\r\n";
        let mut bytes = vec![0xFFu8, 0xFE];
        for u in p1.encode_utf16() {
            bytes.extend_from_slice(&u.to_le_bytes());
        }
        let legacy_file = legacy.join("Page1.inc");
        fs::write(&legacy_file, &bytes).unwrap();

        let new_json = dir.join("data").join("notes.json");
        let at_4 = zoned_utc("2026-12-25T05:00:00");
        let store =
            NotesStore::load_or_import(new_json.clone(), Some(&legacy), 4, &at_4).unwrap();
        assert_eq!(store.document().pages[0].title, "TODAY");
        assert_eq!(store.document().pages[0].items[0].text, "Morning run");
        assert!(!store.document().pages[0].items[0].completed); // rolled over!
        assert_eq!(store.document().pages[0].items[0].daily_day, "2026-12-25");

        // Legacy file remains byte-identical.
        assert_eq!(fs::read(&legacy_file).unwrap(), bytes);
        assert!(new_json.is_file());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn append_to_page_fills_gaps_sequentially_rejects_full_and_empty_and_supports_undo() {
        let dir = temp_dir("append");
        let path = dir.join("notes.json");
        let t = zoned_utc("2026-12-25T10:00:00");
        let mut store = NotesStore::load_or_import(path.clone(), None, 4, &t).unwrap();

        // Rejects empty/whitespace-only text without modifying disk or undo state.
        assert_eq!(
            store.append_to_page(1, "   \t\r\n  ", &t),
            Err(NotesAppendError::EmptyText)
        );
        assert_eq!(store.page_used_count(1), 0);
        assert_eq!(store.first_empty_row(1), Some(1));
        assert!(!store.has_undo());

        // Rejects out-of-range pages.
        assert_eq!(
            store.append_to_page(0, "Bad page", &t),
            Err(NotesAppendError::InvalidPage(0))
        );
        assert_eq!(
            store.append_to_page(4, "Bad page", &t),
            Err(NotesAppendError::InvalidPage(4))
        );

        // Pre-populate rows 1 and 3 so row 2 is an empty gap.
        store.edit(1, 1, "First", &t).unwrap();
        store.edit(1, 3, "Third", &t).unwrap();
        assert_eq!(store.page_used_count(1), 2);
        assert_eq!(store.first_empty_row(1), Some(2));

        // First append fills the gap at row 2 (sanitized, completed = false, daily = false).
        let r_gap = store.append_to_page(1, "  Second\tline\n ", &t).unwrap();
        assert_eq!(r_gap, 2);
        let row2 = &store.document().pages[0].items[1];
        assert_eq!(row2.text, "Second line");
        assert!(!row2.completed);
        assert!(!row2.daily);
        assert!(row2.daily_day.is_empty());

        // Subsequent appends fill rows 4 and 5 sequentially.
        assert_eq!(store.append_to_page(1, "Fourth", &t), Ok(4));
        assert_eq!(store.append_to_page(1, "Fifth", &t), Ok(5));
        assert_eq!(store.page_used_count(1), 5);
        assert_eq!(store.first_empty_row(1), None);

        // 6th item is rejected with PageFull carrying page number & page title.
        assert_eq!(
            store.append_to_page(1, "Sixth overflow", &t),
            Err(NotesAppendError::PageFull {
                page: 1,
                title: "TASKS".to_string(),
            })
        );
        assert_eq!(store.page_used_count(1), 5);

        // `.undo` restores prior state (before "Fifth" was appended).
        assert!(store.has_undo());
        assert!(store.undo().unwrap());
        assert_eq!(store.page_used_count(1), 4);
        assert_eq!(store.first_empty_row(1), Some(5));
        assert!(store.document().pages[0].items[4].is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pick_quick_capture_page_prefers_active_then_first_free_then_active_if_all_full() {
        let mut doc = NotesDocument::default();
        doc.set_active_page(2).unwrap();

        // Active page (2) has room -> returns 2.
        assert_eq!(doc.pick_quick_capture_page(), 2);

        // Fill page 2 (5/5): falls back to first page with a free slot (page 1).
        for i in 1..=NOTES_ROWS_PER_PAGE {
            assert_eq!(doc.append_to_page(2, &format!("Note {i}")), Ok(i as u8));
        }
        assert_eq!(doc.page_used_count(2), 5);
        assert_eq!(doc.pick_quick_capture_page(), 1);

        // Also fill page 1 (5/5): falls back to page 3.
        for i in 1..=NOTES_ROWS_PER_PAGE {
            assert_eq!(doc.append_to_page(1, &format!("Task {i}")), Ok(i as u8));
        }
        assert_eq!(doc.pick_quick_capture_page(), 3);

        // Fill page 3 (5/5) too: all 3 full -> stays on active_page (2).
        for i in 1..=NOTES_ROWS_PER_PAGE {
            assert_eq!(doc.append_to_page(3, &format!("Idea {i}")), Ok(i as u8));
        }
        assert_eq!(doc.pick_quick_capture_page(), 2);
    }
}
