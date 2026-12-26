//! Direct single-UAC self-elevation for DNS switching (`--apply-dns`).
//!
//! Replaces the legacy double-UAC / 2 s named-pipe race by invoking
//! `ShellExecuteExW("runas")` directly on the current executable with
//! `--apply-dns <adapter> <mode> [primary] [secondary]`, cleanly surfacing
//! `ERROR_CANCELLED (1223)`. The ONLY permitted external spawns here are
//! `netsh.exe` and `ipconfig.exe` from `GetSystemDirectoryW` per `AGENTS.md`.

use std::net::IpAddr;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;

use windows::Win32::Foundation::ERROR_CANCELLED;
use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows::Win32::System::Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject};
use windows::Win32::UI::Shell::{
    IsUserAnAdmin, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
use windows::core::{HSTRING, PCWSTR, w};

use crate::OwnedHandle;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug)]
pub enum DnsApplyError {
    Cancelled,
    InvalidArguments(String),
    LaunchFailed(String),
    CommandFailed(String),
}

impl std::fmt::Display for DnsApplyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => write!(f, "DNS change cancelled by user (UAC declined)"),
            Self::InvalidArguments(msg) => write!(f, "invalid DNS arguments: {msg}"),
            Self::LaunchFailed(msg) => write!(f, "failed to launch elevated DNS helper: {msg}"),
            Self::CommandFailed(msg) => write!(f, "DNS update failed: {msg}"),
        }
    }
}

impl std::error::Error for DnsApplyError {}

pub fn is_process_elevated() -> bool {
    // SAFETY: read-only elevation token check.
    unsafe { IsUserAnAdmin() }.as_bool()
}

fn validate_adapter(adapter: &str) -> Result<(), DnsApplyError> {
    let trimmed = adapter.trim();
    if trimmed.is_empty()
        || trimmed.contains('"')
        || trimmed.chars().any(|c| c.is_control())
    {
        return Err(DnsApplyError::InvalidArguments(
            "adapter name is empty or contains invalid characters".to_string(),
        ));
    }
    Ok(())
}

fn validate_ip(raw: &str) -> Result<IpAddr, DnsApplyError> {
    if raw.contains('%') {
        return Err(DnsApplyError::InvalidArguments(
            "DNS IP must not include a zone suffix".to_string(),
        ));
    }
    raw.trim()
        .parse::<IpAddr>()
        .map_err(|_| DnsApplyError::InvalidArguments(format!("invalid IP address: {raw}")))
}

fn system_tool_path(exe_name: &str) -> PathBuf {
    let mut buf = [0u16; 260];
    // SAFETY: querying Windows System32 directory into fixed buffer.
    let len = unsafe { GetSystemDirectoryW(Some(&mut buf)) } as usize;
    if len == 0 || len > buf.len() {
        return PathBuf::from(exe_name);
    }
    let dir = String::from_utf16_lossy(&buf[..len]);
    PathBuf::from(dir).join(exe_name)
}

fn run_hidden_system_tool(exe: &str, args: &[String]) -> Result<(), DnsApplyError> {
    let path = system_tool_path(exe);
    let output = Command::new(path)
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| DnsApplyError::CommandFailed(format!("{exe}: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        return Err(DnsApplyError::CommandFailed(format!("{exe}: {detail}")));
    }
    Ok(())
}

/// Applies DNS directly using `netsh.exe` and `ipconfig.exe /flushdns`.
/// Caller must already be elevated.
pub fn apply_dns_direct(
    adapter: &str,
    mode: &str,
    primary: Option<&str>,
    secondary: Option<&str>,
) -> Result<(), DnsApplyError> {
    validate_adapter(adapter)?;
    let adapter = adapter.trim();
    let mode_lower = mode.trim().to_ascii_lowercase();

    match mode_lower.as_str() {
        "dhcp" | "auto" => {
            run_hidden_system_tool(
                "netsh.exe",
                &[
                    "interface".to_string(),
                    "ipv4".to_string(),
                    "set".to_string(),
                    "dnsservers".to_string(),
                    format!("name={adapter}"),
                    "source=dhcp".to_string(),
                ],
            )?;
            let _ = run_hidden_system_tool(
                "netsh.exe",
                &[
                    "interface".to_string(),
                    "ipv6".to_string(),
                    "set".to_string(),
                    "dnsservers".to_string(),
                    format!("name={adapter}"),
                    "source=dhcp".to_string(),
                ],
            );
        }
        "static" => {
            let p_raw = primary.ok_or_else(|| {
                DnsApplyError::InvalidArguments("static mode requires a primary IP".to_string())
            })?;
            let p_ip = validate_ip(p_raw)?;
            let family = match p_ip {
                IpAddr::V4(_) => "ipv4",
                IpAddr::V6(_) => "ipv6",
            };
            run_hidden_system_tool(
                "netsh.exe",
                &[
                    "interface".to_string(),
                    family.to_string(),
                    "set".to_string(),
                    "dnsservers".to_string(),
                    format!("name={adapter}"),
                    "source=static".to_string(),
                    format!("address={p_ip}"),
                    "validate=no".to_string(),
                ],
            )?;
            if let Some(s_raw) = secondary.filter(|s| !s.trim().is_empty()) {
                let s_ip = validate_ip(s_raw)?;
                if s_ip.is_ipv4() != p_ip.is_ipv4() {
                    return Err(DnsApplyError::InvalidArguments(
                        "primary and secondary DNS must share IP family".to_string(),
                    ));
                }
                run_hidden_system_tool(
                    "netsh.exe",
                    &[
                        "interface".to_string(),
                        family.to_string(),
                        "add".to_string(),
                        "dnsservers".to_string(),
                        format!("name={adapter}"),
                        format!("address={s_ip}"),
                        "index=2".to_string(),
                        "validate=no".to_string(),
                    ],
                )?;
            }
        }
        _ => {
            return Err(DnsApplyError::InvalidArguments(format!(
                "unknown mode '{mode}' (expected dhcp|auto|static)"
            )));
        }
    }

    let _ = run_hidden_system_tool("ipconfig.exe", &["/flushdns".to_string()]);
    Ok(())
}

fn quote_windows_arg(arg: &str) -> String {
    let trailing_slashes = arg.bytes().rev().take_while(|&b| b == b'\\').count();
    let mut out = String::with_capacity(arg.len() + trailing_slashes + 2);
    out.push('"');
    out.push_str(arg);
    for _ in 0..trailing_slashes {
        out.push('\\');
    }
    out.push('"');
    out
}

fn build_elevated_dns_params(
    adapter: &str,
    mode_lower: &str,
    validated_ips: Option<(IpAddr, Option<IpAddr>)>,
) -> String {
    let mut params = format!(
        "--apply-dns {} {}",
        quote_windows_arg(adapter.trim()),
        mode_lower
    );
    if let Some((p_ip, s_ip)) = validated_ips {
        params.push(' ');
        params.push_str(&p_ip.to_string());
        if let Some(sec) = s_ip {
            params.push(' ');
            params.push_str(&sec.to_string());
        }
    }
    params
}

/// Applies DNS if already elevated, otherwise triggers a single `ShellExecuteExW("runas")`
/// UAC prompt invoking this executable with `--apply-dns <adapter> <mode> [primary] [secondary]`.
pub fn apply_dns_command(
    adapter: &str,
    mode: &str,
    primary: Option<&str>,
    secondary: Option<&str>,
) -> Result<(), DnsApplyError> {
    validate_adapter(adapter)?;
    let mode_lower = mode.trim().to_ascii_lowercase();
    let validated_ips = if mode_lower == "static" {
        let p = primary.ok_or_else(|| {
            DnsApplyError::InvalidArguments("static mode requires a primary IP".to_string())
        })?;
        let p_ip = validate_ip(p)?;
        let s_ip = if let Some(s) = secondary.filter(|s| !s.trim().is_empty()) {
            let parsed = validate_ip(s)?;
            if parsed.is_ipv4() != p_ip.is_ipv4() {
                return Err(DnsApplyError::InvalidArguments(
                    "primary and secondary DNS must share IP family".to_string(),
                ));
            }
            Some(parsed)
        } else {
            None
        };
        Some((p_ip, s_ip))
    } else if matches!(mode_lower.as_str(), "dhcp" | "auto") {
        None
    } else {
        return Err(DnsApplyError::InvalidArguments(format!(
            "unknown mode '{mode}' (expected dhcp|auto|static)"
        )));
    };

    if is_process_elevated() {
        return apply_dns_direct(adapter, mode, primary, secondary);
    }

    let exe_path = std::env::current_exe()
        .map_err(|e| DnsApplyError::LaunchFailed(format!("current_exe: {e}")))?;
    let exe_w = HSTRING::from(exe_path.as_os_str());
    let params = build_elevated_dns_params(adapter, &mode_lower, validated_ips);
    let params_w = HSTRING::from(params);

    let mut sei = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(exe_w.as_ptr()),
        lpParameters: PCWSTR(params_w.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };

    // SAFETY: `sei` fields point to live UTF-16 `HSTRING`s for the duration of `ShellExecuteExW`.
    if let Err(err) = unsafe { ShellExecuteExW(&mut sei) } {
        if err.code() == ERROR_CANCELLED.to_hresult() {
            return Err(DnsApplyError::Cancelled);
        }
        return Err(DnsApplyError::LaunchFailed(err.to_string()));
    }

    let proc_handle = OwnedHandle(sei.hProcess);
    if !proc_handle.is_valid() {
        return Err(DnsApplyError::LaunchFailed(
            "elevated process returned null handle".to_string(),
        ));
    }

    // SAFETY: waiting on owned child process handle returned by `ShellExecuteExW`.
    unsafe {
        let _ = WaitForSingleObject(proc_handle.0, INFINITE);
    }
    let mut exit_code = 1u32;
    unsafe {
        let _ = GetExitCodeProcess(proc_handle.0, &mut exit_code);
    }
    if exit_code == 0 {
        Ok(())
    } else {
        Err(DnsApplyError::CommandFailed(format!(
            "elevated helper exited with code {exit_code}"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn elevated_dns_quoting_doubles_trailing_backslashes_and_only_appends_static_ips() {
        assert_eq!(quote_windows_arg("Wi-Fi"), "\"Wi-Fi\"");
        assert_eq!(quote_windows_arg(r"Wi-Fi\"), r#""Wi-Fi\\""#);
        assert_eq!(quote_windows_arg(r"A\B\\"), r#""A\B\\\\""#);

        let dhcp_params = build_elevated_dns_params(r"Wi-Fi\", "dhcp", None);
        assert_eq!(dhcp_params, r#"--apply-dns "Wi-Fi\\" dhcp"#);

        let p: IpAddr = "2606:4700:4700:0000:0000:0000:0000:1111".parse().unwrap();
        let s: IpAddr = "2606:4700:4700::1001".parse().unwrap();
        let static_params = build_elevated_dns_params("Ethernet", "static", Some((p, Some(s))));
        assert_eq!(
            static_params,
            "--apply-dns \"Ethernet\" static 2606:4700:4700::1111 2606:4700:4700::1001"
        );
    }
}
