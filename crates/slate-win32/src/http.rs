//! Minimal RAII WinHTTP client (no proxy, explicit redirect control, timeouts, strict byte cap).
//! Supports HTTP loopback (`127.0.0.1`, `localhost`, `[::1]`), HTTPS WAN IP lookup,
//! and iTunes artwork downloads with bounded redirects and no HTTPS->HTTP downgrade.

use std::ffi::c_void;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use windows::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER;
use windows::Win32::Networking::WinHttp::{
    WINHTTP_ACCESS_TYPE_NO_PROXY, WINHTTP_FLAG_SECURE, WINHTTP_OPTION_REDIRECT_POLICY,
    WINHTTP_OPTION_REDIRECT_POLICY_NEVER, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_LOCATION,
    WINHTTP_QUERY_STATUS_CODE, WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest,
    WinHttpQueryDataAvailable, WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse,
    WinHttpSendRequest, WinHttpSetOption, WinHttpSetTimeouts,
};
use windows::core::{HSTRING, PCWSTR, w};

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
