//! Pure domain logic for media playback state, session selection, window-focus
//! scoring, artwork magic-byte sniffing, 12-bin HSL dominant color extraction,
//! iTunes artwork query/matching, and cover cache garbage collection.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::config::default_cache_dir;

/// Playback position lead (ms) added when playing to compensate for sampling/draw delay.
pub const PLAYER_POSITION_LEAD_MS: u64 = 500;
/// Minimum interval (ms) between timeline-event wakeups.
pub const PLAYER_TIMELINE_THROTTLE_MS: u64 = 250;
/// Maximum SMTC thumbnail byte size accepted (32 MiB).
pub const MAX_SMTC_THUMBNAIL_BYTES: usize = 32 * 1024 * 1024;
/// Maximum HTTP artwork byte size accepted (16 MiB).
pub const MAX_HTTP_ARTWORK_BYTES: usize = 16 * 1024 * 1024;
/// HTTP timeout for iTunes artwork lookup and image fetch.
pub const ARTWORK_HTTP_TIMEOUT_MS: i32 = 4000;
/// Maximum redirects permitted for iTunes artwork requests (no HTTPS->HTTP downgrade).
pub const ARTWORK_MAX_REDIRECTS: usize = 3;
/// Number of newest cached covers always retained during GC.
pub const COVER_CACHE_KEEP_NEWEST: usize = 8;
/// Age threshold (seconds) below which cached covers are always retained during GC.
pub const COVER_CACHE_MAX_AGE_SECS: u64 = 300;
/// Default max session count advertised to the UI.
pub const MAX_SESSION_LIST_ENTRIES: usize = 8;

/// Default cover cache directory: `%LOCALAPPDATA%\SlateHUD\Cache\Covers\`.
pub fn default_cover_cache_dir() -> PathBuf {
    default_cache_dir().join("Covers")
}

/// Playback status reported by SMTC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlaybackState {
    #[default]
    Stopped = 0,
    Playing = 1,
    Paused = 2,
}

impl PlaybackState {
    pub const fn as_code(self) -> u8 {
        self as u8
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stopped => "Stopped",
            Self::Playing => "Playing",
            Self::Paused => "Paused",
        }
    }
}

impl fmt::Display for PlaybackState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Auto-repeat mode reported by SMTC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RepeatMode {
    #[default]
    Off = 0,
    Track = 1,
    List = 2,
}

impl RepeatMode {
    pub const fn as_code(self) -> u8 {
        self as u8
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Track => "Track",
            Self::List => "List",
        }
    }

    /// Cycle order matching legacy `MediaHelper.cs`: Off -> List -> Track -> Off.
    pub const fn next(self) -> Self {
        match self {
            Self::Off => Self::List,
            Self::List => Self::Track,
            Self::Track => Self::Off,
        }
    }
}

impl fmt::Display for RepeatMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Control capabilities exposed by the active SMTC session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MediaControlsCaps {
    pub previous: bool,
    pub play_pause: bool,
    pub next: bool,
    pub seek: bool,
    pub shuffle: bool,
    pub repeat: bool,
}

/// Summary of one available SMTC media session.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MediaSessionInfo {
    pub id: String,
    pub friendly_name: String,
    pub playing: bool,
    pub is_music: bool,
    pub is_current: bool,
}

/// Complete snapshot of the active SMTC media session and artwork state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaSnapshot {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub state: PlaybackState,
    pub position_ms: u64,
    pub duration_ms: u64,
    pub progress_pct: u8,
    pub cover_path: Option<PathBuf>,
    pub cover_accent: Option<[u8; 3]>,
    pub player_id: String,
    pub player_name: String,
    pub locked: bool,
    pub session_count: usize,
    pub sessions: Vec<MediaSessionInfo>,
    pub caps: MediaControlsCaps,
    pub can_shuffle: bool,
    pub can_repeat: bool,
    pub shuffle: bool,
    pub repeat: RepeatMode,
}

impl Default for MediaSnapshot {
    fn default() -> Self {
        Self::no_track()
    }
}

impl MediaSnapshot {
    pub fn no_track() -> Self {
        Self {
            title: "No Track Playing".to_string(),
            artist: "Unknown Artist".to_string(),
            album: String::new(),
            state: PlaybackState::Stopped,
            position_ms: 0,
            duration_ms: 0,
            progress_pct: 0,
            cover_path: None,
            cover_accent: None,
            player_id: String::new(),
            player_name: String::new(),
            locked: false,
            session_count: 0,
            sessions: Vec::new(),
            caps: MediaControlsCaps::default(),
            can_shuffle: false,
            can_repeat: false,
            shuffle: false,
            repeat: RepeatMode::Off,
        }
    }
}

/// Control commands dispatched to the SMTC worker thread.
#[derive(Debug, Clone, PartialEq)]
pub enum MediaCommand {
    PlayPause,
    Next,
    Prev,
    SeekPercent(f32),
    ToggleShuffle,
    CycleRepeat,
    NextPlayer,
    SelectPlayer(String),
    ToggleLockPlayer,
    ResetPlayer,
    FocusPlayer,
    RefetchCover,
}

/// State of the default Windows Core Audio render endpoint.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioEndpointState {
    /// Master volume scalar clamped to `0.0..=1.0`.
    pub volume: f32,
    pub muted: bool,
    pub device_name: String,
    pub device_id: String,
}

impl Default for AudioEndpointState {
    fn default() -> Self {
        Self {
            volume: 0.0,
            muted: false,
            device_name: "Unknown Device".to_string(),
            device_id: String::new(),
        }
    }
}

impl AudioEndpointState {
    pub fn volume_percent(&self) -> u8 {
        (self.volume.clamp(0.0, 1.0) * 100.0).round() as u8
    }
}

/// Persisted preferred/locked SMTC player ID.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PlayerPreference {
    pub id: String,
    pub locked: bool,
}

impl PlayerPreference {
    /// Parses the legacy/shared `media_player.txt` format (`LOCK=<id>`, `PREFER=<id>`, or `<id>`).
    pub fn parse(raw: &str) -> Self {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Self::default();
        }
        if let Some(rest) = strip_prefix_ignore_ascii_case(trimmed, "LOCK=") {
            return Self {
                id: rest.trim().to_string(),
                locked: true,
            };
        }
        if let Some(rest) = strip_prefix_ignore_ascii_case(trimmed, "PREFER=") {
            return Self {
                id: rest.trim().to_string(),
                locked: false,
            };
        }
        Self {
            id: trimmed.to_string(),
            locked: false,
        }
    }

    pub fn format(&self) -> String {
        let id = self.id.trim();
        if id.is_empty() {
            String::new()
        } else if self.locked {
            format!("LOCK={id}")
        } else {
            id.to_string()
        }
    }
}

fn strip_prefix_ignore_ascii_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
    {
        s.get(prefix.len()..)
    } else {
        None
    }
}

fn strip_suffix_ignore_ascii_case<'a>(s: &'a str, suffix: &str) -> Option<&'a str> {
    let split = s.len().checked_sub(suffix.len())?;
    if s.get(split..)
        .is_some_and(|tail| tail.eq_ignore_ascii_case(suffix))
    {
        s.get(..split)
    } else {
        None
    }
}

/// Removes line breaks and legacy delimiter sequences from SMTC metadata strings.
pub fn clean_media_text(input: &str, fallback: &str) -> String {
    if input.trim().is_empty() {
        return fallback.to_string();
    }
    let cleaned = input
        .replace(['\r', '\n'], " ")
        .replace("||", " ");
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

/// Formats a duration in milliseconds as `MM:SS` or `H:MM:SS`.
pub fn format_duration_ms(ms: u64) -> String {
    let total_secs = ms / 1000;
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    if hours >= 1 {
        format!("{hours}:{mins:02}:{secs:02}")
    } else {
        format!("{mins:02}:{secs:02}")
    }
}

/// Computes `(position_ms, duration_ms, progress_pct)` with live interpolation
/// and optional `500 ms` playback lead matching `MediaHelper.cs`.
pub fn interpolate_position_ms(
    raw_pos_ms: u64,
    start_ms: u64,
    end_ms: u64,
    state: PlaybackState,
    elapsed_since_update_ms: Option<u64>,
    lead_ms: u64,
) -> (u64, u64, u8) {
    let dur_ms = end_ms.saturating_sub(start_ms);
    let mut pos_ms = raw_pos_ms.saturating_sub(start_ms);
    if state == PlaybackState::Playing {
        if let Some(elapsed) = elapsed_since_update_ms
            && elapsed < 3_600_000
        {
            pos_ms = pos_ms.saturating_add(elapsed);
        }
        pos_ms = pos_ms.saturating_add(lead_ms);
    }
    if dur_ms > 0 {
        if pos_ms > dur_ms {
            pos_ms = dur_ms;
        }
        let pct = ((pos_ms as f64 / dur_ms as f64) * 100.0)
            .round()
            .clamp(0.0, 100.0) as u8;
        (pos_ms, dur_ms, pct)
    } else {
        (pos_ms, 0, 0)
    }
}

/// Calculates seek position in 100-ns WinRT ticks for a `0..=100` percentage.
pub fn calculate_seek_ticks(start_ticks: i64, end_ticks: i64, percent: f32) -> i64 {
    let pct = f64::from(percent.clamp(0.0, 100.0));
    let span = end_ticks.saturating_sub(start_ticks) as f64;
    start_ticks.saturating_add((span * (pct / 100.0)) as i64)
}

/// Returns true when the SMTC source ID matches a known music player.
pub fn is_music_app(id: &str) -> bool {
    if id.is_empty() {
        return false;
    }
    let lower = id.to_ascii_lowercase();
    const KEYWORDS: &[&str] = &[
        "youtube",
        "pear",
        "spotify",
        "applemusic",
        "zunemusic",
        "tidal",
        "deezer",
        "qobuz",
        "amazonmusic",
        "musicbee",
        "foobar2000",
        "aimp",
        "winamp",
        "vlc",
        "dopamine",
        "cider",
        "plexamp",
        "audacious",
        "mediamonkey",
        "soundcloud",
        "itunes",
        "groove",
    ];
    KEYWORDS.iter().any(|k| lower.contains(k))
}

/// Returns true when the SMTC source ID corresponds to a web browser.
pub fn is_browser_player(id: &str) -> bool {
    if id.is_empty() {
        return false;
    }
    let lower = id.to_ascii_lowercase();
    const BROWSERS: &[&str] = &[
        "brave", "chrome", "edge", "firefox", "opera", "vivaldi", "browser",
    ];
    BROWSERS.iter().any(|b| lower.contains(b))
}

fn is_browser_aumid(lower: &str) -> bool {
    ["msedge", "chrome", "brave", "firefox", "opera", "vivaldi"]
        .iter()
        .any(|b| lower.contains(b))
}

/// Human-readable display name for an SMTC source app ID.
pub fn friendly_player_name(id: &str) -> String {
    let trimmed = id.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let lower = trimmed.to_ascii_lowercase();
    let mapped = if lower == "com.github.th-ch.youtube-music"
        || lower.contains("youtube-music")
        || lower.contains("youtubemusic")
        || lower.contains("pear")
    {
        Some("YouTube Music")
    } else if lower.contains("ytm-rs") || lower.contains("ytm_rs") || lower.contains("aeri") {
        Some("Aeri")
    } else if lower.contains("spotify") {
        Some("Spotify")
    } else if lower.contains("applemusic") {
        Some("Apple Music")
    } else if lower.contains("zunemusic")
        || lower.contains("windowsmediaplayer")
        || lower.contains("media.player")
    {
        Some("Media Player")
    } else if lower.contains("tidal") {
        Some("TIDAL")
    } else if lower.contains("deezer") {
        Some("Deezer")
    } else if lower.contains("qobuz") {
        Some("Qobuz")
    } else if lower.contains("amazonmusic") {
        Some("Amazon Music")
    } else if lower.contains("musicbee") {
        Some("MusicBee")
    } else if lower.contains("foobar2000") {
        Some("foobar2000")
    } else if lower.contains("aimp") {
        Some("AIMP")
    } else if lower.contains("vlc") {
        Some("VLC")
    } else if lower.contains("cider") {
        Some("Cider")
    } else if lower.contains("plexamp") {
        Some("Plexamp")
    } else if lower.contains("winamp") {
        Some("Winamp")
    } else if lower.contains("dopamine") {
        Some("Dopamine")
    } else if lower.contains("audacious") {
        Some("Audacious")
    } else if lower.contains("mediamonkey") {
        Some("MediaMonkey")
    } else if lower.contains("soundcloud") {
        Some("SoundCloud")
    } else if lower.contains("itunes") {
        Some("iTunes")
    } else if lower.contains("msedge") {
        Some("Edge")
    } else if lower.contains("chrome") {
        Some("Chrome")
    } else if lower.contains("brave") {
        Some("Brave")
    } else if lower.contains("firefox") {
        Some("Firefox")
    } else if lower.contains("opera") {
        Some("Opera")
    } else if lower.contains("vivaldi") {
        Some("Vivaldi")
    } else if lower.contains("discord") {
        Some("Discord")
    } else {
        None
    };

    if let Some(name) = mapped {
        return name.to_string();
    }

    let mut s = trimmed;
    if let Some(pos) = s.rfind(['\\', '/'])
        && pos + 1 < s.len()
    {
        s = &s[pos + 1..];
    }
    if let (Some(bang), Some(underscore)) = (s.find('!'), s.find('_'))
        && bang > 0
        && underscore > 0
        && underscore < bang
    {
        let mut pkg = &s[..underscore];
        if let Some(dot) = pkg.rfind('.')
            && dot + 1 < pkg.len()
        {
            pkg = &pkg[dot + 1..];
        }
        if !pkg.trim().is_empty() {
            s = pkg;
        }
    }
    if let Some(stem) = strip_suffix_ignore_ascii_case(s, ".exe")
        && !stem.is_empty()
    {
        s = stem;
    }
    clean_media_text(s, "Media player")
}

/// Selects the best SMTC session index using the exact priority rules from `MediaHelper.cs`.
pub fn choose_session_index(
    candidates: &[MediaSessionInfo],
    pref: &PlayerPreference,
) -> Option<usize> {
    if candidates.is_empty() {
        return None;
    }
    if pref.locked && !pref.id.is_empty() {
        if let Some(idx) = candidates
            .iter()
            .position(|c| c.id.eq_ignore_ascii_case(&pref.id))
        {
            return Some(idx);
        }
    }
    if !pref.id.is_empty() {
        if let Some(idx) = candidates
            .iter()
            .position(|c| c.playing && c.id.eq_ignore_ascii_case(&pref.id))
        {
            return Some(idx);
        }
    }
    if let Some(idx) = candidates.iter().position(|c| c.playing && c.is_music) {
        return Some(idx);
    }
    if let Some(idx) = candidates.iter().position(|c| c.playing) {
        return Some(idx);
    }
    if !pref.id.is_empty() {
        if let Some(idx) = candidates
            .iter()
            .position(|c| c.id.eq_ignore_ascii_case(&pref.id))
        {
            return Some(idx);
        }
    }
    if let Some(idx) = candidates.iter().position(|c| c.is_music) {
        return Some(idx);
    }
    if let Some(idx) = candidates.iter().position(|c| c.is_current) {
        return Some(idx);
    }
    Some(0)
}

/// Candidate process names (without `.exe`) used to find windows for `FocusPlayer`.
pub fn candidate_process_names(aumid: &str) -> Vec<String> {
    let mut names = Vec::new();
    let trimmed = aumid.trim();
    if trimmed.is_empty() {
        return names;
    }
    let lower = trimmed.to_ascii_lowercase();
    let is_browser = is_browser_aumid(&lower);
    let push_unique = |list: &mut Vec<String>, val: &str| {
        if !val.is_empty() && !list.iter().any(|x| x.eq_ignore_ascii_case(val)) {
            list.push(val.to_string());
        }
    };

    if !is_browser && (lower.contains("youtube") || lower.contains("pear")) {
        for n in [
            "YouTube Music",
            "YouTubeMusic",
            "youtube-music",
            "Pear Desktop",
            "PearDesktop",
        ] {
            push_unique(&mut names, n);
        }
    }
    if lower.contains("spotify") {
        push_unique(&mut names, "Spotify");
    }
    if lower.contains("applemusic") {
        push_unique(&mut names, "AppleMusic");
    }
    if lower.contains("zunemusic") || lower.contains("media.player") {
        push_unique(&mut names, "Microsoft.Media.Player");
        push_unique(&mut names, "Music.UI");
    }
    for (needle, proc_name) in [
        ("msedge", "msedge"),
        ("chrome", "chrome"),
        ("brave", "brave"),
        ("firefox", "firefox"),
        ("opera", "opera"),
        ("vivaldi", "vivaldi"),
        ("vlc", "vlc"),
        ("foobar2000", "foobar2000"),
        ("musicbee", "MusicBee"),
        ("aimp", "AIMP"),
        ("tidal", "TIDAL"),
        ("cider", "Cider"),
        ("plexamp", "Plexamp"),
    ] {
        if lower.contains(needle) {
            push_unique(&mut names, proc_name);
        }
    }

    let mut base = trimmed;
    if let Some(pos) = base.rfind(['\\', '/'])
        && pos + 1 < base.len()
    {
        base = &base[pos + 1..];
    }
    if let Some(bang) = base.find('!')
        && bang > 0
    {
        base = &base[..bang];
    }
    if let Some(underscore) = base.find('_')
        && underscore > 0
    {
        base = &base[..underscore];
    }
    if let Some(stem) = strip_suffix_ignore_ascii_case(base, ".exe")
        && !stem.is_empty()
    {
        base = stem;
    }
    push_unique(&mut names, base.trim());
    names
}

/// Scores a candidate top-level window title for `FocusPlayer` (port of `MediaHelper.cs`).
pub fn score_focus_window(window_title: &str, aumid: &str, track_title: &str) -> i32 {
    if window_title.trim().is_empty() {
        return 0;
    }
    let title_lower = window_title.to_lowercase();
    let lower_aumid = aumid.to_ascii_lowercase();
    let is_browser = is_browser_aumid(&lower_aumid);
    let mut score = 0;

    let safe_track = track_title.trim();
    if safe_track.len() >= 3 && !safe_track.eq_ignore_ascii_case("No Track Playing") {
        let track_lower = safe_track.to_lowercase();
        if title_lower.contains(&track_lower) {
            score += 100;
        } else if let Some((prefix, _)) = safe_track.split_once(" - ") {
            let prefix = prefix.trim();
            if prefix.len() >= 4 && title_lower.contains(&prefix.to_lowercase()) {
                score += 70;
            }
        }
    }

    if !is_browser && (lower_aumid.contains("youtube") || lower_aumid.contains("pear")) {
        if title_lower.contains("youtube music") || title_lower.contains("pear") {
            score += 25;
        }
    } else if is_browser {
        if title_lower.contains("youtube music") {
            score += 22;
        } else if title_lower.contains("youtube") {
            score += 20;
        }
    }

    score
}

/// Validates a UWP Application User Model ID (`PackageFamilyName!AppId`) before passing
/// to `explorer.exe shell:AppsFolder\<aumid>`.
pub fn is_safe_uwp_aumid(aumid: &str) -> bool {
    let trimmed = aumid.trim();
    let Some((left, right)) = trimmed.split_once('!') else {
        return false;
    };
    if left.is_empty() || right.is_empty() || right.contains('!') {
        return false;
    }
    let ok_char = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
    left.chars().all(ok_char) && right.chars().all(ok_char)
}

/// True cover image format determined from magic bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoverImageFormat {
    Png,
    Jpeg,
    WebP,
}

impl CoverImageFormat {
    pub const fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
            Self::WebP => "webp",
        }
    }
}

/// Sniffs PNG, JPEG, or WebP format strictly from header magic bytes.
pub fn sniff_image_format(bytes: &[u8]) -> Option<CoverImageFormat> {
    if bytes.len() >= 8 && bytes[..8] == [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A] {
        return Some(CoverImageFormat::Png);
    }
    if bytes.len() >= 3 && bytes[..3] == [0xFF, 0xD8, 0xFF] {
        return Some(CoverImageFormat::Jpeg);
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some(CoverImageFormat::WebP);
    }
    None
}

/// Builds a content-addressed cover cache filename with its true sniffed extension.
pub fn cover_filename(hash_hex: &str, format: CoverImageFormat) -> String {
    format!("cover_{hash_hex}.{}", format.extension())
}

/// Entry discovered inside the cover cache directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoverCacheEntry {
    pub path: PathBuf,
    pub modified: SystemTime,
}

fn is_cover_cache_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    lower.starts_with("cover_")
        && (lower.ends_with(".png") || lower.ends_with(".jpg") || lower.ends_with(".webp"))
}

fn paths_equal_case_insensitive(a: &Path, b: &Path) -> bool {
    a.to_string_lossy()
        .eq_ignore_ascii_case(&b.to_string_lossy())
}

/// Computes which cover cache files should be deleted according to retention rules:
/// - keep the active cover
/// - keep the 8 newest covers
/// - keep every cover younger than 5 minutes
pub fn select_covers_to_delete(
    entries: &[CoverCacheEntry],
    active_cover: Option<&Path>,
    now: SystemTime,
) -> Vec<PathBuf> {
    let mut covers: Vec<&CoverCacheEntry> = entries
        .iter()
        .filter(|e| is_cover_cache_file(&e.path))
        .collect();

    // Newest first; tie-break deterministically by path descending.
    covers.sort_by(|a, b| {
        b.modified
            .cmp(&a.modified)
            .then_with(|| b.path.cmp(&a.path))
    });

    let max_age = Duration::from_secs(COVER_CACHE_MAX_AGE_SECS);
    let mut to_delete = Vec::new();
    for entry in covers.iter().skip(COVER_CACHE_KEEP_NEWEST) {
        if let Some(active) = active_cover
            && paths_equal_case_insensitive(&entry.path, active)
        {
            continue;
        }
        let is_recent = match now.duration_since(entry.modified) {
            Ok(age) => age < max_age,
            Err(_) => true, // Modified in the future -> keep.
        };
        if !is_recent {
            to_delete.push(entry.path.clone());
        }
    }
    to_delete
}

/// Deletes expired cover cache files in `dir` according to `select_covers_to_delete`.
/// Returns the number of files successfully deleted.
pub fn gc_cover_cache(dir: &Path, active_cover: Option<&Path>, now: SystemTime) -> usize {
    let Ok(read_dir) = fs::read_dir(dir) else {
        return 0;
    };
    let mut entries = Vec::new();
    for item in read_dir.flatten() {
        let path = item.path();
        if !is_cover_cache_file(&path) {
            continue;
        }
        let Ok(meta) = item.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        entries.push(CoverCacheEntry { path, modified });
    }
    let victims = select_covers_to_delete(&entries, active_cover, now);
    let mut deleted = 0usize;
    for path in victims {
        if fs::remove_file(path).is_ok() {
            deleted += 1;
        }
    }
    deleted
}

/// Converts 8-bit RGB to HSL with `h` in `0.0..1.0`, `s` in `0.0..=1.0`, `l` in `0.0..=1.0`.
pub fn rgb_to_hsl(r: u8, g: u8, b: u8) -> (f64, f64, f64) {
    let rf = f64::from(r) / 255.0;
    let gf = f64::from(g) / 255.0;
    let bf = f64::from(b) / 255.0;

    let max = rf.max(gf).max(bf);
    let min = rf.min(gf).min(bf);
    let delta = max - min;
    let l = (max + min) * 0.5;

    if delta <= f64::EPSILON {
        return (0.0, 0.0, l);
    }

    let s = if l < 0.5 {
        delta / (max + min)
    } else {
        delta / (2.0 - max - min)
    };

    let mut h = if (max - rf).abs() <= f64::EPSILON {
        ((gf - bf) / delta) + if gf < bf { 6.0 } else { 0.0 }
    } else if (max - gf).abs() <= f64::EPSILON {
        ((bf - rf) / delta) + 2.0
    } else {
        ((rf - gf) / delta) + 4.0
    };
    h /= 6.0;
    if h >= 1.0 {
        h -= 1.0;
    }
    (h.clamp(0.0, 1.0), s.clamp(0.0, 1.0), l.clamp(0.0, 1.0))
}

fn hue_to_rgb(p: f64, q: f64, mut t: f64) -> f64 {
    if t < 0.0 {
        t += 1.0;
    }
    if t > 1.0 {
        t -= 1.0;
    }
    if t < 1.0 / 6.0 {
        p + (q - p) * 6.0 * t
    } else if t < 0.5 {
        q
    } else if t < 2.0 / 3.0 {
        p + (q - p) * (2.0 / 3.0 - t) * 6.0
    } else {
        p
    }
}

/// Converts HSL (`h`, `s`, `l` in `0.0..=1.0`) back to 8-bit RGB.
pub fn hsl_to_rgb(h: f64, s: f64, l: f64) -> [u8; 3] {
    let h = h.rem_euclid(1.0);
    let s = s.clamp(0.0, 1.0);
    let l = l.clamp(0.0, 1.0);
    if s <= f64::EPSILON {
        let v = (l * 255.0).round().clamp(0.0, 255.0) as u8;
        return [v, v, v];
    }
    let q = if l < 0.5 {
        l * (1.0 + s)
    } else {
        l + s - l * s
    };
    let p = 2.0 * l - q;
    let r = (hue_to_rgb(p, q, h + 1.0 / 3.0) * 255.0)
        .round()
        .clamp(0.0, 255.0) as u8;
    let g = (hue_to_rgb(p, q, h) * 255.0).round().clamp(0.0, 255.0) as u8;
    let b = (hue_to_rgb(p, q, h - 1.0 / 3.0) * 255.0)
        .round()
        .clamp(0.0, 255.0) as u8;
    [r, g, b]
}

/// Clamps accent luminance into a readable dark-theme range (`0.42..=0.72`).
pub fn clamp_accent_luminance(r: u8, g: u8, b: u8) -> [u8; 3] {
    let (h, s, l) = rgb_to_hsl(r, g, b);
    let clamped_l = l.clamp(0.42, 0.72);
    hsl_to_rgb(h, s, clamped_l)
}

/// 12-bin HSL dominant color extractor ported from `ArtworkHelper.cs` (for downsampled
/// 16x16 RGB pixel buffers). Returns `None` if no chromatic bin exceeds weight `0.5`.
pub fn extract_dominant_accent_rgb(pixels: &[[u8; 3]]) -> Option<[u8; 3]> {
    let mut weights = [0.0f64; 12];
    let mut sum_r = [0.0f64; 12];
    let mut sum_g = [0.0f64; 12];
    let mut sum_b = [0.0f64; 12];

    for &[r, g, b] in pixels {
        let (h, s, l) = rgb_to_hsl(r, g, b);
        if !(0.10..=0.90).contains(&l) || s < 0.15 {
            continue;
        }
        let bin = ((h * 12.0).floor() as usize) % 12;
        let w = (s * (1.0 - (l - 0.5).abs() * 1.4)).max(0.05);
        weights[bin] += w;
        sum_r[bin] += f64::from(r) * w;
        sum_g[bin] += f64::from(g) * w;
        sum_b[bin] += f64::from(b) * w;
    }

    finalize_dominant_bin(&weights, &sum_r, &sum_g, &sum_b)
}

/// Same 12-bin HSL dominant color extractor as `extract_dominant_accent_rgb`, skipping
/// transparent pixels (`a < 128`) just like `ArtworkHelper.cs`.
pub fn extract_dominant_accent_rgba(pixels: &[[u8; 4]]) -> Option<[u8; 3]> {
    let mut weights = [0.0f64; 12];
    let mut sum_r = [0.0f64; 12];
    let mut sum_g = [0.0f64; 12];
    let mut sum_b = [0.0f64; 12];

    for &[r, g, b, a] in pixels {
        if a < 128 {
            continue;
        }
        let (h, s, l) = rgb_to_hsl(r, g, b);
        if !(0.10..=0.90).contains(&l) || s < 0.15 {
            continue;
        }
        let bin = ((h * 12.0).floor() as usize) % 12;
        let w = (s * (1.0 - (l - 0.5).abs() * 1.4)).max(0.05);
        weights[bin] += w;
        sum_r[bin] += f64::from(r) * w;
        sum_g[bin] += f64::from(g) * w;
        sum_b[bin] += f64::from(b) * w;
    }

    finalize_dominant_bin(&weights, &sum_r, &sum_g, &sum_b)
}

fn finalize_dominant_bin(
    weights: &[f64; 12],
    sum_r: &[f64; 12],
    sum_g: &[f64; 12],
    sum_b: &[f64; 12],
) -> Option<[u8; 3]> {
    let mut best_bin = 0usize;
    let mut best_weight = weights[0];
    for b in 1..12 {
        if weights[b] > best_weight {
            best_weight = weights[b];
            best_bin = b;
        }
    }
    if best_weight <= 0.5 {
        return None;
    }
    let r = (sum_r[best_bin] / best_weight).round().clamp(0.0, 255.0) as u8;
    let g = (sum_g[best_bin] / best_weight).round().clamp(0.0, 255.0) as u8;
    let b = (sum_b[best_bin] / best_weight).round().clamp(0.0, 255.0) as u8;
    Some(clamp_accent_luminance(r, g, b))
}

/// Checks if an image qualifies as a high-res square cover (avoids iTunes lookup on browsers).
pub const fn is_high_res_square(width: u32, height: u32) -> bool {
    width >= 300 && height >= 300 && width.abs_diff(height) <= 16
}

/// Retry schedule for SMTC thumbnails (2 s retries for the first 10 s, then 30 s steady).
#[derive(Debug, Clone, Default)]
pub struct CoverSchedule {
    identity: String,
    version: u64,
    retry_until_secs: f64,
    next_read_secs: f64,
}

impl CoverSchedule {
    pub fn in_retry_window(&self, now_secs: f64) -> bool {
        now_secs < self.retry_until_secs
    }

    pub fn due(&mut self, key: &str, version: u64, now_secs: f64) -> bool {
        if self.identity != key || self.version != version {
            self.identity = key.to_string();
            self.version = version;
            self.retry_until_secs = now_secs + 10.0;
            self.next_read_secs = f64::NEG_INFINITY;
        }
        now_secs >= self.next_read_secs
    }

    pub fn attempted(&mut self, now_secs: f64) {
        self.next_read_secs = now_secs + if now_secs < self.retry_until_secs { 2.0 } else { 30.0 };
    }
}

/// Normalizes a title/artist string down to alphanumeric Unicode characters for matching.
pub fn artwork_identity(value: &str) -> String {
    value
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

/// Strips trailing ` - Topic` suffixes added by YouTube Music.
pub fn clean_artist_for_artwork(artist: &str) -> String {
    let trimmed = artist.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.ends_with("topic") {
        let before_topic = trimmed[..trimmed.len() - 5].trim_end();
        if let Some(stripped) = before_topic.strip_suffix('-') {
            return stripped.trim().to_string();
        }
    }
    trimmed.to_string()
}

/// Removes noisy parenthetical/bracketed decorations, `feat.` clauses, and version suffixes.
pub fn strip_artwork_decorations(text: &str) -> String {
    const DECOR_KEYWORDS: &[&str] = &[
        "official",
        "video",
        "audio",
        "lyric",
        "remaster",
        "hd",
        "4k",
        "mv",
        "prod.",
        "feat.",
        "ft.",
        "live",
        "version",
        "explicit",
        "clean",
        "deluxe",
        "radio edit",
        "acoustic",
        "mono",
        "stereo",
    ];
    const SUFFIX_KEYWORDS: &[&str] = &[
        "remastered",
        "remaster",
        "live",
        "radio edit",
        "single version",
        "album version",
        "acoustic",
        "demo",
        "mono",
        "stereo",
        "deluxe",
        "instrumental",
    ];

    let mut out = String::with_capacity(text.len());
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '(' || chars[i] == '[' {
            let close = if chars[i] == '(' { ')' } else { ']' };
            if let Some(rel_end) = chars[i + 1..].iter().position(|&c| c == close) {
                let inner: String = chars[i + 1..i + 1 + rel_end].iter().collect();
                let inner_low = inner.to_ascii_lowercase();
                if DECOR_KEYWORDS.iter().any(|k| inner_low.contains(k)) {
                    i += rel_end + 2;
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }

    // Strip trailing ` feat. ...` / ` ft. ...` / ` feat ...` / ` ft ...`.
    let lower = out.to_ascii_lowercase();
    let mut cut_at = out.len();
    for marker in [" feat. ", " ft. ", " feat ", " ft "] {
        if let Some(pos) = lower.find(marker) {
            cut_at = cut_at.min(pos);
        }
    }
    let mut cleaned = out[..cut_at].trim().to_string();

    // Strip trailing ` - [year ]<version suffix>...`.
    let lower_cleaned = cleaned.to_ascii_lowercase();
    if let Some(pos) = lower_cleaned.find(" - ") {
        let mut after = lower_cleaned[pos + 3..].trim_start();
        if after.len() >= 5
            && after.as_bytes()[0..4].iter().all(|b| b.is_ascii_digit())
            && after.as_bytes()[4].is_ascii_whitespace()
        {
            after = after[5..].trim_start();
        }
        let matches_suffix = SUFFIX_KEYWORDS.iter().any(|kw| {
            after.starts_with(kw)
                && after[kw.len()..]
                    .chars()
                    .next()
                    .is_none_or(|c| !c.is_ascii_alphanumeric())
        });
        if matches_suffix {
            cleaned.truncate(pos);
            cleaned = cleaned.trim().to_string();
        }
    }

    cleaned
}

/// Extracts the primary artist identity before `,`, `&`, `;`, `/`, ` x `, ` feat `, or ` ft `.
pub fn primary_artist_identity(artist: &str) -> String {
    let cleaned = clean_artist_for_artwork(artist);
    if cleaned.is_empty() {
        return String::new();
    }
    let lower = cleaned.to_ascii_lowercase();
    let mut first_end = cleaned.len();
    for sep in [",", "&", ";", "/", " x ", " feat. ", " feat ", " ft. ", " ft "] {
        if let Some(pos) = lower.find(sep) {
            first_end = first_end.min(pos);
        }
    }
    artwork_identity(cleaned[..first_end].trim())
}

/// Upgrades an iTunes `100x100bb.<ext>` URL to `512x512bb.<ext>`.
pub fn upgrade_itunes_artwork_size(url: &str) -> String {
    let lower = url.to_ascii_lowercase();
    if let Some(idx) = lower.rfind("100x100bb.") {
        let ext_start = idx + "100x100bb".len();
        let ext = &url[ext_start..];
        if ext.len() > 1 && ext[1..].chars().all(|c| c.is_ascii_alphabetic()) {
            return format!("{}512x512bb{}", &url[..idx], ext);
        }
    }
    url.to_string()
}

/// Builds deduplicated `(search_query, effective_title, effective_artist)` tuples for iTunes.
pub fn build_itunes_queries(title: &str, artist: &str) -> Vec<(String, String, String)> {
    let clean_title = strip_artwork_decorations(title);
    let mut eff_artist = clean_artist_for_artwork(artist);
    let mut eff_title = clean_title.clone();

    if let Some((lead, trail)) = clean_title.split_once(" - ") {
        let a_low = artist.to_ascii_lowercase();
        let generic_channel = artist.trim().is_empty()
            || [
                "rising", "records", "vevo", "topic", "youtube", "unknown", "music", "official",
            ]
            .iter()
            .any(|k| a_low.contains(k));
        if generic_channel {
            eff_artist = clean_artist_for_artwork(lead);
            eff_title = trail.trim().to_string();
        }
    }

    let mut queries = Vec::new();
    let combined = format!("{eff_artist} {eff_title}").trim().to_string();
    if !eff_artist.is_empty() && !eff_title.is_empty() && !combined.is_empty() {
        queries.push((combined, eff_title.clone(), eff_artist.clone()));
    }
    let title_q = clean_title.trim().to_string();
    if !title_q.is_empty() && !queries.iter().any(|(q, _, _)| q == &title_q) {
        queries.push((title_q, eff_title, eff_artist));
    }
    queries
}

/// Percent-encodes a UTF-8 string as an RFC 3986 query parameter value.
pub fn percent_encode_query(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 8);
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            use fmt::Write as _;
            let _ = write!(&mut out, "%{byte:02X}");
        }
    }
    out
}

/// Matches an iTunes Search JSON response against `(title, artist)`, returning an
/// `https://` `512x512bb` artwork URL when a strict or fuzzy match is found.
pub fn match_itunes_artwork_url(json: &str, title: &str, artist: &str) -> Option<String> {
    if title.trim().is_empty() || artist.trim().is_empty() || artist.trim() == "Unknown Artist" {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    let results = value.get("results")?.as_array()?;

    let target_title_exact = artwork_identity(title);
    let target_artist_exact = artwork_identity(artist);

    for item in results {
        let Some(track) = item.get("trackName").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(performer) = item.get("artistName").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(art) = item.get("artworkUrl100").and_then(|v| v.as_str()) else {
            continue;
        };
        if artwork_identity(track) == target_title_exact
            && artwork_identity(performer) == target_artist_exact
            && art.to_ascii_lowercase().starts_with("https://")
        {
            return Some(upgrade_itunes_artwork_size(art));
        }
    }

    let clean_title = artwork_identity(&strip_artwork_decorations(title));
    let clean_artist = artwork_identity(&clean_artist_for_artwork(artist));
    let primary_artist = primary_artist_identity(artist);
    if clean_title.len() < 3 || clean_artist.is_empty() {
        return None;
    }

    for item in results {
        let Some(track) = item.get("trackName").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(performer) = item.get("artistName").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(art) = item.get("artworkUrl100").and_then(|v| v.as_str()) else {
            continue;
        };
        let cand_title_clean = artwork_identity(&strip_artwork_decorations(track));
        let cand_title_full = artwork_identity(track);
        let title_match = cand_title_clean == clean_title
            || (clean_title.len() >= 4 && cand_title_full.starts_with(&clean_title))
            || (cand_title_clean.len() >= 4 && clean_title.starts_with(&cand_title_clean));
        if !title_match {
            continue;
        }
        let cand_artist_clean = artwork_identity(&clean_artist_for_artwork(performer));
        let cand_primary = primary_artist_identity(performer);
        let artist_match = cand_artist_clean == clean_artist
            || (primary_artist.len() >= 3 && cand_primary == primary_artist);
        if artist_match && art.to_ascii_lowercase().starts_with("https://") {
            return Some(upgrade_itunes_artwork_size(art));
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hsl_extractor_picks_dominant_red_over_noise_and_skips_greys() {
        let mut pixels = Vec::with_capacity(256);
        // 180 saturated red pixels (bin 0).
        for _ in 0..180 {
            pixels.push([220, 30, 30]);
        }
        // 30 blue pixels (bin 8).
        for _ in 0..30 {
            pixels.push([30, 80, 220]);
        }
        // 46 pure white/black/grey pixels (must be ignored).
        for _ in 0..20 {
            pixels.push([255, 255, 255]);
        }
        for _ in 0..16 {
            pixels.push([10, 10, 10]);
        }
        for _ in 0..10 {
            pixels.push([128, 128, 128]);
        }

        let accent = extract_dominant_accent_rgb(&pixels).expect("red accent");
        assert!(accent[0] > accent[1] && accent[0] > accent[2], "expected red-dominant: {accent:?}");
        let (_, _, l) = rgb_to_hsl(accent[0], accent[1], accent[2]);
        assert!((0.40..=0.74).contains(&l), "luminance clamped: {l}");
    }

    #[test]
    fn hsl_extractor_returns_none_for_achromatic_or_transparent() {
        let greys = vec![[128u8, 128, 128]; 256];
        assert_eq!(extract_dominant_accent_rgb(&greys), None);

        let transparent_red = vec![[255u8, 0, 0, 64]; 256];
        assert_eq!(extract_dominant_accent_rgba(&transparent_red), None);

        let opaque_green = vec![[30u8, 210, 80, 255]; 256];
        let g = extract_dominant_accent_rgba(&opaque_green).expect("green accent");
        assert!(g[1] > g[0] && g[1] > g[2]);
    }

    #[test]
    fn magic_byte_sniffer_detects_png_jpeg_webp_and_rejects_garbage() {
        let png = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00];
        let jpg = [0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        let webp = *b"RIFF\x24\x00\x00\x00WEBPVP8 ";
        let bogus = [0x00, 0x11, 0x22, 0x33, 0x44, 0x55];

        assert_eq!(sniff_image_format(&png), Some(CoverImageFormat::Png));
        assert_eq!(sniff_image_format(&jpg), Some(CoverImageFormat::Jpeg));
        assert_eq!(sniff_image_format(&webp), Some(CoverImageFormat::WebP));
        assert_eq!(sniff_image_format(&bogus), None);
        assert_eq!(sniff_image_format(&[0xFF, 0xD8]), None);

        assert_eq!(cover_filename("abc123", CoverImageFormat::Jpeg), "cover_abc123.jpg");
        assert_eq!(cover_filename("abc123", CoverImageFormat::Png), "cover_abc123.png");
        assert_eq!(cover_filename("abc123", CoverImageFormat::WebP), "cover_abc123.webp");
    }

    #[test]
    fn cover_cache_gc_keeps_active_eight_newest_and_under_five_minutes() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(10_000);
        let mut entries = Vec::new();
        // 12 covers: idx 0 is newest (age 600s), idx 11 is oldest (age 1260s).
        for i in 0..12u64 {
            let ext = match i % 3 {
                0 => "png",
                1 => "jpg",
                _ => "webp",
            };
            entries.push(CoverCacheEntry {
                path: PathBuf::from(format!(r"C:\cache\cover_{i:02}.{ext}")),
                modified: now - Duration::from_secs(600 + i * 60),
            });
        }
        // Extra very old cover that happens to be the active cover -> MUST be kept.
        let active_path = PathBuf::from(r"C:\cache\cover_active.jpg");
        entries.push(CoverCacheEntry {
            path: active_path.clone(),
            modified: now - Duration::from_secs(3600),
        });
        // Non-cover file -> MUST be ignored.
        entries.push(CoverCacheEntry {
            path: PathBuf::from(r"C:\cache\media_player.txt"),
            modified: now - Duration::from_secs(9999),
        });
        // Add 2 recent covers (< 5 min old) that push older ones beyond rank 8.
        for j in 0..2u64 {
            entries.push(CoverCacheEntry {
                path: PathBuf::from(format!(r"C:\cache\cover_recent_{j}.png")),
                modified: now - Duration::from_secs(60 + j * 30),
            });
        }
        // Rank order (newest first):
        // 0: cover_recent_0 (age 60s)
        // 1: cover_recent_1 (age 90s)
        // 2..=7: cover_00 .. cover_05 (8 newest total)
        // 8..=13: cover_06 .. cover_11 (old -> delete)
        // 14: cover_active (old, but active -> keep)
        let victims = select_covers_to_delete(
            &entries,
            Some(Path::new(r"c:\cache\COVER_ACTIVE.JPG")),
            now,
        );
        assert_eq!(victims.len(), 6);
        assert!(victims.contains(&PathBuf::from(r"C:\cache\cover_06.png")));
        assert!(victims.contains(&PathBuf::from(r"C:\cache\cover_11.webp")));
        assert!(!victims.contains(&active_path));
        assert!(!victims.contains(&PathBuf::from(r"C:\cache\media_player.txt")));

        // Verify < 5 min rule rescues entries even when ranked past 8.
        let mut all_recent = Vec::new();
        for i in 0..10u64 {
            all_recent.push(CoverCacheEntry {
                path: PathBuf::from(format!(r"C:\cache\cover_r{i}.png")),
                modified: now - Duration::from_secs(10 + i * 20), // max age = 190s < 300s
            });
        }
        assert!(select_covers_to_delete(&all_recent, None, now).is_empty());
    }

    #[test]
    fn session_selection_and_player_pref_follow_legacy_priority() {
        let sessions = vec![
            MediaSessionInfo {
                id: "brave.exe".into(),
                friendly_name: "Brave".into(),
                playing: true,
                is_music: false,
                is_current: true,
            },
            MediaSessionInfo {
                id: "Spotify.exe".into(),
                friendly_name: "Spotify".into(),
                playing: true,
                is_music: true,
                is_current: false,
            },
            MediaSessionInfo {
                id: "MusicBee.exe".into(),
                friendly_name: "MusicBee".into(),
                playing: false,
                is_music: true,
                is_current: false,
            },
        ];

        assert_eq!(
            choose_session_index(&sessions, &PlayerPreference::default()),
            Some(1)
        );
        assert_eq!(
            choose_session_index(
                &sessions,
                &PlayerPreference::parse("LOCK=MusicBee.exe")
            ),
            Some(2)
        );
        assert_eq!(
            choose_session_index(&sessions, &PlayerPreference::parse("brave.exe")),
            Some(0)
        );
    }

    #[test]
    fn itunes_matching_upgrades_resolution_and_rejects_http() {
        let sample_json = r#"{
            "results": [
                {
                    "trackName": "Midnight City (Remastered)",
                    "artistName": "M83",
                    "artworkUrl100": "https://is1-ssl.mzstatic.com/image/thumb/abc/100x100bb.jpg"
                },
                {
                    "trackName": "Unsafe Song",
                    "artistName": "Tester",
                    "artworkUrl100": "http://example.com/100x100bb.jpg"
                }
            ]
        }"#;
        let matched =
            match_itunes_artwork_url(sample_json, "Midnight City (Official Video)", "M83 - Topic");
        assert_eq!(
            matched.as_deref(),
            Some("https://is1-ssl.mzstatic.com/image/thumb/abc/512x512bb.jpg")
        );
        assert_eq!(
            match_itunes_artwork_url(sample_json, "Unsafe Song", "Tester"),
            None
        );
    }

    #[test]
    fn timeline_interpolation_and_focus_scoring() {
        let (pos, dur, pct) = interpolate_position_ms(
            10_000,
            0,
            100_000,
            PlaybackState::Playing,
            Some(2_000),
            PLAYER_POSITION_LEAD_MS,
        );
        assert_eq!(pos, 12_500);
        assert_eq!(dur, 100_000);
        assert_eq!(pct, 13);
        assert_eq!(format_duration_ms(125_000), "02:05");
        assert_eq!(format_duration_ms(3_723_000), "1:02:03");
        assert!(score_focus_window("My Song - YouTube Music - Brave", "brave.exe", "My Song") > 100);
        assert!(is_safe_uwp_aumid("Microsoft.ZuneMusic_8wekyb3d8bbwe!Microsoft.ZuneMusic"));
        assert!(!is_safe_uwp_aumid("bad & calc.exe"));
    }

    #[test]
    fn media_helpers_handle_non_ascii_utf8_boundaries() {
        // `"QQ音乐"` is 8 bytes; `len - 4 = 4` falls mid-character of `'音'`.
        assert_eq!(friendly_player_name("QQ音乐"), "QQ音乐");
        assert_eq!(friendly_player_name("网易云.EXE"), "网易云");
        assert_eq!(candidate_process_names("QQ音乐"), vec!["QQ音乐".to_string()]);
        assert_eq!(candidate_process_names("网易云.exe"), vec!["网易云".to_string()]);

        // Prefix stripping against multi-byte UTF-8 crossing byte index 5 (`LOCK=`) / 7 (`PREFER=`).
        let pref_cjk = PlayerPreference::parse("音乐播放器");
        assert!(!pref_cjk.locked);
        assert_eq!(pref_cjk.id, "音乐播放器");

        let pref_locked = PlayerPreference::parse("lock=QQ音乐");
        assert!(pref_locked.locked);
        assert_eq!(pref_locked.id, "QQ音乐");
    }
}
