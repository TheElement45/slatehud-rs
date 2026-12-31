//! Pure auto-updater domain logic: strict SemVer 2.0.0 parsing/ordering, GitHub Releases
//! JSON selection (stable + pre-release), asset URL allowlisting, `SHA256SUMS.txt` parsing,
//! release-notes markdown cleanup, persisted `Cache\update-state.json` cache, and 24-hour
//! check throttling. Zero Win32 or networking dependencies.

use std::cmp::Ordering;
use std::fmt;
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};

use crate::config::{UpdateChannel, default_cache_dir, write_bytes_atomic};

/// GitHub repository owner hosting official SlateHUD releases.
pub const GITHUB_REPO_OWNER: &str = "TheElement45";
/// GitHub repository name hosting official SlateHUD releases.
pub const GITHUB_REPO_NAME: &str = "slatehud-rs";
/// GitHub REST endpoint returning the latest non-draft, non-prerelease release.
pub const GITHUB_RELEASES_LATEST_URL: &str =
    "https://api.github.com/repos/TheElement45/slatehud-rs/releases/latest";
/// GitHub REST endpoint returning recent releases (including pre-releases).
pub const GITHUB_RELEASES_LIST_URL: &str =
    "https://api.github.com/repos/TheElement45/slatehud-rs/releases?per_page=15";
/// Public browser URL for viewing SlateHUD releases.
pub const GITHUB_RELEASES_PAGE_URL: &str =
    "https://github.com/TheElement45/slatehud-rs/releases";

/// Automatic update check cadence in seconds (24 hours).
pub const UPDATE_CHECK_INTERVAL_SECS: i64 = 86_400;
/// Published SHA-256 checksums manifest filename (`.github/workflows/release.yml`).
pub const UPDATE_CHECKSUMS_ASSET: &str = "SHA256SUMS.txt";
/// Published portable executable filename (`.github/workflows/release.yml`).
pub const UPDATE_PORTABLE_ASSET: &str = "SlateHUD.exe";

/// Explicit HTTPS host allowlist for GitHub release binary/checksum downloads.
pub const UPDATE_ALLOWED_DOWNLOAD_HOSTS: &[&str] = &[
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

/// Maximum JSON response size accepted from GitHub Releases API (1 MiB).
pub const UPDATE_MAX_API_JSON_BYTES: usize = 1024 * 1024;
/// Maximum size accepted for `SHA256SUMS.txt` (64 KiB).
pub const UPDATE_MAX_CHECKSUMS_BYTES: usize = 64 * 1024;
/// Maximum size accepted for a downloaded installer or portable executable (100 MiB).
pub const UPDATE_MAX_DOWNLOAD_BYTES: u64 = 100 * 1024 * 1024;

const MAX_UPDATE_CACHE_BYTES: u64 = 1024 * 1024;
const MAX_RELEASE_NOTES_LINES: usize = 40;

/// A single dot-separated SemVer 2.0.0 pre-release identifier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreReleaseIdent {
    Numeric(u64),
    AlphaNumeric(String),
}

impl Ord for PreReleaseIdent {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Numeric(a), Self::Numeric(b)) => a.cmp(b),
            // SemVer 2.0.0 §11.4.3: numeric identifiers always have lower precedence than non-numeric.
            (Self::Numeric(_), Self::AlphaNumeric(_)) => Ordering::Less,
            (Self::AlphaNumeric(_), Self::Numeric(_)) => Ordering::Greater,
            (Self::AlphaNumeric(a), Self::AlphaNumeric(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for PreReleaseIdent {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for PreReleaseIdent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Numeric(n) => write!(f, "{n}"),
            Self::AlphaNumeric(s) => f.write_str(s),
        }
    }
}

/// Strict SemVer 2.0.0 version (`major.minor.patch[-prerelease]`, ignoring `+build` for precedence).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Vec<PreReleaseIdent>,
}

impl SemVer {
    /// Parses a SemVer 2.0.0 string, stripping an optional leading `v`/`V` and validating/ignoring
    /// optional `+build` metadata for ordering.
    pub fn parse(raw: &str) -> std::result::Result<Self, String> {
        let trimmed = raw.trim();
        let body = trimmed
            .strip_prefix('v')
            .or_else(|| trimmed.strip_prefix('V'))
            .unwrap_or(trimmed);
        if body.is_empty() {
            return Err("empty version string".to_string());
        }

        // Validate optional `+build` metadata per SemVer 2.0.0 §10, then discard it for precedence.
        let without_build = match body.split_once('+') {
            Some((left, build)) => {
                if build.is_empty() {
                    return Err("empty build metadata after '+'".to_string());
                }
                for ident in build.split('.') {
                    if ident.is_empty()
                        || !ident
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                    {
                        return Err(format!("invalid build metadata identifier '{ident}'"));
                    }
                }
                left
            }
            None => body,
        };

        let (core, pre_opt) = match without_build.split_once('-') {
            Some((c, p)) => (c, Some(p)),
            None => (without_build, None),
        };

        let mut parts = core.split('.');
        let major = parse_numeric_ident(parts.next().ok_or("missing major version")?)?;
        let minor = parse_numeric_ident(parts.next().ok_or("missing minor version")?)?;
        let patch = parse_numeric_ident(parts.next().ok_or("missing patch version")?)?;
        if parts.next().is_some() {
            return Err("too many numeric version components".to_string());
        }

        let mut pre = Vec::new();
        if let Some(pre_str) = pre_opt {
            if pre_str.is_empty() {
                return Err("empty pre-release suffix after '-'".to_string());
            }
            for ident in pre_str.split('.') {
                if ident.is_empty()
                    || !ident
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                {
                    return Err(format!("invalid pre-release identifier '{ident}'"));
                }
                if ident.bytes().all(|b| b.is_ascii_digit()) {
                    let num = parse_numeric_ident(ident)?;
                    pre.push(PreReleaseIdent::Numeric(num));
                } else {
                    pre.push(PreReleaseIdent::AlphaNumeric(ident.to_string()));
                }
            }
        }

        Ok(Self {
            major,
            minor,
            patch,
            pre,
        })
    }

    /// Returns `true` if this version carries a pre-release suffix.
    pub fn is_prerelease(&self) -> bool {
        !self.pre.is_empty()
    }
}

fn parse_numeric_ident(part: &str) -> std::result::Result<u64, String> {
    if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("invalid numeric identifier '{part}'"));
    }
    if part.len() > 1 && part.starts_with('0') {
        return Err(format!("leading zero not allowed in '{part}'"));
    }
    part.parse::<u64>()
        .map_err(|_| format!("numeric identifier overflow in '{part}'"))
}

impl FromStr for SemVer {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Display for SemVer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if !self.pre.is_empty() {
            f.write_str("-")?;
            for (idx, ident) in self.pre.iter().enumerate() {
                if idx > 0 {
                    f.write_str(".")?;
                }
                write!(f, "{ident}")?;
            }
        }
        Ok(())
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                // SemVer 2.0.0 §11.3: a normal version has higher precedence than a pre-release.
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => self.pre.cmp(&other.pre),
            })
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Strictly checks `remote > current` so switching `PreRelease -> Stable` never proposes a downgrade.
pub fn is_newer(remote: &SemVer, current: &SemVer) -> bool {
    remote > current
}

/// How the running SlateHUD executable was installed on this machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallKind {
    Installed { install_dir: PathBuf },
    Portable { exe_path: PathBuf },
}

impl InstallKind {
    /// Returns `true` when updates should download and run the Inno Setup installer.
    pub const fn is_installer(&self) -> bool {
        matches!(self, Self::Installed { .. })
    }

    /// Returns the exact release asset filename published by `.github/workflows/release.yml`
    /// for `version` (`SlateHUD-Setup-<ver>-x64.exe` for installed builds, `SlateHUD.exe` for portable).
    pub fn expected_asset_name(&self, version: &SemVer) -> String {
        match self {
            Self::Installed { .. } => format!("SlateHUD-Setup-{version}-x64.exe"),
            Self::Portable { .. } => UPDATE_PORTABLE_ASSET.to_string(),
        }
    }
}

/// Validated GitHub release candidate ready for display or verified download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseCandidate {
    pub version: SemVer,
    pub tag_name: String,
    pub prerelease: bool,
    pub html_url: String,
    pub published_at: Option<String>,
    pub body_raw: String,
    pub release_notes: Vec<String>,
    pub asset_name: String,
    pub asset_url: String,
    pub asset_size: u64,
    pub checksums_url: String,
    pub is_installer: bool,
}

/// Validates that a download URL uses strict `https://`, carries no userinfo/port/control chars,
/// and targets one of `UPDATE_ALLOWED_DOWNLOAD_HOSTS`.
pub fn is_allowed_download_url(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty()
        || trimmed
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return false;
    }
    let Some(rest) = trimmed
        .get(..8)
        .filter(|prefix| prefix.eq_ignore_ascii_case("https://"))
        .map(|_| &trimmed[8..])
    else {
        return false;
    };
    let authority = match rest.find(['/', '?', '#']) {
        Some(idx) => &rest[..idx],
        None => rest,
    };
    if authority.is_empty() || authority.contains('@') || authority.contains(':') {
        return false;
    }
    let host_lower = authority.to_ascii_lowercase();
    UPDATE_ALLOWED_DOWNLOAD_HOSTS
        .iter()
        .any(|allowed| *allowed == host_lower)
}

#[derive(Debug, Deserialize)]
struct GitHubRelease {
    #[serde(default)]
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    assets: Vec<GitHubAsset>,
}

#[derive(Debug, Deserialize)]
struct GitHubAsset {
    #[serde(default)]
    name: String,
    #[serde(default)]
    browser_download_url: String,
    #[serde(default)]
    size: u64,
}

fn evaluate_release(
    rel: GitHubRelease,
    current: &SemVer,
    kind: &InstallKind,
    allow_prerelease: bool,
) -> Option<ReleaseCandidate> {
    if rel.draft {
        return None;
    }
    if !allow_prerelease && rel.prerelease {
        return None;
    }
    let version = SemVer::parse(&rel.tag_name).ok()?;
    if !allow_prerelease && version.is_prerelease() {
        return None;
    }
    if !is_newer(&version, current) {
        return None;
    }

    let expected_asset = kind.expected_asset_name(&version);
    let target_asset = rel.assets.iter().find(|a| {
        a.name.eq_ignore_ascii_case(&expected_asset)
            && is_allowed_download_url(&a.browser_download_url)
    })?;
    let checksums_asset = rel.assets.iter().find(|a| {
        a.name.eq_ignore_ascii_case(UPDATE_CHECKSUMS_ASSET)
            && is_allowed_download_url(&a.browser_download_url)
    })?;

    let html_url = if is_allowed_download_url(&rel.html_url) {
        rel.html_url.trim().to_string()
    } else {
        GITHUB_RELEASES_PAGE_URL.to_string()
    };
    let body_raw = rel.body.unwrap_or_default();
    let release_notes = clean_release_notes(&body_raw);

    Some(ReleaseCandidate {
        prerelease: rel.prerelease || version.is_prerelease(),
        version,
        tag_name: rel.tag_name.trim().to_string(),
        html_url,
        published_at: rel.published_at,
        body_raw,
        release_notes,
        asset_name: target_asset.name.clone(),
        asset_url: target_asset.browser_download_url.trim().to_string(),
        asset_size: target_asset.size,
        checksums_url: checksums_asset.browser_download_url.trim().to_string(),
        is_installer: kind.is_installer(),
    })
}

/// Parses GitHub `/releases/latest` single JSON object, rejecting drafts/pre-releases,
/// requiring `remote > current`, allowlisted HTTPS asset URLs, and `SHA256SUMS.txt`.
pub fn select_stable_release(
    json: &str,
    current: &SemVer,
    kind: &InstallKind,
) -> Result<Option<ReleaseCandidate>> {
    let rel: GitHubRelease =
        serde_json::from_str(json).context("parsing GitHub latest release JSON")?;
    Ok(evaluate_release(rel, current, kind, false))
}

/// Parses GitHub `/releases?per_page=15` JSON array, skipping drafts and selecting the highest
/// valid `SemVer` strictly `> current` (stable or pre-release) with valid binary + `SHA256SUMS.txt`.
pub fn select_prerelease_candidate(
    json: &str,
    current: &SemVer,
    kind: &InstallKind,
) -> Result<Option<ReleaseCandidate>> {
    let releases: Vec<GitHubRelease> =
        serde_json::from_str(json).context("parsing GitHub releases list JSON")?;
    let best = releases
        .into_iter()
        .filter_map(|rel| evaluate_release(rel, current, kind, true))
        .max_by(|a, b| a.version.cmp(&b.version));
    Ok(best)
}

/// Parses a `SHA256SUMS.txt` manifest supporting `<64-hex>  <filename>` and `<64-hex> *<filename>`,
/// CRLF or LF line endings, and case-insensitive hex validation. Returns normalized lowercase 64-char hex.
pub fn parse_sha256_for_asset(contents: &str, asset_name: &str) -> Option<String> {
    let target = asset_name.trim();
    if target.is_empty() {
        return None;
    }
    let body = contents.strip_prefix('\u{FEFF}').unwrap_or(contents);
    for raw_line in body.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(ws_idx) = line.find([' ', '\t']) else {
            continue;
        };
        let hash_part = &line[..ws_idx];
        if hash_part.len() != 64 || !hash_part.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let mut file_part = line[ws_idx..].trim_start_matches([' ', '\t']);
        if let Some(stripped) = file_part.strip_prefix('*') {
            file_part = stripped;
        }
        if let Some(stripped) = file_part
            .strip_prefix("./")
            .or_else(|| file_part.strip_prefix(".\\"))
        {
            file_part = stripped;
        }
        let file_part = file_part.trim();
        if file_part.eq_ignore_ascii_case(target) {
            return Some(hash_part.to_ascii_lowercase());
        }
    }
    None
}

/// Converts a GitHub release markdown `body` into clean, readable display lines/bullets
/// without external markdown parser crates.
pub fn clean_release_notes(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_comment = false;

    for raw_line in body.replace("\r\n", "\n").replace('\r', "\n").split('\n') {
        if out.len() >= MAX_RELEASE_NOTES_LINES {
            break;
        }
        let mut line = raw_line.trim();
        if line.is_empty() {
            continue;
        }

        // Skip HTML comment blocks (`<!-- ... -->`).
        if in_comment {
            if let Some((_, after)) = line.split_once("-->") {
                in_comment = false;
                line = after.trim();
                if line.is_empty() {
                    continue;
                }
            } else {
                continue;
            }
        }
        if line.starts_with("<!--") {
            if let Some((_, after)) = line.split_once("-->") {
                line = after.trim();
                if line.is_empty() {
                    continue;
                }
            } else {
                in_comment = true;
                continue;
            }
        }

        // Skip code fence markers and horizontal rules.
        if line.starts_with("```")
            || line.starts_with("~~~")
            || is_horizontal_rule(line)
        {
            continue;
        }

        // Strip heading markers (`#`, `##`, etc.) or blockquote `>`.
        let is_bullet;
        let stripped = if let Some(rest) = strip_heading_prefix(line) {
            is_bullet = false;
            rest
        } else if let Some(rest) = strip_bullet_prefix(line) {
            is_bullet = true;
            rest
        } else {
            is_bullet = false;
            line.trim_start_matches('>').trim()
        };

        let cleaned = strip_inline_markdown(stripped);
        let collapsed = collapse_spaces(&cleaned);
        if collapsed.is_empty() {
            continue;
        }
        let lower = collapsed.to_ascii_lowercase();
        if lower.starts_with("full changelog:") {
            continue;
        }

        if is_bullet {
            out.push(format!("• {collapsed}"));
        } else {
            out.push(collapsed);
        }
    }

    out
}

fn is_horizontal_rule(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.len() < 3 {
        return false;
    }
    let mut chars = trimmed.chars().filter(|c| !c.is_whitespace());
    let Some(first) = chars.next() else {
        return false;
    };
    matches!(first, '-' | '*' | '_') && chars.all(|c| c == first)
}

fn strip_heading_prefix(line: &str) -> Option<&str> {
    let hashes = line.bytes().take_while(|&b| b == b'#').count();
    if hashes == 0 || hashes > 6 {
        return None;
    }
    let rest = &line[hashes..];
    if rest.starts_with(' ') || rest.starts_with('\t') {
        Some(rest.trim().trim_end_matches('#').trim())
    } else {
        None
    }
}

fn strip_bullet_prefix(line: &str) -> Option<&str> {
    for prefix in ["- ", "* ", "+ ", "• "] {
        if let Some(rest) = line.strip_prefix(prefix) {
            return Some(rest.trim());
        }
    }
    None
}

fn strip_inline_markdown(input: &str) -> String {
    // 1. Replace `[label](url)` and `![alt](url)` with `label` / `alt`.
    let mut no_links = String::with_capacity(input.len());
    let mut rest = input;
    while !rest.is_empty() {
        let Some(open_bracket) = rest.find('[') else {
            no_links.push_str(rest);
            break;
        };
        let is_image = open_bracket > 0 && rest.as_bytes()[open_bracket - 1] == b'!';
        let prefix_end = if is_image { open_bracket - 1 } else { open_bracket };
        let after_open = &rest[open_bracket + 1..];
        if let Some(close_bracket) = after_open.find(']') {
            let label = &after_open[..close_bracket];
            let after_close = &after_open[close_bracket + 1..];
            if let Some(after_paren) = after_close.strip_prefix('(')
                && let Some(close_paren) = after_paren.find(')')
            {
                no_links.push_str(&rest[..prefix_end]);
                no_links.push_str(label.trim());
                rest = &after_paren[close_paren + 1..];
                continue;
            }
        }
        no_links.push_str(&rest[..open_bracket + 1]);
        rest = after_open;
    }

    // 2. Strip inline emphasis/code tokens (`**`, `__`, `` ` ``) and trailing bare PR URLs.
    let mut out = no_links.replace("**", "").replace("__", "").replace('`', "");
    // Strip trailing ` in https://github.com/...` appended by GitHub auto-generated notes.
    if let Some(idx) = out.rfind(" in https://") {
        let tail = &out[idx + 4..];
        if !tail.contains(' ') {
            out.truncate(idx);
        }
    }
    out.trim().to_string()
}

fn collapse_spaces(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_space = false;
    for ch in input.chars() {
        if ch.is_whitespace() {
            if !prev_space && !out.is_empty() {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Default persisted update cache file: `%LOCALAPPDATA%\SlateHUD\Cache\update-state.json`.
pub fn default_update_state_path() -> PathBuf {
    default_cache_dir().join("update-state.json")
}

/// Default directory for verified downloaded updates: `%LOCALAPPDATA%\SlateHUD\Cache\Updates`.
pub fn default_updates_dir() -> PathBuf {
    default_cache_dir().join("Updates")
}

/// Persisted updater check & staged-download metadata (`Cache\update-state.json`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdateCacheState {
    pub last_checked_unix: i64,
    pub channel: UpdateChannel,
    pub latest_version: Option<String>,
    pub release_notes: Option<String>,
    pub release_url: Option<String>,
    pub staged_version: Option<String>,
    pub staged_asset_name: Option<String>,
    pub staged_path: Option<PathBuf>,
    pub staged_sha256: Option<String>,
    pub staged_is_installer: bool,
}

/// Loads `update-state.json`, gracefully falling back to `UpdateCacheState::default()`
/// when the file is missing, oversized, unreadable, or corrupt.
pub fn load_update_cache(path: &Path) -> UpdateCacheState {
    let Ok(file) = fs::File::open(path) else {
        return UpdateCacheState::default();
    };
    if let Ok(meta) = file.metadata()
        && meta.len() > MAX_UPDATE_CACHE_BYTES
    {
        return UpdateCacheState::default();
    }
    let mut bytes = Vec::new();
    if file
        .take(MAX_UPDATE_CACHE_BYTES + 1)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() as u64 > MAX_UPDATE_CACHE_BYTES
    {
        return UpdateCacheState::default();
    }
    serde_json::from_slice(&bytes).unwrap_or_default()
}

/// Serializes `UpdateCacheState` to pretty JSON bytes for off-thread atomic persistence.
pub fn serialize_update_cache_json(state: &UpdateCacheState) -> Result<Vec<u8>> {
    serde_json::to_vec_pretty(state).context("serializing update-state.json")
}

/// Atomically persists `UpdateCacheState` to `path` via `write_bytes_atomic`.
pub fn save_update_cache(path: &Path, state: &UpdateCacheState) -> Result<()> {
    let bytes = serialize_update_cache_json(state)?;
    write_bytes_atomic(path, &bytes)
}

/// Returns `true` if an automatic background update check should run now:
/// - Always `false` when `enabled == false`.
/// - `true` when `last_checked_unix <= 0` (never checked).
/// - Enforces `UPDATE_CHECK_INTERVAL_SECS` (`86_400` s = 24 hours).
/// - Handles clock skew safely: minor backward adjustments (`<= 24 h`) do not spam checks,
///   while implausibly far-future stored timestamps (`> 24 h` ahead) self-heal.
pub const fn should_auto_check(now_unix: i64, last_checked_unix: i64, enabled: bool) -> bool {
    if !enabled {
        return false;
    }
    if last_checked_unix <= 0 {
        return true;
    }
    if now_unix < last_checked_unix {
        return last_checked_unix.saturating_sub(now_unix) > UPDATE_CHECK_INTERVAL_SECS;
    }
    now_unix.saturating_sub(last_checked_unix) >= UPDATE_CHECK_INTERVAL_SECS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_installed() -> InstallKind {
        InstallKind::Installed {
            install_dir: PathBuf::from(r"C:\Users\Test\AppData\Local\Programs\SlateHUD"),
        }
    }

    fn sample_portable() -> InstallKind {
        InstallKind::Portable {
            exe_path: PathBuf::from(r"D:\Portable\SlateHUD\SlateHUD.exe"),
        }
    }

    #[test]
    fn semver_parsing_ordering_and_downgrade_rejection() {
        // Leading `v`/`V`, whitespace, and `+build` metadata handling.
        let v_plain = SemVer::parse("1.6.0").unwrap();
        let v_lower = SemVer::parse("v1.6.0").unwrap();
        let v_upper = SemVer::parse("  V1.6.0+build.42  ").unwrap();
        assert_eq!(v_plain, v_lower);
        assert_eq!(v_plain, v_upper);
        assert_eq!(v_plain.to_string(), "1.6.0");
        assert!(!v_plain.is_prerelease());

        let v_pre = SemVer::parse("v1.6.0-rc.1+sha.abcdef").unwrap();
        assert!(v_pre.is_prerelease());
        assert_eq!(v_pre.to_string(), "1.6.0-rc.1");

        // Canonical SemVer 2.0.0 §11 precedence chain.
        let ordered = [
            "1.0.0-alpha",
            "1.0.0-alpha.1",
            "1.0.0-alpha.beta",
            "1.0.0-beta",
            "1.0.0-beta.2",
            "1.0.0-beta.10",
            "1.0.0-beta.11",
            "1.0.0-rc.1",
            "1.0.0",
            "1.5.1",
            "1.6.0-alpha.1",
            "1.6.0-beta.2",
            "1.6.0-beta.10",
            "1.6.0-rc.1",
            "1.6.0",
            "2.0.0",
        ];
        for pair in ordered.windows(2) {
            let a = SemVer::parse(pair[0]).unwrap();
            let b = SemVer::parse(pair[1]).unwrap();
            assert!(a < b, "expected {a} < {b}");
            assert!(is_newer(&b, &a), "expected is_newer({b}, {a})");
            assert!(!is_newer(&a, &b), "expected !is_newer({a}, {b})");
            assert!(!is_newer(&a, &a), "equal versions must not be newer");
        }

        // Switching PreRelease (1.6.0-rc.1) -> Stable (1.5.1) never proposes a downgrade.
        let current_rc = SemVer::parse("1.6.0-rc.1").unwrap();
        let older_stable = SemVer::parse("1.5.1").unwrap();
        assert!(!is_newer(&older_stable, &current_rc));
        // Upgrading from 1.6.0-rc.1 to stable 1.6.0 is allowed.
        let final_stable = SemVer::parse("1.6.0").unwrap();
        assert!(is_newer(&final_stable, &current_rc));

        // Invalid SemVer inputs rejected cleanly.
        for bad in [
            "",
            "v",
            "vv1.0.0",
            "1.0",
            "1.0.0.0",
            "01.0.0",
            "1.02.0",
            "1.0.0-",
            "1.0.0-01",
            "1.0.0-rc..1",
            "1.0.0+",
            "1.0.0+bad space",
            "not-a-version",
        ] {
            assert!(SemVer::parse(bad).is_err(), "should reject '{bad}'");
        }
    }

    #[test]
    fn url_allowlist_accepts_github_https_and_rejects_untrusted_or_http() {
        assert!(is_allowed_download_url(
            "https://github.com/TheElement45/slatehud-rs/releases/download/v1.6.0/SlateHUD-Setup-1.6.0-x64.exe"
        ));
        assert!(is_allowed_download_url(
            "https://objects.githubusercontent.com/github-production-release-asset/123?token=abc"
        ));
        assert!(is_allowed_download_url(
            "https://release-assets.githubusercontent.com/github-production-release-asset/456"
        ));

        for bad in [
            "",
            "http://github.com/TheElement45/slatehud-rs/releases/download/v1.6.0/SlateHUD.exe",
            "https://evil.example.com/SlateHUD.exe",
            "https://github.com.evil.example/SlateHUD.exe",
            "https://github.com@evil.example/SlateHUD.exe",
            "https://github.com:8443/SlateHUD.exe",
            "file:///C:/Windows/System32/cmd.exe",
            "https://github.com/foo bar",
            "https://github.com/foo\r\nbar",
        ] {
            assert!(!is_allowed_download_url(bad), "should reject '{bad}'");
        }
    }

    #[test]
    fn select_stable_and_prerelease_for_installed_and_portable() {
        let current = SemVer::parse("1.5.1").unwrap();
        let stable_json = r###"{
            "tag_name": "v1.6.0",
            "draft": false,
            "prerelease": false,
            "html_url": "https://github.com/TheElement45/slatehud-rs/releases/tag/v1.6.0",
            "published_at": "2026-06-01T12:00:00Z",
            "body": "## What's Changed\r\n- Fix **Network** 6x bug by @dev in https://github.com/TheElement45/slatehud-rs/pull/10\r\n- Add [Auto-Updater](https://github.com/TheElement45/slatehud-rs)\r\n\r\n**Full Changelog**: https://github.com/TheElement45/slatehud-rs/compare/v1.5.1...v1.6.0",
            "assets": [
                {
                    "name": "SlateHUD-Setup-1.6.0-x64.exe",
                    "browser_download_url": "https://github.com/TheElement45/slatehud-rs/releases/download/v1.6.0/SlateHUD-Setup-1.6.0-x64.exe",
                    "size": 12345678
                },
                {
                    "name": "SlateHUD.exe",
                    "browser_download_url": "https://github.com/TheElement45/slatehud-rs/releases/download/v1.6.0/SlateHUD.exe",
                    "size": 15000000
                },
                {
                    "name": "SHA256SUMS.txt",
                    "browser_download_url": "https://github.com/TheElement45/slatehud-rs/releases/download/v1.6.0/SHA256SUMS.txt",
                    "size": 210
                }
            ]
        }"###;

        let installed = select_stable_release(stable_json, &current, &sample_installed())
            .unwrap()
            .expect("expected installed stable candidate");
        assert_eq!(installed.version, SemVer::parse("1.6.0").unwrap());
        assert_eq!(installed.asset_name, "SlateHUD-Setup-1.6.0-x64.exe");
        assert!(installed.is_installer);
        assert!(!installed.prerelease);
        assert_eq!(
            installed.release_notes,
            vec![
                "What's Changed",
                "• Fix Network 6x bug by @dev",
                "• Add Auto-Updater",
            ]
        );

        let portable = select_stable_release(stable_json, &current, &sample_portable())
            .unwrap()
            .expect("expected portable stable candidate");
        assert_eq!(portable.asset_name, "SlateHUD.exe");
        assert!(!portable.is_installer);

        // Same or newer current version yields None.
        let cur_same = SemVer::parse("1.6.0").unwrap();
        assert!(
            select_stable_release(stable_json, &cur_same, &sample_installed())
                .unwrap()
                .is_none()
        );
        let cur_newer_rc = SemVer::parse("1.7.0-rc.1").unwrap();
        assert!(
            select_stable_release(stable_json, &cur_newer_rc, &sample_installed())
                .unwrap()
                .is_none()
        );

        // Draft or prerelease rejected by select_stable_release.
        let prerelease_obj = stable_json.replace("\"prerelease\": false", "\"prerelease\": true");
        assert!(
            select_stable_release(&prerelease_obj, &current, &sample_installed())
                .unwrap()
                .is_none()
        );
        let draft_obj = stable_json.replace("\"draft\": false", "\"draft\": true");
        assert!(
            select_stable_release(&draft_obj, &current, &sample_installed())
                .unwrap()
                .is_none()
        );

        // Missing SHA256SUMS.txt or untrusted asset host rejects release cleanly.
        let no_sums = stable_json.replace("SHA256SUMS.txt", "OTHER.txt");
        assert!(
            select_stable_release(&no_sums, &current, &sample_installed())
                .unwrap()
                .is_none()
        );
        let bad_host = stable_json.replace(
            "https://github.com/TheElement45/slatehud-rs/releases/download/v1.6.0/SlateHUD.exe",
            "https://evil.example.com/SlateHUD.exe",
        );
        assert!(
            select_stable_release(&bad_host, &current, &sample_portable())
                .unwrap()
                .is_none()
        );
        let http_url = stable_json.replace("https://github.com", "http://github.com");
        assert!(
            select_stable_release(&http_url, &current, &sample_installed())
                .unwrap()
                .is_none()
        );

        // Pre-release list selection skips drafts and picks highest valid SemVer > current.
        let list_json = r#"[
            {
                "tag_name": "v2.0.0-alpha.1",
                "draft": true,
                "prerelease": true,
                "html_url": "https://github.com/TheElement45/slatehud-rs/releases/tag/v2.0.0-alpha.1",
                "assets": [
                    { "name": "SlateHUD.exe", "browser_download_url": "https://github.com/TheElement45/slatehud-rs/releases/download/v2.0.0-alpha.1/SlateHUD.exe", "size": 100 },
                    { "name": "SHA256SUMS.txt", "browser_download_url": "https://github.com/TheElement45/slatehud-rs/releases/download/v2.0.0-alpha.1/SHA256SUMS.txt", "size": 50 }
                ]
            },
            {
                "tag_name": "v1.6.0-beta.2",
                "draft": false,
                "prerelease": true,
                "html_url": "https://github.com/TheElement45/slatehud-rs/releases/tag/v1.6.0-beta.2",
                "assets": [
                    { "name": "SlateHUD.exe", "browser_download_url": "https://github.com/TheElement45/slatehud-rs/releases/download/v1.6.0-beta.2/SlateHUD.exe", "size": 100 },
                    { "name": "SHA256SUMS.txt", "browser_download_url": "https://github.com/TheElement45/slatehud-rs/releases/download/v1.6.0-beta.2/SHA256SUMS.txt", "size": 50 }
                ]
            },
            {
                "tag_name": "v1.6.0-beta.10",
                "draft": false,
                "prerelease": true,
                "html_url": "https://github.com/TheElement45/slatehud-rs/releases/tag/v1.6.0-beta.10",
                "assets": [
                    { "name": "SlateHUD-Setup-1.6.0-beta.10-x64.exe", "browser_download_url": "https://objects.githubusercontent.com/assets/setup.exe", "size": 200 },
                    { "name": "SlateHUD.exe", "browser_download_url": "https://release-assets.githubusercontent.com/assets/SlateHUD.exe", "size": 150 },
                    { "name": "SHA256SUMS.txt", "browser_download_url": "https://github.com/TheElement45/slatehud-rs/releases/download/v1.6.0-beta.10/SHA256SUMS.txt", "size": 50 }
                ]
            }
        ]"#;

        let best_portable = select_prerelease_candidate(list_json, &current, &sample_portable())
            .unwrap()
            .expect("expected beta.10 portable");
        assert_eq!(best_portable.version, SemVer::parse("1.6.0-beta.10").unwrap());
        assert!(best_portable.prerelease);
        assert_eq!(best_portable.asset_name, "SlateHUD.exe");

        let best_installed = select_prerelease_candidate(list_json, &current, &sample_installed())
            .unwrap()
            .expect("expected beta.10 installer");
        assert_eq!(
            best_installed.asset_name,
            "SlateHUD-Setup-1.6.0-beta.10-x64.exe"
        );
        assert!(best_installed.is_installer);
    }

    #[test]
    fn parse_sha256sums_formats_and_validation() {
        let hash_setup = "A1B2C3D4E5F60718293A4B5C6D7E8F90A1B2C3D4E5F60718293A4B5C6D7E8F90";
        let hash_port = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let manifest = format!(
            "\u{FEFF}# SlateHUD checksums\r\n\
             {hash_setup}  SlateHUD-Setup-1.6.0-x64.exe\r\n\
             {hash_port} *SlateHUD.exe\r\n\
             deadbeef  ShortHash.exe\r\n\
             zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz  NonHex.exe\r\n"
        );

        assert_eq!(
            parse_sha256_for_asset(&manifest, "SlateHUD-Setup-1.6.0-x64.exe"),
            Some(hash_setup.to_ascii_lowercase())
        );
        assert_eq!(
            parse_sha256_for_asset(&manifest, "slatehud.exe"),
            Some(hash_port.to_string())
        );
        assert_eq!(parse_sha256_for_asset(&manifest, "ShortHash.exe"), None);
        assert_eq!(parse_sha256_for_asset(&manifest, "NonHex.exe"), None);
        assert_eq!(parse_sha256_for_asset(&manifest, "Missing.exe"), None);
        assert_eq!(parse_sha256_for_asset(&manifest, ""), None);
    }

    #[test]
    fn auto_check_throttle_and_clock_skew_handling() {
        let now = 1_780_000_000i64;
        // Disabled never checks.
        assert!(!should_auto_check(now, 0, false));
        assert!(!should_auto_check(now, now - 200_000, false));

        // Never checked before -> check immediately.
        assert!(should_auto_check(now, 0, true));
        assert!(should_auto_check(now, -10, true));

        // Within 24 hours -> throttled.
        assert!(!should_auto_check(now, now - 1, true));
        assert!(!should_auto_check(now, now - (UPDATE_CHECK_INTERVAL_SECS - 1), true));

        // At or beyond 24 hours -> check.
        assert!(should_auto_check(now, now - UPDATE_CHECK_INTERVAL_SECS, true));
        assert!(should_auto_check(now, now - UPDATE_CHECK_INTERVAL_SECS - 500, true));

        // Minor backward clock skew (<= 24 h) avoids spamming checks; far-future (> 24 h) self-heals.
        assert!(!should_auto_check(now, now + 3_600, true));
        assert!(!should_auto_check(now, now + UPDATE_CHECK_INTERVAL_SECS, true));
        assert!(should_auto_check(now, now + UPDATE_CHECK_INTERVAL_SECS + 1, true));
    }

    #[test]
    fn update_cache_round_trip_and_corrupt_recovery() {
        let dir = std::env::temp_dir().join(format!(
            "slatehud_update_cache_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("update-state.json");

        // Missing file returns default cleanly.
        assert_eq!(load_update_cache(&path), UpdateCacheState::default());

        let state = UpdateCacheState {
            last_checked_unix: 1_780_000_123,
            channel: UpdateChannel::PreRelease,
            latest_version: Some("1.6.0-rc.1".to_string()),
            release_notes: Some("• Fixed network LWF over-reporting".to_string()),
            release_url: Some(
                "https://github.com/TheElement45/slatehud-rs/releases/tag/v1.6.0-rc.1".to_string(),
            ),
            staged_version: Some("1.6.0-rc.1".to_string()),
            staged_asset_name: Some("SlateHUD-Setup-1.6.0-rc.1-x64.exe".to_string()),
            staged_path: Some(dir.join("Updates").join("SlateHUD-Setup-1.6.0-rc.1-x64.exe")),
            staged_sha256: Some(
                "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_string(),
            ),
            staged_is_installer: true,
        };
        save_update_cache(&path, &state).unwrap();
        let loaded = load_update_cache(&path);
        assert_eq!(loaded, state);

        // Corrupt JSON gracefully returns default instead of panicking.
        fs::write(&path, b"{not valid json").unwrap();
        assert_eq!(load_update_cache(&path), UpdateCacheState::default());

        let _ = fs::remove_dir_all(&dir);
    }
}
