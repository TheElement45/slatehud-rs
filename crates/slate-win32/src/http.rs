//! Minimal RAII WinHTTP client (explicit redirect control, timeouts, strict byte caps).
//! Supports HTTP loopback (`127.0.0.1`, `localhost`, `[::1]`), HTTPS WAN IP lookup,
//! iTunes artwork downloads, and streaming HTTPS auto-updater requests with SHA-256 hashing.

use std::ffi::c_void;
use std::fmt;
use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use sha2::{Digest as _, Sha256};
use windows::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER;
use windows::Win32::Networking::WinHttp::{
    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_ACCESS_TYPE_NO_PROXY, WINHTTP_ADDREQ_FLAG_ADD,
    WINHTTP_FLAG_SECURE, WINHTTP_OPTION_REDIRECT_POLICY, WINHTTP_OPTION_REDIRECT_POLICY_NEVER,
    WINHTTP_QUERY_CONTENT_LENGTH, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_LOCATION,
    WINHTTP_QUERY_STATUS_CODE, WinHttpAddRequestHeaders, WinHttpCloseHandle, WinHttpConnect,
    WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable, WinHttpQueryHeaders,
    WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetOption,
    WinHttpSetTimeouts,
};
use windows::core::{HSTRING, PCWSTR, w};

const UPDATER_USER_AGENT: &str = concat!("SlateHUD/", env!("CARGO_PKG_VERSION"));
const UPDATER_MAX_REDIRECTS: usize = 5;
const STREAM_CHUNK_BYTES: usize = 65_536;
const PROGRESS_BYTE_STEP: u64 = 131_072;

/// Structured error surfaced when GitHub API / CDN responds with HTTP `403` or `429`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateLimitError {
    pub status_code: u32,
}

impl fmt::Display for RateLimitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.status_code == 403 {
            write!(
                f,
                "GitHub API rate limit exceeded (HTTP 403); please try again later"
            )
        } else {
            write!(
                f,
                "rate limited by update server (HTTP {}); please try again later",
                self.status_code
            )
        }
    }
}

impl std::error::Error for RateLimitError {}

struct OwnedHInternet(*mut c_void);

impl Drop for OwnedHInternet {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was returned by a WinHTTP open/connect/request call.
            let _ = unsafe { WinHttpCloseHandle(self.0) };
        }
    }
}

struct ParsedUrl {
    secure: bool,
    host: String,
    port: u16,
    path_and_query: String,
}

impl ParsedUrl {
    fn origin(&self) -> String {
        let scheme = if self.secure { "https" } else { "http" };
        let default_port = if self.secure { 443 } else { 80 };
        let host_fmt = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if self.port == default_port {
            format!("{scheme}://{host_fmt}")
        } else {
            format!("{scheme}://{host_fmt}:{}", self.port)
        }
    }
}

fn parse_url(url: &str) -> Result<ParsedUrl> {
    let trimmed = url.trim();
    let (secure, rest) = if let Some(r) = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("HTTPS://"))
    {
        (true, r)
    } else if let Some(r) = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("HTTP://"))
    {
        (false, r)
    } else {
        bail!("unsupported URL scheme: {trimmed}");
    };

    let (authority, tail) = match rest.find(['/', '?', '#']) {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    if authority.is_empty() || authority.contains('@') {
        bail!("invalid URL authority: {authority}");
    }

    let (host, port) = if let Some(after_bracket) = authority.strip_prefix('[') {
        let Some((ipv6, port_part)) = after_bracket.split_once(']') else {
            bail!("unterminated IPv6 literal in URL");
        };
        let port = if let Some(p) = port_part.strip_prefix(':') {
            p.parse::<u16>().context("invalid URL port")?
        } else if port_part.is_empty() {
            if secure { 443 } else { 80 }
        } else {
            bail!("invalid IPv6 URL port tail: {port_part}");
        };
        // WinHttpConnect expects IPv6 literals WITHOUT square brackets.
        (ipv6.to_string(), port)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        (h.to_string(), p.parse::<u16>().context("invalid URL port")?)
    } else {
        (authority.to_string(), if secure { 443 } else { 80 })
    };

    let path_and_query = tail.split('#').next().unwrap_or("/").to_string();
    let path_and_query = if path_and_query.is_empty() {
        "/".to_string()
    } else if !path_and_query.starts_with('/') {
        format!("/{path_and_query}")
    } else {
        path_and_query
    };

    Ok(ParsedUrl {
        secure,
        host,
        port,
        path_and_query,
    })
}

fn resolve_redirect(base: &ParsedUrl, location: &str) -> Result<String> {
    let loc = location.trim();
    if loc.is_empty() {
        bail!("empty redirect Location header");
    }
    let lower = loc.to_ascii_lowercase();
    if lower.starts_with("https://") || lower.starts_with("http://") {
        return Ok(loc.to_string());
    }
    if loc.starts_with("//") {
        let scheme = if base.secure { "https:" } else { "http:" };
        return Ok(format!("{scheme}{loc}"));
    }
    if loc.starts_with('/') {
        return Ok(format!("{}{loc}", base.origin()));
    }
    let dir = match base.path_and_query.split('?').next().unwrap_or("/").rfind('/') {
        Some(idx) => &base.path_and_query[..=idx],
        None => "/",
    };
    Ok(format!("{}{dir}{loc}", base.origin()))
}

fn query_location_header(request: *mut c_void) -> Result<String> {
    let mut len_bytes = 0u32;
    // SAFETY: first call probes required buffer size in bytes.
    let probe = unsafe {
        WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_LOCATION,
            PCWSTR::null(),
            None,
            &mut len_bytes,
            std::ptr::null_mut(),
        )
    };
    if probe.is_ok() || len_bytes == 0 {
        bail!("missing redirect Location header");
    }
    let last_err = std::io::Error::last_os_error();
    if last_err.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER.0 as i32) {
        return Err(last_err).context("WinHttpQueryHeaders Location size");
    }
    let mut buf = vec![0u16; (len_bytes as usize).div_ceil(2)];
    unsafe {
        WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_LOCATION,
            PCWSTR::null(),
            Some(buf.as_mut_ptr().cast()),
            &mut len_bytes,
            std::ptr::null_mut(),
        )
        .context("WinHttpQueryHeaders Location")?;
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Ok(String::from_utf16_lossy(&buf[..end]))
}

/// Performs a bounded GET request via WinHTTP with NO proxy and NO redirects.
pub(crate) fn http_get_bytes(url: &str, timeout_ms: i32, max_bytes: usize) -> Result<Vec<u8>> {
    http_get_bytes_with_redirects(url, timeout_ms, max_bytes, 0, true)
}

/// Performs a bounded GET request via WinHTTP with NO proxy, manual redirect handling
/// (so HTTPS->HTTP downgrades are strictly impossible), total deadline, and strict byte cap.
pub(crate) fn http_get_bytes_with_redirects(
    url: &str,
    timeout_ms: i32,
    max_bytes: usize,
    max_redirects: usize,
    disallow_https_downgrade: bool,
) -> Result<Vec<u8>> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(100) as u64);
    let mut current_url = url.to_string();
    let initial_secure = parse_url(&current_url)?.secure;

    // SAFETY: WinHTTP session handle is owned by `OwnedHInternet`.
    let session = OwnedHInternet(unsafe {
        WinHttpOpen(
            w!("SlateHUD/1.0"),
            WINHTTP_ACCESS_TYPE_NO_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        )
    });
    if session.0.is_null() {
        bail!("WinHttpOpen failed: {}", std::io::Error::last_os_error());
    }

    for hop in 0..=max_redirects {
        let parsed = parse_url(&current_url)?;
        if disallow_https_downgrade && initial_secure && !parsed.secure {
            bail!("refusing HTTPS->HTTP redirect downgrade");
        }

        let remaining_ms = deadline
            .saturating_duration_since(Instant::now())
            .as_millis()
            .clamp(50, timeout_ms.max(100) as u128) as i32;
        unsafe {
            WinHttpSetTimeouts(
                session.0,
                remaining_ms,
                remaining_ms,
                remaining_ms,
                remaining_ms,
            )
            .context("WinHttpSetTimeouts")?;
        }

        let host_w = HSTRING::from(parsed.host.clone());
        let path_w = HSTRING::from(parsed.path_and_query.clone());
        let connect = OwnedHInternet(unsafe { WinHttpConnect(session.0, &host_w, parsed.port, 0) });
        if connect.0.is_null() {
            bail!("WinHttpConnect failed: {}", std::io::Error::last_os_error());
        }

        let flags = if parsed.secure {
            WINHTTP_FLAG_SECURE
        } else {
            Default::default()
        };
        let request = OwnedHInternet(unsafe {
            WinHttpOpenRequest(
                connect.0,
                w!("GET"),
                &path_w,
                PCWSTR::null(),
                PCWSTR::null(),
                std::ptr::null(),
                flags,
            )
        });
        if request.0.is_null() {
            bail!(
                "WinHttpOpenRequest failed: {}",
                std::io::Error::last_os_error()
            );
        }

        let redirect_policy = WINHTTP_OPTION_REDIRECT_POLICY_NEVER;
        unsafe {
            WinHttpSetOption(
                Some(request.0),
                WINHTTP_OPTION_REDIRECT_POLICY,
                Some(&redirect_policy.to_ne_bytes()),
            )
            .context("disable WinHTTP redirects")?;

            WinHttpSendRequest(request.0, None, None, 0, 0, 0).context("WinHttpSendRequest")?;
            WinHttpReceiveResponse(request.0, std::ptr::null_mut())
                .context("WinHttpReceiveResponse")?;
        }

        let mut status_code = 0u32;
        let mut status_size = std::mem::size_of::<u32>() as u32;
        unsafe {
            WinHttpQueryHeaders(
                request.0,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                PCWSTR::null(),
                Some((&raw mut status_code).cast()),
                &mut status_size,
                std::ptr::null_mut(),
            )
            .context("WinHttpQueryHeaders status")?;
        }

        if matches!(status_code, 301 | 302 | 303 | 307 | 308) {
            if hop >= max_redirects {
                bail!("exceeded max redirects ({max_redirects})");
            }
            let loc = query_location_header(request.0)?;
            let next_url = resolve_redirect(&parsed, &loc)?;
            let next_parsed = parse_url(&next_url)?;
            if disallow_https_downgrade && parsed.secure && !next_parsed.secure {
                bail!("refusing HTTPS->HTTP redirect downgrade");
            }
            current_url = next_url;
            continue;
        }

        if !(200..300).contains(&status_code) {
            bail!("HTTP status {status_code}");
        }

        let mut body = Vec::new();
        loop {
            if Instant::now() >= deadline {
                bail!("HTTP body read timed out");
            }
            let mut avail = 0u32;
            unsafe {
                WinHttpQueryDataAvailable(request.0, &mut avail)
                    .context("WinHttpQueryDataAvailable")?;
            }
            if avail == 0 {
                break;
            }
            let chunk_len = (avail as usize).min(65_536);
            if body.len().saturating_add(chunk_len) > max_bytes {
                bail!("HTTP response exceeded {max_bytes} byte cap");
            }
            let start = body.len();
            body.resize(start + chunk_len, 0);
            let mut read = 0u32;
            unsafe {
                WinHttpReadData(
                    request.0,
                    body[start..].as_mut_ptr().cast(),
                    chunk_len as u32,
                    &mut read,
                )
                .context("WinHttpReadData")?;
            }
            body.truncate(start + read as usize);
            if read == 0 {
                break;
            }
        }

        return Ok(body);
    }

    bail!("exceeded max redirects ({max_redirects})")
}

/// Opens a WinHTTP session for updater calls using `WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY`
/// with automatic fallback to `WINHTTP_ACCESS_TYPE_NO_PROXY` and `SlateHUD/<version>` UA.
fn open_updater_session() -> Result<OwnedHInternet> {
    let ua = HSTRING::from(UPDATER_USER_AGENT);
    // SAFETY: handle is immediately wrapped in RAII `OwnedHInternet`.
    let auto = OwnedHInternet(unsafe {
        WinHttpOpen(
            &ua,
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        )
    });
    if !auto.0.is_null() {
        return Ok(auto);
    }
    // SAFETY: handle is immediately wrapped in RAII `OwnedHInternet`.
    let direct = OwnedHInternet(unsafe {
        WinHttpOpen(
            &ua,
            WINHTTP_ACCESS_TYPE_NO_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        )
    });
    if direct.0.is_null() {
        bail!("WinHttpOpen failed: {}", std::io::Error::last_os_error());
    }
    Ok(direct)
}

fn query_content_length(request: *mut c_void) -> Option<u64> {
    let mut len_bytes = 0u32;
    // SAFETY: size-probe query for `WINHTTP_QUERY_CONTENT_LENGTH`.
    let probe = unsafe {
        WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_CONTENT_LENGTH,
            PCWSTR::null(),
            None,
            &mut len_bytes,
            std::ptr::null_mut(),
        )
    };
    if probe.is_ok() || len_bytes == 0 || len_bytes > 128 {
        return None;
    }
    let last_err = std::io::Error::last_os_error();
    if last_err.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER.0 as i32) {
        return None;
    }
    let mut buf = vec![0u16; (len_bytes as usize).div_ceil(2)];
    // SAFETY: `buf` is sized to `len_bytes` bytes per size probe above.
    unsafe {
        WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_CONTENT_LENGTH,
            PCWSTR::null(),
            Some(buf.as_mut_ptr().cast()),
            &mut len_bytes,
            std::ptr::null_mut(),
        )
        .ok()?;
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end]).trim().parse::<u64>().ok()
}

/// Active HTTPS response holding request & connection handles in child-first drop order.
struct OpenHttpsResponse {
    request: OwnedHInternet,
    _connect: OwnedHInternet,
    content_length: Option<u64>,
}

fn open_updater_https_request(
    session: &OwnedHInternet,
    url: &str,
    extra_headers: &[(&str, &str)],
    timeout_ms: i32,
    cancel: &AtomicBool,
) -> Result<OpenHttpsResponse> {
    let mut current_url = url.trim().to_string();
    let initial = parse_url(&current_url)?;
    if !initial.secure {
        bail!("updater refuses non-HTTPS URL");
    }
    let initial_host = initial.host;
    let op_timeout = timeout_ms.max(1_000);

    for hop in 0..=UPDATER_MAX_REDIRECTS {
        if cancel.load(Ordering::Acquire) {
            bail!("request cancelled");
        }
        let parsed = parse_url(&current_url)?;
        if !parsed.secure {
            bail!("refusing HTTPS->HTTP redirect downgrade");
        }

        // SAFETY: `session.0` is a valid open WinHTTP session handle.
        unsafe {
            WinHttpSetTimeouts(session.0, op_timeout, op_timeout, op_timeout, op_timeout)
                .context("WinHttpSetTimeouts")?;
        }

        let host_w = HSTRING::from(parsed.host.clone());
        let path_w = HSTRING::from(parsed.path_and_query.clone());
        // SAFETY: handle immediately owned by `OwnedHInternet`.
        let connect =
            OwnedHInternet(unsafe { WinHttpConnect(session.0, &host_w, parsed.port, 0) });
        if connect.0.is_null() {
            bail!("WinHttpConnect failed: {}", std::io::Error::last_os_error());
        }

        // SAFETY: handle immediately owned by `OwnedHInternet` (dropped before `connect`).
        let request = OwnedHInternet(unsafe {
            WinHttpOpenRequest(
                connect.0,
                w!("GET"),
                &path_w,
                PCWSTR::null(),
                PCWSTR::null(),
                std::ptr::null(),
                WINHTTP_FLAG_SECURE,
            )
        });
        if request.0.is_null() {
            bail!(
                "WinHttpOpenRequest failed: {}",
                std::io::Error::last_os_error()
            );
        }

        let redirect_policy = WINHTTP_OPTION_REDIRECT_POLICY_NEVER;
        // SAFETY: `request.0` is valid for the duration of option/header/send/receive calls.
        unsafe {
            WinHttpSetOption(
                Some(request.0),
                WINHTTP_OPTION_REDIRECT_POLICY,
                Some(&redirect_policy.to_ne_bytes()),
            )
            .context("disable WinHTTP redirects")?;
        }

        if !extra_headers.is_empty() && parsed.host.eq_ignore_ascii_case(&initial_host) {
            let mut hdr_block = String::new();
            for (name, value) in extra_headers {
                hdr_block.push_str(name);
                hdr_block.push_str(": ");
                hdr_block.push_str(value);
                hdr_block.push_str("\r\n");
            }
            let hdr_u16: Vec<u16> = hdr_block.encode_utf16().collect();
            // SAFETY: `hdr_u16` slice length is passed to `WinHttpAddRequestHeaders`.
            unsafe {
                WinHttpAddRequestHeaders(request.0, &hdr_u16, WINHTTP_ADDREQ_FLAG_ADD)
                    .context("WinHttpAddRequestHeaders")?;
            }
        }

        if cancel.load(Ordering::Acquire) {
            bail!("request cancelled");
        }

        // SAFETY: `request.0` is valid; synchronous WinHTTP GET with no body.
        unsafe {
            WinHttpSendRequest(request.0, None, None, 0, 0, 0).context("WinHttpSendRequest")?;
            WinHttpReceiveResponse(request.0, std::ptr::null_mut())
                .context("WinHttpReceiveResponse")?;
        }

        let mut status_code = 0u32;
        let mut status_size = std::mem::size_of::<u32>() as u32;
        // SAFETY: `status_code` is a valid stack `u32`.
        unsafe {
            WinHttpQueryHeaders(
                request.0,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                PCWSTR::null(),
                Some((&raw mut status_code).cast()),
                &mut status_size,
                std::ptr::null_mut(),
            )
            .context("WinHttpQueryHeaders status")?;
        }

        if matches!(status_code, 301 | 302 | 303 | 307 | 308) {
            if hop >= UPDATER_MAX_REDIRECTS {
                bail!("exceeded max redirects ({UPDATER_MAX_REDIRECTS})");
            }
            let loc = query_location_header(request.0)?;
            let next_url = resolve_redirect(&parsed, &loc)?;
            let next_parsed = parse_url(&next_url)?;
            if !next_parsed.secure {
                bail!("refusing HTTPS->HTTP redirect downgrade");
            }
            current_url = next_url;
            continue;
        }

        if matches!(status_code, 403 | 429) {
            return Err(anyhow::Error::new(RateLimitError { status_code }));
        }

        if !(200..300).contains(&status_code) {
            bail!("HTTP status {status_code}");
        }

        let content_length = query_content_length(request.0);
        return Ok(OpenHttpsResponse {
            request,
            _connect: connect,
            content_length,
        });
    }

    bail!("exceeded max redirects ({UPDATER_MAX_REDIRECTS})")
}

/// Performs a strict HTTPS-only GET request (auto-proxy with direct fallback, up to 5 redirects,
/// no HTTPS->HTTP downgrade, cancellation, and byte cap) returning UTF-8 text.
/// Surfaces HTTP `403`/`429` as [`RateLimitError`].
pub(crate) fn http_get_text_with_headers(
    url: &str,
    extra_headers: &[(&str, &str)],
    timeout_ms: i32,
    max_bytes: usize,
    cancel: &AtomicBool,
) -> Result<String> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(1_000) as u64);
    let session = open_updater_session()?;
    let resp = open_updater_https_request(&session, url, extra_headers, timeout_ms, cancel)?;

    if resp.content_length.is_some_and(|n| n > max_bytes as u64) {
        bail!("HTTP response exceeded {max_bytes} byte cap");
    }

    let mut body = Vec::new();
    loop {
        if cancel.load(Ordering::Acquire) {
            bail!("request cancelled");
        }
        if Instant::now() >= deadline {
            bail!("HTTP body read timed out");
        }
        let mut avail = 0u32;
        // SAFETY: `resp.request.0` is an active received WinHTTP request handle.
        unsafe {
            WinHttpQueryDataAvailable(resp.request.0, &mut avail)
                .context("WinHttpQueryDataAvailable")?;
        }
        if avail == 0 {
            break;
        }
        let chunk_len = (avail as usize).min(STREAM_CHUNK_BYTES);
        if body.len().saturating_add(chunk_len) > max_bytes {
            bail!("HTTP response exceeded {max_bytes} byte cap");
        }
        let start = body.len();
        body.resize(start + chunk_len, 0);
        let mut read = 0u32;
        // SAFETY: `body[start..]` has `chunk_len` writable bytes.
        unsafe {
            WinHttpReadData(
                resp.request.0,
                body[start..].as_mut_ptr().cast(),
                chunk_len as u32,
                &mut read,
            )
            .context("WinHttpReadData")?;
        }
        body.truncate(start + read as usize);
        if read == 0 {
            break;
        }
    }

    String::from_utf8(body).context("decoding UTF-8 HTTP response")
}

struct PartFileCleanup<'a> {
    path: &'a Path,
    keep: bool,
}

impl Drop for PartFileCleanup<'_> {
    fn drop(&mut self) {
        if !self.keep {
            let _ = fs::remove_file(self.path);
        }
    }
}

/// Streams an HTTPS response directly to `dest_part_path` in 64 KiB chunks while incrementally
/// computing its SHA-256 digest (`sha2::Sha256`, zero large RAM buffer).
///
/// - Enforces strict HTTPS-only (no HTTPS->HTTP redirect downgrade, up to 5 redirects).
/// - Checks `cancel` before request open and on every 64 KiB chunk.
/// - Throttles `on_progress(downloaded, total)` to ~1% or 128 KiB steps plus completion.
/// - Calls `sync_all()` on completion and always removes `dest_part_path` on error or cancel.
/// - Returns lowercase 64-character hex SHA-256 on success.
pub(crate) fn http_download_file_sha256<F>(
    url: &str,
    dest_part_path: &Path,
    timeout_ms: i32,
    max_bytes: u64,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<String>
where
    F: FnMut(u64, Option<u64>),
{
    if cancel.load(Ordering::Acquire) {
        bail!("download cancelled");
    }

    // Declared BEFORE `file` so `file` closes first and `cleanup` removes `.part` cleanly on error.
    let mut cleanup = PartFileCleanup {
        path: dest_part_path,
        keep: false,
    };

    let session = open_updater_session()?;
    let resp = open_updater_https_request(&session, url, &[], timeout_ms, cancel)?;

    if let Some(total) = resp.content_length
        && total > max_bytes
    {
        bail!("download size ({total} bytes) exceeds {max_bytes} byte cap");
    }

    if let Some(parent) = dest_part_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("creating updates directory {}", parent.display()))?;
    }

    let mut file = fs::File::create(dest_part_path)
        .with_context(|| format!("creating partial update file {}", dest_part_path.display()))?;
    let mut buf = vec![0u8; STREAM_CHUNK_BYTES];
    let mut hasher = Sha256::new();
    let mut downloaded: u64 = 0;
    let mut last_reported_bytes: u64 = 0;
    let mut last_reported_pct: u64 = 0;

    on_progress(0, resp.content_length);

    loop {
        if cancel.load(Ordering::Acquire) {
            bail!("download cancelled");
        }
        let mut avail = 0u32;
        // SAFETY: `resp.request.0` is an active received WinHTTP request handle.
        unsafe {
            WinHttpQueryDataAvailable(resp.request.0, &mut avail)
                .context("WinHttpQueryDataAvailable")?;
        }
        if avail == 0 {
            break;
        }
        let to_read = (avail as usize).min(buf.len());
        if downloaded.saturating_add(to_read as u64) > max_bytes {
            bail!("download exceeded {max_bytes} byte cap");
        }
        let mut read = 0u32;
        // SAFETY: `buf` has `to_read` writable bytes.
        unsafe {
            WinHttpReadData(
                resp.request.0,
                buf.as_mut_ptr().cast(),
                to_read as u32,
                &mut read,
            )
            .context("WinHttpReadData")?;
        }
        if read == 0 {
            break;
        }
        let chunk = &buf[..read as usize];
        file.write_all(chunk)
            .with_context(|| format!("writing {}", dest_part_path.display()))?;
        hasher.update(chunk);
        downloaded = downloaded.saturating_add(read as u64);

        let pct_advanced = resp
            .content_length
            .filter(|&t| t > 0)
            .is_some_and(|t| (downloaded.saturating_mul(100) / t) > last_reported_pct);
        let bytes_advanced = downloaded.saturating_sub(last_reported_bytes) >= PROGRESS_BYTE_STEP;
        if pct_advanced || bytes_advanced {
            last_reported_bytes = downloaded;
            if let Some(t) = resp.content_length.filter(|&t| t > 0) {
                last_reported_pct = downloaded.saturating_mul(100) / t;
            }
            on_progress(downloaded, resp.content_length);
        }
    }

    if cancel.load(Ordering::Acquire) {
        bail!("download cancelled");
    }
    if let Some(expected_len) = resp.content_length
        && downloaded != expected_len
    {
        bail!("incomplete download: received {downloaded} of {expected_len} bytes");
    }

    file.sync_all()
        .with_context(|| format!("syncing {}", dest_part_path.display()))?;
    drop(file);

    if downloaded != last_reported_bytes {
        on_progress(downloaded, resp.content_length);
    }

    cleanup.keep = true;
    Ok(hex::encode(hasher.finalize()))
}
