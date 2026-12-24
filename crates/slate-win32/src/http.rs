//! Minimal RAII WinHTTP client (no proxy, no redirects, explicit timeouts, strict byte cap).
//! Supports HTTP loopback (`127.0.0.1`, `localhost`, `[::1]`) and HTTPS WAN IP lookup.

use std::ffi::c_void;

use anyhow::{Context as _, Result, bail};
use windows::Win32::Networking::WinHttp::{
    WINHTTP_ACCESS_TYPE_NO_PROXY, WINHTTP_FLAG_SECURE, WINHTTP_OPTION_REDIRECT_POLICY,
    WINHTTP_OPTION_REDIRECT_POLICY_NEVER, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable,
    WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
    WinHttpSetOption, WinHttpSetTimeouts,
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

/// Performs a bounded GET request via WinHTTP with NO proxy and NO redirects.
pub(crate) fn http_get_bytes(url: &str, timeout_ms: i32, max_bytes: usize) -> Result<Vec<u8>> {
    let parsed = parse_url(url)?;
    let host_w = HSTRING::from(parsed.host);
    let path_w = HSTRING::from(parsed.path_and_query);

    // SAFETY: WinHTTP handles are each owned by `OwnedHInternet` and dropped in reverse order.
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

    unsafe {
        WinHttpSetTimeouts(session.0, timeout_ms, timeout_ms, timeout_ms, timeout_ms)
            .context("WinHttpSetTimeouts")?;
    }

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
        WinHttpReceiveResponse(request.0, std::ptr::null_mut()).context("WinHttpReceiveResponse")?;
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
    if status_code < 200 || status_code >= 300 {
        bail!("HTTP status {status_code}");
    }

    let mut body = Vec::new();
    loop {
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

    Ok(body)
}
