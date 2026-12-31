//! Native Windows auto-updater engine: Inno Setup vs. Portable install detection,
//! GitHub Releases check + streaming SHA-256 download verification, TOCTOU file re-verification,
//! and zero-shell `CreateProcessW` installer/portable handoff.

use std::ffi::OsString;
use std::fs;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context as _, Result, bail};
use sha2::{Digest as _, Sha256};
use slate_core::{
    GITHUB_RELEASES_LATEST_URL, GITHUB_RELEASES_LIST_URL, InstallKind, ReleaseCandidate, SemVer,
    UPDATE_MAX_API_JSON_BYTES, UPDATE_MAX_CHECKSUMS_BYTES, UPDATE_MAX_DOWNLOAD_BYTES,
    UpdateChannel, is_allowed_download_url, parse_sha256_for_asset, select_prerelease_candidate,
    select_stable_release,
};
use windows::Win32::System::Registry::HKEY_CURRENT_USER;
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, CreateProcessW, PROCESS_INFORMATION, STARTUPINFOW,
};
use windows::core::{HSTRING, PCWSTR, PWSTR};

use crate::OwnedHandle;
use crate::http::{http_download_file_sha256, http_get_text_with_headers};
use crate::scanners::read_reg_string;

/// HKCU uninstall subkey written by `installer/slatehud.iss` (`AppId={{8E3C6B41-...}}`).
pub const INNO_UNINSTALL_SUBKEY: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Uninstall\{8E3C6B41-4F2A-4D7E-9B83-5A1F9E2C7D04}_is1";

const GITHUB_API_TIMEOUT_MS: i32 = 15_000;
const DOWNLOAD_STALL_TIMEOUT_MS: i32 = 30_000;
const HASH_READ_CHUNK_BYTES: usize = 65_536;

/// Verified downloaded release asset staged on disk inside `Cache\Updates`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedUpdate {
    pub version: SemVer,
    pub asset_name: String,
    pub staged_path: PathBuf,
    pub sha256: String,
    pub is_installer: bool,
}

fn strip_extended_prefix(raw: &str) -> String {
    let trimmed = raw.trim().trim_matches('"').trim();
    let slashes = trimmed.replace('/', "\\");
    if slashes.len() >= 8 && slashes[..8].eq_ignore_ascii_case(r"\\?\UNC\") {
        format!(r"\\{}", &slashes[8..])
    } else if let Some(rest) = slashes.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        slashes
    }
}

fn normalize_dir_for_compare(raw: &str) -> String {
    let mut clean = strip_extended_prefix(raw);
    while clean.len() > 3 && clean.ends_with('\\') {
        clean.pop();
    }
    clean.to_lowercase()
}

/// Pure classifier comparing `current_exe.parent()` against Inno Setup's `InstallLocation`.
///
/// Only an exact normalized directory match classifies as `InstallKind::Installed`; any mismatch
/// (including portable copies or `deploy.ps1` runs on a machine that also has Inno installed)
/// classifies as `InstallKind::Portable`.
pub fn match_install_location(
    current_exe: &Path,
    reg_install_location: Option<&str>,
) -> InstallKind {
    if let Some(raw_reg) = reg_install_location {
        let reg_norm = normalize_dir_for_compare(raw_reg);
        if !reg_norm.is_empty()
            && let Some(parent) = current_exe.parent()
        {
            let parent_raw = parent.to_string_lossy();
            let parent_norm = normalize_dir_for_compare(&parent_raw);
            if !parent_norm.is_empty() && parent_norm == reg_norm {
                let mut clean_dir = strip_extended_prefix(&parent_raw);
                while clean_dir.len() > 3 && clean_dir.ends_with('\\') {
                    clean_dir.pop();
                }
                return InstallKind::Installed {
                    install_dir: PathBuf::from(clean_dir),
                };
            }
        }
    }
    InstallKind::Portable {
        exe_path: current_exe.to_path_buf(),
    }
}

/// Detects whether the currently running binary is an Inno Setup installation or portable build
/// by comparing `std::env::current_exe()` against HKCU Inno `InstallLocation`.
pub fn detect_install_kind() -> InstallKind {
    let current_exe = std::env::current_exe().unwrap_or_default();
    let reg_loc = read_reg_string(
        HKEY_CURRENT_USER,
        INNO_UNINSTALL_SUBKEY,
        Some("InstallLocation"),
    );
    match_install_location(&current_exe, reg_loc.as_deref())
}

/// Queries GitHub Releases API for a newer verified candidate matching `channel` and `kind`.
pub fn fetch_latest_release(
    channel: UpdateChannel,
    current_ver: &SemVer,
    kind: &InstallKind,
    cancel: &AtomicBool,
) -> Result<Option<ReleaseCandidate>> {
    let url = match channel {
        UpdateChannel::Stable => GITHUB_RELEASES_LATEST_URL,
        UpdateChannel::PreRelease => GITHUB_RELEASES_LIST_URL,
    };
    let headers = [
        ("Accept", "application/vnd.github+json"),
        ("X-GitHub-Api-Version", "2022-11-28"),
    ];
    let json = http_get_text_with_headers(
        url,
        &headers,
        GITHUB_API_TIMEOUT_MS,
        UPDATE_MAX_API_JSON_BYTES,
        cancel,
    )?;
    match channel {
        UpdateChannel::Stable => select_stable_release(&json, current_ver, kind),
        UpdateChannel::PreRelease => select_prerelease_candidate(&json, current_ver, kind),
    }
}

fn is_safe_single_filename(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains(['/', '\\', ':', '\0'])
        && !name.contains("..")
}

/// Downloads `SHA256SUMS.txt` and the candidate's binary/installer to `updates_dir`, verifies
/// the streaming SHA-256 hash against `SHA256SUMS.txt`, atomically promotes `.part` on match,
/// deletes `.part` on mismatch/cancel, and prunes older unrelated files in `updates_dir`.
pub fn download_and_verify_release<F>(
    candidate: &ReleaseCandidate,
    updates_dir: &Path,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<StagedUpdate>
where
    F: FnMut(u64, Option<u64>),
{
    if cancel.load(Ordering::Acquire) {
        bail!("update download cancelled");
    }
    if !is_allowed_download_url(&candidate.asset_url) {
        bail!("refusing untrusted release asset URL");
    }
    if !is_allowed_download_url(&candidate.checksums_url) {
        bail!("refusing untrusted SHA256SUMS.txt URL");
    }
    if !is_safe_single_filename(&candidate.asset_name) {
        bail!("unsafe release asset filename '{}'", candidate.asset_name);
    }

    fs::create_dir_all(updates_dir)
        .with_context(|| format!("creating updates directory {}", updates_dir.display()))?;

    let sums_text = http_get_text_with_headers(
        &candidate.checksums_url,
        &[],
        GITHUB_API_TIMEOUT_MS,
        UPDATE_MAX_CHECKSUMS_BYTES,
        cancel,
    )
    .context("downloading SHA256SUMS.txt")?;

    let expected_sha256 = parse_sha256_for_asset(&sums_text, &candidate.asset_name)
        .with_context(|| {
            format!(
                "SHA256SUMS.txt does not contain a valid checksum for '{}'",
                candidate.asset_name
            )
        })?;

    let final_path = updates_dir.join(&candidate.asset_name);

    // Reuse an already-staged file if its SHA-256 still matches the published checksum.
    if final_path.is_file() && verify_file_sha256(&final_path, &expected_sha256).unwrap_or(false) {
        let size = fs::metadata(&final_path).map(|m| m.len()).unwrap_or(0);
        on_progress(size, Some(size));
        prune_unrelated_updates(updates_dir, &candidate.asset_name);
        return Ok(StagedUpdate {
            version: candidate.version.clone(),
            asset_name: candidate.asset_name.clone(),
            staged_path: final_path,
            sha256: expected_sha256,
            is_installer: candidate.is_installer,
        });
    }

    let part_path = updates_dir.join(format!("{}.part", candidate.asset_name));
    let computed_sha256 = http_download_file_sha256(
        &candidate.asset_url,
        &part_path,
        DOWNLOAD_STALL_TIMEOUT_MS,
        UPDATE_MAX_DOWNLOAD_BYTES,
        cancel,
        on_progress,
    )?;

    if !computed_sha256.eq_ignore_ascii_case(&expected_sha256) {
        let _ = fs::remove_file(&part_path);
        bail!(
            "SHA-256 verification failed for '{}' (expected {}, got {})",
            candidate.asset_name,
            expected_sha256,
            computed_sha256
        );
    }

    if let Err(err) = fs::rename(&part_path, &final_path) {
        let _ = fs::remove_file(&part_path);
        return Err(err).with_context(|| {
            format!(
                "promoting verified update {} -> {}",
                part_path.display(),
                final_path.display()
            )
        });
    }

    prune_unrelated_updates(updates_dir, &candidate.asset_name);

    Ok(StagedUpdate {
        version: candidate.version.clone(),
        asset_name: candidate.asset_name.clone(),
        staged_path: final_path,
        sha256: expected_sha256,
        is_installer: candidate.is_installer,
    })
}

fn prune_unrelated_updates(updates_dir: &Path, keep_name: &str) {
    let Ok(rd) = fs::read_dir(updates_dir) else {
        return;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = entry.file_name();
        if !name.to_string_lossy().eq_ignore_ascii_case(keep_name) {
            let _ = fs::remove_file(&path);
        }
    }
}

/// Computes the streaming SHA-256 digest of `path` and checks it against `expected_hex`
/// (case-insensitive 64-char hex). Used as a TOCTOU guard right before install or swap.
pub fn verify_file_sha256(path: &Path, expected_hex: &str) -> Result<bool> {
    let expected = expected_hex.trim();
    if expected.len() != 64 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(false);
    }
    let mut file =
        fs::File::open(path).with_context(|| format!("opening {} for SHA-256", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; HASH_READ_CHUNK_BYTES];
    loop {
        let n = file
            .read(&mut buf)
            .with_context(|| format!("reading {} for SHA-256", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let actual = hex::encode(hasher.finalize());
    Ok(actual.eq_ignore_ascii_case(expected))
}

fn append_exe_suffix(exe_path: &Path, suffix: &str) -> PathBuf {
    let mut raw: OsString = exe_path.as_os_str().to_os_string();
    raw.push(suffix);
    PathBuf::from(raw)
}

/// Best-effort startup cleanup removing `<current_exe>.old` left by a prior portable self-swap.
pub fn cleanup_stale_portable_old(current_exe: &Path) {
    let old_path = append_exe_suffix(current_exe, ".old");
    if let Err(err) = fs::remove_file(&old_path)
        && err.kind() != io::ErrorKind::NotFound
    {
        // Ignore transient lock or permission errors on startup cleanup.
    }
}

fn copy_file_synced(src: &Path, dst: &Path) -> Result<()> {
    let mut reader =
        fs::File::open(src).with_context(|| format!("opening staged file {}", src.display()))?;
    let mut writer = fs::File::create(dst)
        .with_context(|| format!("creating target staging file {}", dst.display()))?;
    let copy_res = (|| -> Result<()> {
        io::copy(&mut reader, &mut writer)
            .with_context(|| format!("copying {} -> {}", src.display(), dst.display()))?;
        writer
            .sync_all()
            .with_context(|| format!("syncing {}", dst.display()))?;
        Ok(())
    })();
    drop(writer);
    if let Err(err) = copy_res {
        let _ = fs::remove_file(dst);
        return Err(err);
    }
    Ok(())
}

fn swap_portable_with_rename<F>(
    current_exe: &Path,
    new_path: &Path,
    old_path: &Path,
    mut do_rename: F,
) -> Result<()>
where
    F: FnMut(&Path, &Path) -> io::Result<()>,
{
    let _ = fs::remove_file(old_path);
    if let Err(err) = do_rename(current_exe, old_path) {
        let _ = fs::remove_file(new_path);
        return Err(err).with_context(|| {
            format!(
                "moving current executable {} -> {}",
                current_exe.display(),
                old_path.display()
            )
        });
    }
    if let Err(err) = do_rename(new_path, current_exe) {
        // Roll back step 1 so `current_exe` is never left missing.
        let _ = fs::rename(old_path, current_exe);
        let _ = fs::remove_file(new_path);
        return Err(err).with_context(|| {
            format!(
                "promoting staged executable {} -> {} (rolled back)",
                new_path.display(),
                current_exe.display()
            )
        });
    }
    Ok(())
}

/// Applies a verified portable executable update in-place without spawning a shell:
/// 1. Re-verifies `staged_exe` against `expected_sha256` (fail closed).
/// 2. Copies `staged_exe` -> `<current_exe>.new` (handles cross-drive `C:` -> `D:` and checks writability).
/// 3. Same-volume swap: `<current_exe>` -> `<current_exe>.old`, then `<current_exe>.new` -> `<current_exe>`
///    (with automatic rollback if step 2 fails).
/// 4. When `relaunch == true`, launches the new `current_exe` directly via `CreateProcessW`.
pub fn apply_portable_update(
    current_exe: &Path,
    staged_exe: &Path,
    expected_sha256: &str,
    relaunch: bool,
) -> Result<()> {
    if !verify_file_sha256(staged_exe, expected_sha256)? {
        bail!(
            "staged portable executable '{}' failed SHA-256 verification",
            staged_exe.display()
        );
    }

    let Some(parent) = current_exe.parent().filter(|p| !p.as_os_str().is_empty()) else {
        bail!(
            "current executable path has no parent directory: {}",
            current_exe.display()
        );
    };
    if !parent.is_dir() {
        bail!("executable directory does not exist: {}", parent.display());
    }

    let new_path = append_exe_suffix(current_exe, ".new");
    let old_path = append_exe_suffix(current_exe, ".old");
    let _ = fs::remove_file(&new_path);

    copy_file_synced(staged_exe, &new_path)?;
    swap_portable_with_rename(current_exe, &new_path, &old_path, |src, dst| {
        fs::rename(src, dst)
    })?;

    if relaunch {
        spawn_detached_process(current_exe, &[])?;
    }
    Ok(())
}

/// Re-verifies `staged_installer` against `expected_sha256` (fail closed) and launches the
/// Inno Setup installer directly via `CreateProcessW` with `/VERYSILENT /SUPPRESSMSGBOXES /NORESTART`
/// (plus `/RELAUNCH` when `relaunch == true`).
pub fn launch_verified_installer(
    staged_installer: &Path,
    expected_sha256: &str,
    relaunch: bool,
) -> Result<()> {
    if !verify_file_sha256(staged_installer, expected_sha256)? {
        bail!(
            "staged installer '{}' failed SHA-256 verification",
            staged_installer.display()
        );
    }

    let mut args = vec!["/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART"];
    if relaunch {
        args.push("/RELAUNCH");
    }
    spawn_detached_process(staged_installer, &args)
}

fn build_command_line(exe_path: &Path, args: &[&str]) -> String {
    let exe_str = exe_path.to_string_lossy();
    let mut cmd = format!("\"{exe_str}\"");
    for arg in args {
        cmd.push(' ');
        cmd.push_str(arg);
    }
    cmd
}

/// Spawns `exe_path` directly via `CreateProcessW` with zero shell involvement and RAII handle cleanup.
fn spawn_detached_process(exe_path: &Path, args: &[&str]) -> Result<()> {
    let app_w = HSTRING::from(exe_path.as_os_str());
    let mut cmd_w: Vec<u16> = build_command_line(exe_path, args)
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let cwd_w = exe_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| HSTRING::from(p.as_os_str()));
    let cwd_ptr = cwd_w
        .as_ref()
        .map_or(PCWSTR::null(), |h| PCWSTR(h.as_ptr()));

    let startup = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut proc_info = PROCESS_INFORMATION::default();

    // SAFETY: `app_w`, `cmd_w` (writable NUL-terminated UTF-16), and `cwd_w` outlive `CreateProcessW`.
    // Returned process and thread handles are immediately owned by RAII `OwnedHandle` guards.
    unsafe {
        CreateProcessW(
            PCWSTR(app_w.as_ptr()),
            Some(PWSTR(cmd_w.as_mut_ptr())),
            None,
            None,
            false,
            CREATE_NO_WINDOW,
            None,
            cwd_ptr,
            &startup,
            &mut proc_info,
        )
        .with_context(|| format!("CreateProcessW failed for {}", exe_path.display()))?;
    }

    let _proc_handle = OwnedHandle(proc_info.hProcess);
    let _thread_handle = OwnedHandle(proc_info.hThread);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    fn unique_temp_dir(prefix: &str) -> PathBuf {
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "slatehud_{prefix}_{}_{}",
            std::process::id(),
            seq
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn match_install_location_handles_exact_case_slash_prefix_portable_and_missing() {
        let exe = Path::new(r"C:\Users\Alice\AppData\Local\Programs\SlateHUD\SlateHUD.exe");

        // Exact match (with trailing backslash as Inno Setup commonly writes).
        assert_eq!(
            match_install_location(
                exe,
                Some(r"C:\Users\Alice\AppData\Local\Programs\SlateHUD\")
            ),
            InstallKind::Installed {
                install_dir: PathBuf::from(r"C:\Users\Alice\AppData\Local\Programs\SlateHUD"),
            }
        );

        // Case difference, forward slashes, and quoted registry value.
        assert_eq!(
            match_install_location(
                exe,
                Some(r#"  "c:/users/alice/appdata/local/programs/slatehud///"  "#)
            ),
            InstallKind::Installed {
                install_dir: PathBuf::from(r"C:\Users\Alice\AppData\Local\Programs\SlateHUD"),
            }
        );

        // Extended-length `\\?\` prefix on either side normalizes cleanly.
        let prefixed_exe =
            Path::new(r"\\?\C:\Users\Alice\AppData\Local\Programs\SlateHUD\SlateHUD.exe");
        assert_eq!(
            match_install_location(
                prefixed_exe,
                Some(r"C:\Users\Alice\AppData\Local\Programs\SlateHUD")
            ),
            InstallKind::Installed {
                install_dir: PathBuf::from(r"C:\Users\Alice\AppData\Local\Programs\SlateHUD"),
            }
        );

        // Portable copy or `deploy.ps1` binary running on a machine that also has Inno installed.
        let portable_exe = Path::new(r"D:\Tools\SlateHUD\SlateHUD.exe");
        assert_eq!(
            match_install_location(
                portable_exe,
                Some(r"C:\Users\Alice\AppData\Local\Programs\SlateHUD\")
            ),
            InstallKind::Portable {
                exe_path: portable_exe.to_path_buf(),
            }
        );
        let deploy_exe = Path::new(r"C:\Users\Alice\AppData\Local\SlateHUD\SlateHUD.exe");
        assert_eq!(
            match_install_location(
                deploy_exe,
                Some(r"C:\Users\Alice\AppData\Local\Programs\SlateHUD\")
            ),
            InstallKind::Portable {
                exe_path: deploy_exe.to_path_buf(),
            }
        );

        // Missing or blank registry key -> Portable.
        assert_eq!(
            match_install_location(exe, None),
            InstallKind::Portable {
                exe_path: exe.to_path_buf(),
            }
        );
        assert_eq!(
            match_install_location(exe, Some("   ")),
            InstallKind::Portable {
                exe_path: exe.to_path_buf(),
            }
        );
    }

    #[test]
    fn verify_file_sha256_passes_on_match_and_fails_on_mismatch_or_malformed() {
        let dir = unique_temp_dir("sha256_verify");
        let file = dir.join("payload.bin");
        let data = b"SlateHUD verified release payload v1.6.0";
        fs::write(&file, data).unwrap();

        let expected = hex::encode(Sha256::digest(data));
        assert!(verify_file_sha256(&file, &expected).unwrap());
        assert!(verify_file_sha256(&file, &expected.to_ascii_uppercase()).unwrap());

        // Single bit flip in expected hash fails cleanly.
        let wrong = format!(
            "{}{}",
            if expected.starts_with('0') { '1' } else { '0' },
            &expected[1..]
        );
        assert!(!verify_file_sha256(&file, &wrong).unwrap());

        // Malformed hex returns Ok(false) without panicking.
        assert!(!verify_file_sha256(&file, "short").unwrap());
        assert!(!verify_file_sha256(&file, &"z".repeat(64)).unwrap());

        // Missing file returns Err.
        assert!(verify_file_sha256(&dir.join("missing.bin"), &expected).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn portable_update_swap_mismatch_rollback_and_old_cleanup() {
        let dir = unique_temp_dir("portable_swap");
        let app_dir = dir.join("App");
        let stage_dir = dir.join("Stage");
        fs::create_dir_all(&app_dir).unwrap();
        fs::create_dir_all(&stage_dir).unwrap();

        let current_exe = app_dir.join("SlateHUD.exe");
        let staged_exe = stage_dir.join("SlateHUD.exe");
        let old_exe = app_dir.join("SlateHUD.exe.old");
        let new_exe = app_dir.join("SlateHUD.exe.new");

        let v1_bytes = b"SLATEHUD_BINARY_V1_5_1";
        let v2_bytes = b"SLATEHUD_BINARY_V1_6_0_UPDATED";
        fs::write(&current_exe, v1_bytes).unwrap();
        fs::write(&staged_exe, v2_bytes).unwrap();

        let v2_sha = hex::encode(Sha256::digest(v2_bytes));
        let bad_sha = "0".repeat(64);

        // 1. Wrong SHA-256 fails closed without touching current_exe or creating .new/.old.
        assert!(apply_portable_update(&current_exe, &staged_exe, &bad_sha, false).is_err());
        assert_eq!(fs::read(&current_exe).unwrap(), v1_bytes);
        assert!(!new_exe.exists());
        assert!(!old_exe.exists());

        // 2. Simulated failure on step 2 rename rolls back `<exe>.old -> <exe>` and cleans `.new`.
        copy_file_synced(&staged_exe, &new_exe).unwrap();
        let mut step = 0u8;
        let rollback_err = swap_portable_with_rename(&current_exe, &new_exe, &old_exe, |src, dst| {
            step += 1;
            if step == 1 {
                fs::rename(src, dst)
            } else {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "simulated step-2 rename failure",
                ))
            }
        });
        assert!(rollback_err.is_err());
        assert_eq!(fs::read(&current_exe).unwrap(), v1_bytes);
        assert!(!old_exe.exists(), "rollback must restore .old back to current_exe");
        assert!(!new_exe.exists(), "rollback must remove staged .new file");

        // 3. Successful portable swap promotes v2 -> current_exe, leaves v1 in .old, no .new.
        apply_portable_update(&current_exe, &staged_exe, &v2_sha, false).unwrap();
        assert_eq!(fs::read(&current_exe).unwrap(), v2_bytes);
        assert_eq!(fs::read(&old_exe).unwrap(), v1_bytes);
        assert!(!new_exe.exists());

        // 4. Startup cleanup removes `<exe>.old` and is idempotent when already absent.
        cleanup_stale_portable_old(&current_exe);
        assert!(!old_exe.exists());
        cleanup_stale_portable_old(&current_exe);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn launch_verified_installer_fails_closed_on_hash_mismatch() {
        let dir = unique_temp_dir("installer_hash");
        let fake_setup = dir.join("SlateHUD-Setup-1.6.0-x64.exe");
        fs::write(&fake_setup, b"not-a-real-installer").unwrap();

        let wrong_sha = "f".repeat(64);
        let err = launch_verified_installer(&fake_setup, &wrong_sha, true).unwrap_err();
        assert!(
            err.to_string().contains("SHA-256 verification"),
            "unexpected err: {err:#}"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
