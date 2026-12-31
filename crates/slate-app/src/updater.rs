//! Auto-updater UI state controller, on-demand background worker, startup/channel cache
//! reconciliation, and quit-time handoff policy.
//!
//! - Zero `unsafe` code (`#![forbid(unsafe_code)]` crate).
//! - Zero idle threads or permanent polling timers: workers spawn strictly on-demand
//!   (once after the 15 s one-shot startup delay if due, or on explicit Settings button clicks)
//!   and exit as soon as the check/download completes or cancels.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow};
use crossbeam_channel::{SendTimeoutError, Sender};
use slate_core::{
    InstallKind, ReleaseCandidate, SemVer, UpdateCacheState, UpdateChannel, clean_release_notes,
    is_allowed_download_url, is_newer, load_update_cache, save_update_cache,
    serialize_update_cache_json, should_auto_check,
};
use slate_win32::{
    RateLimitError, StagedUpdate, apply_portable_update, download_and_verify_release,
    fetch_latest_release, launch_verified_installer,
};

/// Returns the running application's `SemVer` parsed from `CARGO_PKG_VERSION`.
pub fn current_app_version() -> SemVer {
    SemVer::parse(env!("CARGO_PKG_VERSION")).expect("CARGO_PKG_VERSION must be valid SemVer")
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Identifies what initiated application shutdown so quit-time auto-update handoff runs
/// only on explicit user actions (never on external `--quit` / installer / `WM_CLOSE` IPC).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QuitTrigger {
    #[default]
    Other,
    /// User clicked `Quit` in the system tray menu.
    UserTrayQuit,
    /// External shutdown (`SlateHUD.Quit` IPC or `WM_CLOSE`).
    ExternalQuit,
}

/// Pending installer or portable-swap handoff executed during `cx.on_app_quit` after
/// explicit tray teardown and `SingleInstanceGuard` drop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateHandoff {
    pub staged: StagedUpdate,
    pub relaunch: bool,
}

/// Live UI phase displayed in Settings → App & Startup → Updates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdaterPhase {
    Idle,
    Checking,
    Available(ReleaseCandidate),
    Downloading {
        version: SemVer,
        downloaded: u64,
        total: Option<u64>,
    },
    Ready(StagedUpdate),
    Error(String),
}

/// Background updater events multiplexed into `slate-event-bridge` → `ShellEvent::Updater`.
#[derive(Debug, Clone)]
pub enum UpdaterEvent {
    CheckStarted,
    UpToDate {
        checked_at_unix: i64,
    },
    Available {
        candidate: Box<ReleaseCandidate>,
        checked_at_unix: i64,
    },
    DownloadProgress {
        version: SemVer,
        downloaded: u64,
        total: Option<u64>,
    },
    Ready {
        staged: StagedUpdate,
        release_notes: String,
        release_url: String,
        checked_at_unix: i64,
    },
    Failed {
        message: String,
        checked_at_unix: Option<i64>,
    },
    Canceled,
}

/// Cleaned release-notes payload rendered by the expandable accordion in Settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseNotesSummary {
    pub version: String,
    pub lines: Vec<String>,
    pub github_url: Option<String>,
}

/// Validates that a browser release link uses strict `https://github.com/...` with no
/// whitespace, control characters, credentials, or custom port.
pub fn is_allowed_github_release_url(url: &str) -> bool {
    let trimmed = url.trim();
    is_allowed_download_url(trimmed)
        && trimmed
            .get(..19)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://github.com/"))
}

fn clear_staged_fields(cache: &mut UpdateCacheState) {
    cache.staged_version = None;
    cache.staged_asset_name = None;
    cache.staged_path = None;
    cache.staged_sha256 = None;
    cache.staged_is_installer = false;
}

fn is_valid_sha256_hex(hex_str: &str) -> bool {
    hex_str.len() == 64 && hex_str.bytes().all(|b| b.is_ascii_hexdigit())
}

fn clear_prerelease_metadata_if_needed(
    cache: &mut UpdateCacheState,
    current_version: &SemVer,
    channel: UpdateChannel,
) -> bool {
    if channel != UpdateChannel::Stable {
        return false;
    }
    let is_unoffered_prerelease = cache
        .latest_version
        .as_deref()
        .and_then(|s| SemVer::parse(s).ok())
        .is_some_and(|v| v.is_prerelease() && v != *current_version);
    if is_unoffered_prerelease {
        cache.latest_version = None;
        cache.release_notes = None;
        cache.release_url = None;
        true
    } else {
        false
    }
}

/// Pure startup cache reconciliation:
/// - Prunes stale staged metadata if `staged_version <= current_version`, if the staged file
///   no longer exists on disk, if `channel == Stable && staged_version.is_prerelease()`, if the
///   install kind disagrees, or if required metadata is malformed.
/// - Best-effort removes the stale staged file on disk when `staged_version <= current_version`.
/// - Restores `UpdaterPhase::Ready(...)` immediately when a valid newer staged asset is present.
///
/// Returns `(initial_phase, cache_dirty)`.
pub fn reconcile_startup_cache(
    cache: &mut UpdateCacheState,
    current_version: &SemVer,
    install_kind: &InstallKind,
    channel: UpdateChannel,
) -> (UpdaterPhase, bool) {
    let mut dirty = false;

    if let Some(ver_str) = cache.staged_version.clone() {
        match SemVer::parse(&ver_str) {
            Ok(staged_ver) => {
                let already_installed = !is_newer(&staged_ver, current_version);
                let channel_mismatch =
                    channel == UpdateChannel::Stable && staged_ver.is_prerelease();
                let kind_mismatch = cache.staged_is_installer != install_kind.is_installer();
                let valid_fields = if already_installed || channel_mismatch || kind_mismatch {
                    None
                } else {
                    match (
                        cache
                            .staged_asset_name
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty()),
                        cache
                            .staged_sha256
                            .as_deref()
                            .map(str::trim)
                            .filter(|h| is_valid_sha256_hex(h)),
                        cache.staged_path.as_ref().filter(|p| p.is_file()),
                    ) {
                        (Some(asset_name), Some(sha256), Some(staged_path)) => Some((
                            asset_name.to_string(),
                            sha256.to_ascii_lowercase(),
                            staged_path.clone(),
                        )),
                        _ => None,
                    }
                };

                if let Some((asset_name, sha256, staged_path)) = valid_fields {
                    let staged = StagedUpdate {
                        version: staged_ver,
                        asset_name,
                        staged_path,
                        sha256,
                        is_installer: cache.staged_is_installer,
                    };
                    return (UpdaterPhase::Ready(staged), dirty);
                }

                if already_installed
                    && let Some(ref stale_path) = cache.staged_path
                {
                    let _ = fs::remove_file(stale_path);
                }
                clear_staged_fields(cache);
                dirty = true;
            }
            Err(_) => {
                clear_staged_fields(cache);
                dirty = true;
            }
        }
    } else if cache.staged_asset_name.is_some()
        || cache.staged_path.is_some()
        || cache.staged_sha256.is_some()
        || cache.staged_is_installer
    {
        clear_staged_fields(cache);
        dirty = true;
    }

    if clear_prerelease_metadata_if_needed(cache, current_version, channel) {
        dirty = true;
    }

    (UpdaterPhase::Idle, dirty)
}

/// Pure quit-time handoff policy evaluated inside `cx.on_app_quit`:
/// 1. Explicit `Restart to update` (`pending_handoff`) → `Some(relaunch = true)`.
/// 2. User-initiated Tray `Quit` (`QuitTrigger::UserTrayQuit`) + `auto_update_enabled`
///    + `UpdaterPhase::Ready(staged)` (matching channel safety) → `Some(relaunch = false)`.
/// 3. Any other shutdown (including `ExternalQuit` from `SlateHUD.Quit` IPC / `WM_CLOSE`,
///    or `auto_update_enabled == false`) → `None`.
pub fn resolve_quit_handoff(
    pending_handoff: Option<&UpdateHandoff>,
    phase: &UpdaterPhase,
    quit_trigger: QuitTrigger,
    auto_update_enabled: bool,
    channel: UpdateChannel,
) -> Option<UpdateHandoff> {
    if let Some(handoff) = pending_handoff {
        return Some(handoff.clone());
    }
    if quit_trigger == QuitTrigger::UserTrayQuit
        && auto_update_enabled
        && let UpdaterPhase::Ready(staged) = phase
        && !(channel == UpdateChannel::Stable && staged.version.is_prerelease())
    {
        return Some(UpdateHandoff {
            staged: staged.clone(),
            relaunch: false,
        });
    }
    None
}

/// Formats the user-facing status sentence shown in Settings → App & Startup → Updates.
pub fn format_updater_status(
    phase: &UpdaterPhase,
    current_version: &SemVer,
    auto_update_enabled: bool,
) -> String {
    match phase {
        UpdaterPhase::Idle => format!("You're on the latest version (v{current_version})."),
        UpdaterPhase::Checking => "Checking for updates...".to_string(),
        UpdaterPhase::Available(c) => format!("v{} is available.", c.version),
        UpdaterPhase::Downloading {
            version,
            downloaded,
            total,
        } => match total {
            Some(t) if *t > 0 => {
                let pct = (downloaded.saturating_mul(100) / *t).min(100);
                format!("Downloading v{version} ({pct}%)...")
            }
            _ => {
                let mb = *downloaded as f64 / (1024.0 * 1024.0);
                format!("Downloading v{version} ({mb:.1} MB)...")
            }
        },
        UpdaterPhase::Ready(s) => {
            if auto_update_enabled {
                format!("v{} ready \u{2014} installs on close", s.version)
            } else {
                format!("v{} ready to install", s.version)
            }
        }
        UpdaterPhase::Error(msg) => msg.clone(),
    }
}

/// Converts raw WinHTTP / verification errors into concise, readable Settings messages.
pub fn format_updater_error(err: &anyhow::Error) -> String {
    if let Some(rate_limit) = err.downcast_ref::<RateLimitError>() {
        return rate_limit.to_string();
    }
    let full = format!("{err:#}");
    let lower = full.to_ascii_lowercase();
    if lower.contains("sha-256 verification failed") || lower.contains("sha256sums") {
        return "Update verification failed (checksum mismatch).".to_string();
    }
    if lower.contains("timed out") || lower.contains("timeout") {
        return "Update request timed out. Please try again later.".to_string();
    }
    if lower.contains("winhttpsendrequest")
        || lower.contains("winhttpreceiveresponse")
        || lower.contains("winhttpconnect")
        || lower.contains("12007")
        || lower.contains("12029")
        || lower.contains("12002")
    {
        return "Could not reach GitHub. Check your internet connection.".to_string();
    }
    if lower.contains("cancelled") || lower.contains("canceled") {
        return "Update canceled.".to_string();
    }
    let first_line = full.lines().next().unwrap_or("Update failed.").trim();
    if first_line.len() > 140 {
        let truncated: String = first_line.chars().take(137).collect();
        format!("{truncated}...")
    } else if first_line.is_empty() {
        "Update check failed.".to_string()
    } else {
        first_line.to_string()
    }
}

/// Executes the verified installer or portable swap handoff during `cx.on_app_quit`
/// after tray teardown and `SingleInstanceGuard` drop.
pub fn execute_update_handoff(
    handoff: &UpdateHandoff,
    current_exe: Option<&Path>,
) -> Result<()> {
    if handoff.staged.is_installer {
        launch_verified_installer(
            &handoff.staged.staged_path,
            &handoff.staged.sha256,
            handoff.relaunch,
        )
    } else {
        let exe = current_exe.ok_or_else(|| anyhow!("unable to resolve current executable path"))?;
        apply_portable_update(
            exe,
            &handoff.staged.staged_path,
            &handoff.staged.sha256,
            handoff.relaunch,
        )
    }
}

struct UpdaterWorkerGuard {
    tx: Option<Sender<UpdaterEvent>>,
    cancel: Arc<AtomicBool>,
}

impl UpdaterWorkerGuard {
    fn finish(&mut self, mut event: UpdaterEvent) {
        if let Some(tx) = self.tx.take() {
            if self.cancel.load(Ordering::Acquire) {
                let _ = tx.try_send(event);
                return;
            }
            loop {
                match tx.send_timeout(event, Duration::from_millis(50)) {
                    Ok(()) => break,
                    Err(SendTimeoutError::Timeout(ev)) => {
                        if self.cancel.load(Ordering::Acquire) {
                            let _ = tx.try_send(ev);
                            break;
                        }
                        event = ev;
                    }
                    Err(SendTimeoutError::Disconnected(_)) => break,
                }
            }
        }
    }
}

impl Drop for UpdaterWorkerGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let ev = if self.cancel.load(Ordering::Acquire) {
                UpdaterEvent::Canceled
            } else {
                UpdaterEvent::Failed {
                    message: "Update worker terminated unexpectedly.".to_string(),
                    checked_at_unix: None,
                }
            };
            let _ = tx.try_send(ev);
        }
    }
}

/// UI-thread auto-updater controller owned by `AppState`.
pub struct UpdaterState {
    pub install_kind: InstallKind,
    pub current_version: SemVer,
    pub cache: UpdateCacheState,
    pub cache_path: PathBuf,
    pub updates_dir: PathBuf,
    pub phase: UpdaterPhase,
    pub pending_handoff: Option<UpdateHandoff>,
    quit_trigger: QuitTrigger,
    in_flight: bool,
    cancel: Arc<AtomicBool>,
    worker_handle: Option<JoinHandle<()>>,
    event_tx: Sender<UpdaterEvent>,
    canceled_fallback: Option<ReleaseCandidate>,
}

impl UpdaterState {
    /// Loads `cache_path`, reconciles stale/mismatched staged state (persisting once if pruned),
    /// and initializes `UpdaterState` with zero network I/O and zero background threads.
    pub fn load_and_reconcile(
        install_kind: InstallKind,
        current_version: SemVer,
        cache_path: PathBuf,
        updates_dir: PathBuf,
        channel: UpdateChannel,
        event_tx: Sender<UpdaterEvent>,
    ) -> Self {
        let mut cache = load_update_cache(&cache_path);
        let (phase, dirty) =
            reconcile_startup_cache(&mut cache, &current_version, &install_kind, channel);
        if dirty && let Err(err) = save_update_cache(&cache_path, &cache) {
            eprintln!(
                "[updater] failed to save reconciled cache {}: {err:#}",
                cache_path.display()
            );
        }
        Self {
            install_kind,
            current_version,
            cache,
            cache_path,
            updates_dir,
            phase,
            pending_handoff: None,
            quit_trigger: QuitTrigger::Other,
            in_flight: false,
            cancel: Arc::new(AtomicBool::new(false)),
            worker_handle: None,
            event_tx,
            canceled_fallback: None,
        }
    }

    pub fn install_kind_label(&self) -> &'static str {
        if self.install_kind.is_installer() {
            "Installed"
        } else {
            "Portable"
        }
    }

    pub fn set_quit_trigger(&mut self, trigger: QuitTrigger) {
        self.quit_trigger = trigger;
    }

    /// Returns `true` when the one-shot 15 s startup task should run an automatic check+download.
    pub fn should_run_startup_auto_check(&self, now_unix: i64, auto_update_enabled: bool) -> bool {
        auto_update_enabled
            && !self.in_flight
            && !matches!(self.phase, UpdaterPhase::Ready(_))
            && should_auto_check(now_unix, self.cache.last_checked_unix, true)
    }

    /// Serializes `self.cache` into an `(path, Some(bytes))` batch entry suitable for
    /// off-thread `AsyncFileSaver` persistence (never calling `sync_all()` on the UI thread).
    pub fn cache_save_entry(&self) -> Option<(PathBuf, Option<Vec<u8>>)> {
        match serialize_update_cache_json(&self.cache) {
            Ok(bytes) => Some((self.cache_path.clone(), Some(bytes))),
            Err(err) => {
                eprintln!("[updater] failed to serialize update-state.json: {err:#}");
                None
            }
        }
    }

    /// Reconciles live state when `config.update_channel` changes.
    /// Switching `PreRelease` → `Stable` clears any staged/available pre-release back to `Idle`,
    /// cancels an active pre-release download/check, clears staged pre-release cache fields, and
    /// preserves stable updates untouched. Returns `true` if `self.cache` should be persisted.
    pub fn on_channel_changed(&mut self, from: UpdateChannel, to: UpdateChannel) -> bool {
        if from == to {
            return false;
        }
        let mut dirty = false;
        if from == UpdateChannel::PreRelease && to == UpdateChannel::Stable {
            match &self.phase {
                UpdaterPhase::Ready(staged) if staged.version.is_prerelease() => {
                    self.phase = UpdaterPhase::Idle;
                }
                UpdaterPhase::Available(cand) if cand.version.is_prerelease() => {
                    self.phase = UpdaterPhase::Idle;
                }
                UpdaterPhase::Downloading { version, .. } if version.is_prerelease() => {
                    self.cancel_active();
                }
                UpdaterPhase::Checking => {
                    self.cancel_active();
                }
                _ => {}
            }

            if self
                .pending_handoff
                .as_ref()
                .is_some_and(|h| h.staged.version.is_prerelease())
            {
                self.pending_handoff = None;
            }
            if self
                .canceled_fallback
                .as_ref()
                .is_some_and(|c| c.version.is_prerelease())
            {
                self.canceled_fallback = None;
            }

            let staged_is_pre = self
                .cache
                .staged_version
                .as_deref()
                .and_then(|s| SemVer::parse(s).ok())
                .is_some_and(|v| v.is_prerelease());
            if staged_is_pre {
                clear_staged_fields(&mut self.cache);
                dirty = true;
            }
            if clear_prerelease_metadata_if_needed(&mut self.cache, &self.current_version, to) {
                dirty = true;
            }
            if self.cache.channel != to {
                self.cache.channel = to;
                dirty = true;
            }
        }
        dirty
    }

    fn join_finished_worker(&mut self) {
        if let Some(handle) = self.worker_handle.take() {
            let _ = handle.join();
        }
    }

    /// Spawns an on-demand worker to query GitHub Releases (and download+verify immediately
    /// when `auto_download == true`). Returns `false` if a worker is already running.
    pub fn start_check(&mut self, channel: UpdateChannel, auto_download: bool) -> bool {
        if self.in_flight {
            return false;
        }
        self.join_finished_worker();
        self.cancel.store(false, Ordering::Release);
        self.in_flight = true;
        self.canceled_fallback = None;
        self.phase = UpdaterPhase::Checking;

        let current_version = self.current_version.clone();
        let install_kind = self.install_kind.clone();
        let updates_dir = self.updates_dir.clone();
        let cancel = Arc::clone(&self.cancel);
        let tx = self.event_tx.clone();

        match thread::Builder::new()
            .name("slate-updater".to_string())
            .spawn(move || {
                let mut guard = UpdaterWorkerGuard {
                    tx: Some(tx.clone()),
                    cancel: Arc::clone(&cancel),
                };
                let _ = tx.try_send(UpdaterEvent::CheckStarted);

                match fetch_latest_release(channel, &current_version, &install_kind, &cancel) {
                    Ok(None) => {
                        guard.finish(UpdaterEvent::UpToDate {
                            checked_at_unix: now_unix_secs(),
                        });
                    }
                    Ok(Some(candidate)) => {
                        let checked_at_unix = now_unix_secs();
                        if !auto_download {
                            guard.finish(UpdaterEvent::Available {
                                candidate: Box::new(candidate),
                                checked_at_unix,
                            });
                            return;
                        }

                        let fallback_total =
                            (candidate.asset_size > 0).then_some(candidate.asset_size);
                        let _ = tx.try_send(UpdaterEvent::DownloadProgress {
                            version: candidate.version.clone(),
                            downloaded: 0,
                            total: fallback_total,
                        });
                        let ver = candidate.version.clone();
                        let tx_prog = tx.clone();
                        match download_and_verify_release(
                            &candidate,
                            &updates_dir,
                            &cancel,
                            move |downloaded, total| {
                                let _ = tx_prog.try_send(UpdaterEvent::DownloadProgress {
                                    version: ver.clone(),
                                    downloaded,
                                    total: total.or(fallback_total),
                                });
                            },
                        ) {
                            Ok(staged) => {
                                guard.finish(UpdaterEvent::Ready {
                                    staged,
                                    release_notes: candidate.body_raw,
                                    release_url: candidate.html_url,
                                    checked_at_unix,
                                });
                            }
                            Err(err) => {
                                if cancel.load(Ordering::Acquire) {
                                    guard.finish(UpdaterEvent::Canceled);
                                } else {
                                    guard.finish(UpdaterEvent::Failed {
                                        message: format_updater_error(&err),
                                        checked_at_unix: Some(checked_at_unix),
                                    });
                                }
                            }
                        }
                    }
                    Err(err) => {
                        if cancel.load(Ordering::Acquire) {
                            guard.finish(UpdaterEvent::Canceled);
                        } else {
                            guard.finish(UpdaterEvent::Failed {
                                message: format_updater_error(&err),
                                checked_at_unix: None,
                            });
                        }
                    }
                }
            }) {
            Ok(handle) => {
                self.worker_handle = Some(handle);
                true
            }
            Err(err) => {
                self.in_flight = false;
                self.phase = UpdaterPhase::Error(format!("Failed to start update check: {err}"));
                false
            }
        }
    }

    /// Spawns an on-demand worker to download and verify the currently `Available` candidate.
    pub fn start_download_available(&mut self) -> bool {
        if self.in_flight {
            return false;
        }
        let UpdaterPhase::Available(candidate) = self.phase.clone() else {
            return false;
        };
        self.join_finished_worker();
        self.cancel.store(false, Ordering::Release);
        self.in_flight = true;
        self.canceled_fallback = Some(candidate.clone());

        let fallback_total = (candidate.asset_size > 0).then_some(candidate.asset_size);
        self.phase = UpdaterPhase::Downloading {
            version: candidate.version.clone(),
            downloaded: 0,
            total: fallback_total,
        };

        let updates_dir = self.updates_dir.clone();
        let cancel = Arc::clone(&self.cancel);
        let tx = self.event_tx.clone();
        let checked_at_unix = if self.cache.last_checked_unix > 0 {
            self.cache.last_checked_unix
        } else {
            now_unix_secs()
        };

        match thread::Builder::new()
            .name("slate-updater".to_string())
            .spawn(move || {
                let mut guard = UpdaterWorkerGuard {
                    tx: Some(tx.clone()),
                    cancel: Arc::clone(&cancel),
                };
                let ver = candidate.version.clone();
                let tx_prog = tx.clone();
                match download_and_verify_release(
                    &candidate,
                    &updates_dir,
                    &cancel,
                    move |downloaded, total| {
                        let _ = tx_prog.try_send(UpdaterEvent::DownloadProgress {
                            version: ver.clone(),
                            downloaded,
                            total: total.or(fallback_total),
                        });
                    },
                ) {
                    Ok(staged) => {
                        guard.finish(UpdaterEvent::Ready {
                            staged,
                            release_notes: candidate.body_raw,
                            release_url: candidate.html_url,
                            checked_at_unix,
                        });
                    }
                    Err(err) => {
                        if cancel.load(Ordering::Acquire) {
                            guard.finish(UpdaterEvent::Canceled);
                        } else {
                            guard.finish(UpdaterEvent::Failed {
                                message: format_updater_error(&err),
                                checked_at_unix: None,
                            });
                        }
                    }
                }
            }) {
            Ok(handle) => {
                self.worker_handle = Some(handle);
                true
            }
            Err(err) => {
                self.in_flight = false;
                self.phase = UpdaterPhase::Error(format!("Failed to start update download: {err}"));
                false
            }
        }
    }

    /// Signals cancellation to any active check or streaming download worker.
    pub fn cancel_active(&self) {
        self.cancel.store(true, Ordering::Release);
    }

    /// Signals cancellation and takes the active worker `JoinHandle` for teardown joining
    /// inside `cx.on_app_quit`.
    pub fn cancel_and_take_worker(&mut self) -> Option<JoinHandle<()>> {
        self.cancel.store(true, Ordering::Release);
        self.in_flight = false;
        self.worker_handle.take()
    }

    /// Arms an explicit `Restart to update` handoff (`relaunch = true`) when an update is `Ready`.
    pub fn request_restart_to_update(&mut self) -> bool {
        let UpdaterPhase::Ready(ref staged) = self.phase else {
            return false;
        };
        self.pending_handoff = Some(UpdateHandoff {
            staged: staged.clone(),
            relaunch: true,
        });
        true
    }

    /// Applies an event delivered over `slate-event-bridge` on the UI thread.
    /// Returns `true` when `self.cache` changed and should be persisted off-thread.
    pub fn apply_event(&mut self, event: UpdaterEvent, current_channel: UpdateChannel) -> bool {
        match event {
            UpdaterEvent::CheckStarted => {
                if !matches!(self.phase, UpdaterPhase::Downloading { .. }) {
                    self.phase = UpdaterPhase::Checking;
                }
                false
            }
            UpdaterEvent::UpToDate { checked_at_unix } => {
                self.in_flight = false;
                self.join_finished_worker();
                self.canceled_fallback = None;
                self.cache.last_checked_unix = checked_at_unix;
                self.cache.channel = current_channel;
                if !matches!(self.phase, UpdaterPhase::Ready(_)) {
                    self.phase = UpdaterPhase::Idle;
                }
                true
            }
            UpdaterEvent::Available {
                candidate,
                checked_at_unix,
            } => {
                self.in_flight = false;
                self.join_finished_worker();
                self.canceled_fallback = None;
                if current_channel == UpdateChannel::Stable && candidate.version.is_prerelease() {
                    self.phase = UpdaterPhase::Idle;
                    return false;
                }
                self.cache.last_checked_unix = checked_at_unix;
                self.cache.channel = current_channel;
                self.cache.latest_version = Some(candidate.version.to_string());
                self.cache.release_notes =
                    (!candidate.body_raw.trim().is_empty()).then(|| candidate.body_raw.clone());
                self.cache.release_url = (!candidate.html_url.trim().is_empty())
                    .then(|| candidate.html_url.clone());
                self.phase = UpdaterPhase::Available(*candidate);
                true
            }
            UpdaterEvent::DownloadProgress {
                version,
                downloaded,
                total,
            } => {
                if current_channel == UpdateChannel::Stable && version.is_prerelease() {
                    return false;
                }
                self.phase = UpdaterPhase::Downloading {
                    version,
                    downloaded,
                    total,
                };
                false
            }
            UpdaterEvent::Ready {
                staged,
                release_notes,
                release_url,
                checked_at_unix,
            } => {
                self.in_flight = false;
                self.join_finished_worker();
                self.canceled_fallback = None;
                if current_channel == UpdateChannel::Stable && staged.version.is_prerelease() {
                    self.phase = UpdaterPhase::Idle;
                    return false;
                }
                if checked_at_unix > 0 {
                    self.cache.last_checked_unix = checked_at_unix;
                }
                self.cache.channel = current_channel;
                self.cache.latest_version = Some(staged.version.to_string());
                self.cache.release_notes =
                    (!release_notes.trim().is_empty()).then_some(release_notes);
                self.cache.release_url = (!release_url.trim().is_empty()).then_some(release_url);
                self.cache.staged_version = Some(staged.version.to_string());
                self.cache.staged_asset_name = Some(staged.asset_name.clone());
                self.cache.staged_path = Some(staged.staged_path.clone());
                self.cache.staged_sha256 = Some(staged.sha256.clone());
                self.cache.staged_is_installer = staged.is_installer;
                self.phase = UpdaterPhase::Ready(staged);
                true
            }
            UpdaterEvent::Failed {
                message,
                checked_at_unix,
            } => {
                self.in_flight = false;
                self.join_finished_worker();
                self.canceled_fallback = None;
                let dirty = if let Some(ts) = checked_at_unix {
                    self.cache.last_checked_unix = ts;
                    self.cache.channel = current_channel;
                    true
                } else {
                    false
                };
                self.phase = UpdaterPhase::Error(message);
                dirty
            }
            UpdaterEvent::Canceled => {
                self.in_flight = false;
                self.join_finished_worker();
                if let Some(cand) = self.canceled_fallback.take()
                    && !(current_channel == UpdateChannel::Stable && cand.version.is_prerelease())
                {
                    self.phase = UpdaterPhase::Available(cand);
                } else {
                    self.phase = UpdaterPhase::Idle;
                }
                false
            }
        }
    }

    /// Consumes the final quit handoff decision during `cx.on_app_quit`.
    pub fn take_quit_handoff(
        &mut self,
        auto_update_enabled: bool,
        channel: UpdateChannel,
    ) -> Option<UpdateHandoff> {
        let explicit = self.pending_handoff.take();
        resolve_quit_handoff(
            explicit.as_ref(),
            &self.phase,
            self.quit_trigger,
            auto_update_enabled,
            channel,
        )
    }

    /// Returns cleaned release notes for the active or cached release, if non-empty.
    pub fn release_notes_summary(&self) -> Option<ReleaseNotesSummary> {
        let (version, raw_lines, raw_url) = match &self.phase {
            UpdaterPhase::Available(cand) => {
                let lines = if !cand.release_notes.is_empty() {
                    cand.release_notes.clone()
                } else {
                    clean_release_notes(&cand.body_raw)
                };
                (
                    cand.version.to_string(),
                    lines,
                    Some(cand.html_url.clone()),
                )
            }
            _ => {
                let ver_raw = self.cache.latest_version.as_deref()?.trim();
                let ver = ver_raw
                    .strip_prefix('v')
                    .or_else(|| ver_raw.strip_prefix('V'))
                    .unwrap_or(ver_raw);
                if ver.is_empty() {
                    return None;
                }
                let body = self.cache.release_notes.as_deref()?;
                let lines = clean_release_notes(body);
                (ver.to_string(), lines, self.cache.release_url.clone())
            }
        };

        if raw_lines.is_empty() {
            return None;
        }
        let github_url = raw_url
            .map(|u| u.trim().to_string())
            .filter(|u| is_allowed_github_release_url(u));

        Some(ReleaseNotesSummary {
            version,
            lines: raw_lines,
            github_url,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossbeam_channel::bounded;
    use std::sync::atomic::AtomicU64;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn unique_temp_dir(prefix: &str) -> PathBuf {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "slatehud_app_{prefix}_{}_{}",
            std::process::id(),
            seq
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_sha() -> String {
        "a".repeat(64)
    }

    fn installed_kind() -> InstallKind {
        InstallKind::Installed {
            install_dir: PathBuf::from(r"C:\Users\Test\AppData\Local\Programs\SlateHUD"),
        }
    }

    fn make_candidate(version: &str, prerelease: bool) -> ReleaseCandidate {
        let ver = SemVer::parse(version).unwrap();
        ReleaseCandidate {
            version: ver.clone(),
            tag_name: format!("v{ver}"),
            prerelease,
            html_url: format!("https://github.com/TheElement45/slatehud-rs/releases/tag/v{ver}"),
            published_at: Some("2026-06-01T12:00:00Z".to_string()),
            body_raw: "## Highlights\n- Faster updates\n- Clean handoff".to_string(),
            release_notes: vec![
                "Highlights".to_string(),
                "• Faster updates".to_string(),
                "• Clean handoff".to_string(),
            ],
            asset_name: format!("SlateHUD-Setup-{ver}-x64.exe"),
            asset_url: format!(
                "https://github.com/TheElement45/slatehud-rs/releases/download/v{ver}/SlateHUD-Setup-{ver}-x64.exe"
            ),
            asset_size: 12_345_678,
            checksums_url: format!(
                "https://github.com/TheElement45/slatehud-rs/releases/download/v{ver}/SHA256SUMS.txt"
            ),
            is_installer: true,
        }
    }

    fn make_staged(version: &str, path: PathBuf, is_installer: bool) -> StagedUpdate {
        let ver = SemVer::parse(version).unwrap();
        StagedUpdate {
            asset_name: if is_installer {
                format!("SlateHUD-Setup-{ver}-x64.exe")
            } else {
                "SlateHUD.exe".to_string()
            },
            version: ver,
            staged_path: path,
            sha256: sample_sha(),
            is_installer,
        }
    }

    #[test]
    fn startup_cache_reconciliation_prunes_stale_missing_and_prerelease_and_preserves_valid() {
        let dir = unique_temp_dir("reconcile");
        let current = SemVer::parse("1.5.1").unwrap();
        let kind = installed_kind();

        // 1. Staged version <= current_version: prunes metadata and removes stale file on disk.
        let stale_file = dir.join("SlateHUD-Setup-1.5.1-x64.exe");
        fs::write(&stale_file, b"old-installer").unwrap();
        let mut cache_old = UpdateCacheState {
            last_checked_unix: 1_700_000_000,
            channel: UpdateChannel::Stable,
            latest_version: Some("1.5.1".to_string()),
            release_notes: Some("- Existing notes".to_string()),
            release_url: Some("https://github.com/TheElement45/slatehud-rs/releases/tag/v1.5.1".to_string()),
            staged_version: Some("1.5.1".to_string()),
            staged_asset_name: Some("SlateHUD-Setup-1.5.1-x64.exe".to_string()),
            staged_path: Some(stale_file.clone()),
            staged_sha256: Some(sample_sha()),
            staged_is_installer: true,
        };
        let (phase, dirty) =
            reconcile_startup_cache(&mut cache_old, &current, &kind, UpdateChannel::Stable);
        assert_eq!(phase, UpdaterPhase::Idle);
        assert!(dirty);
        assert!(cache_old.staged_version.is_none());
        assert!(cache_old.staged_path.is_none());
        assert!(!stale_file.exists(), "stale staged file <= current should be deleted");
        // Notes for the installed version remain available for "What's new".
        assert_eq!(cache_old.latest_version.as_deref(), Some("1.5.1"));

        // 2. Missing file on disk: prunes metadata and returns Idle.
        let missing_file = dir.join("SlateHUD-Setup-1.6.0-x64.exe");
        let mut cache_missing = UpdateCacheState {
            staged_version: Some("1.6.0".to_string()),
            staged_asset_name: Some("SlateHUD-Setup-1.6.0-x64.exe".to_string()),
            staged_path: Some(missing_file),
            staged_sha256: Some(sample_sha()),
            staged_is_installer: true,
            ..Default::default()
        };
        let (phase, dirty) =
            reconcile_startup_cache(&mut cache_missing, &current, &kind, UpdateChannel::Stable);
        assert_eq!(phase, UpdaterPhase::Idle);
        assert!(dirty);
        assert!(cache_missing.staged_version.is_none());

        // 3. Staged pre-release when channel is Stable: prunes metadata and returns Idle.
        let pre_file = dir.join("SlateHUD-Setup-1.6.0-rc.1-x64.exe");
        fs::write(&pre_file, b"rc-installer").unwrap();
        let mut cache_pre = UpdateCacheState {
            channel: UpdateChannel::PreRelease,
            latest_version: Some("1.6.0-rc.1".to_string()),
            release_notes: Some("- RC notes".to_string()),
            release_url: Some("https://github.com/TheElement45/slatehud-rs/releases/tag/v1.6.0-rc.1".to_string()),
            staged_version: Some("1.6.0-rc.1".to_string()),
            staged_asset_name: Some("SlateHUD-Setup-1.6.0-rc.1-x64.exe".to_string()),
            staged_path: Some(pre_file.clone()),
            staged_sha256: Some(sample_sha()),
            staged_is_installer: true,
            ..Default::default()
        };
        let (phase, dirty) =
            reconcile_startup_cache(&mut cache_pre, &current, &kind, UpdateChannel::Stable);
        assert_eq!(phase, UpdaterPhase::Idle);
        assert!(dirty);
        assert!(cache_pre.staged_version.is_none());
        assert!(cache_pre.latest_version.is_none());
        assert!(pre_file.exists(), "channel-pruned newer file should not be unlinked");

        // 4. Valid staged newer update on disk: restores Ready immediately without marking dirty.
        let valid_file = dir.join("SlateHUD-Setup-1.6.0-x64.exe");
        fs::write(&valid_file, b"valid-installer").unwrap();
        let mut cache_valid = UpdateCacheState {
            channel: UpdateChannel::Stable,
            latest_version: Some("1.6.0".to_string()),
            release_notes: Some("- Auto-updater".to_string()),
            release_url: Some("https://github.com/TheElement45/slatehud-rs/releases/tag/v1.6.0".to_string()),
            staged_version: Some("1.6.0".to_string()),
            staged_asset_name: Some("SlateHUD-Setup-1.6.0-x64.exe".to_string()),
            staged_path: Some(valid_file.clone()),
            staged_sha256: Some(sample_sha()),
            staged_is_installer: true,
            ..Default::default()
        };
        let (phase, dirty) =
            reconcile_startup_cache(&mut cache_valid, &current, &kind, UpdateChannel::Stable);
        assert!(!dirty);
        assert_eq!(
            phase,
            UpdaterPhase::Ready(make_staged("1.6.0", valid_file, true))
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn channel_switch_prerelease_to_stable_clears_prerelease_but_preserves_stable() {
        let dir = unique_temp_dir("channel_switch");
        let cache_path = dir.join("update-state.json");
        let updates_dir = dir.join("Updates");
        fs::create_dir_all(&updates_dir).unwrap();
        let current = SemVer::parse("1.5.1").unwrap();
        let (tx, _rx) = bounded(8);

        // Case A: Staged pre-release is cleared on PreRelease -> Stable.
        let pre_file = updates_dir.join("SlateHUD-Setup-1.6.0-rc.1-x64.exe");
        fs::write(&pre_file, b"rc").unwrap();
        let mut st = UpdaterState::load_and_reconcile(
            installed_kind(),
            current.clone(),
            cache_path.clone(),
            updates_dir.clone(),
            UpdateChannel::PreRelease,
            tx.clone(),
        );
        let dirty = st.apply_event(
            UpdaterEvent::Ready {
                staged: make_staged("1.6.0-rc.1", pre_file.clone(), true),
                release_notes: "- RC feature".to_string(),
                release_url: "https://github.com/TheElement45/slatehud-rs/releases/tag/v1.6.0-rc.1"
                    .to_string(),
                checked_at_unix: 1_700_000_100,
            },
            UpdateChannel::PreRelease,
        );
        assert!(dirty);
        assert!(matches!(st.phase, UpdaterPhase::Ready(_)));

        let switch_dirty = st.on_channel_changed(UpdateChannel::PreRelease, UpdateChannel::Stable);
        assert!(switch_dirty);
        assert_eq!(st.phase, UpdaterPhase::Idle);
        assert!(st.cache.staged_version.is_none());
        assert!(st.cache.staged_path.is_none());
        assert!(st.cache.latest_version.is_none());
        assert_eq!(st.cache.channel, UpdateChannel::Stable);

        // Case B: Available pre-release is also cleared on PreRelease -> Stable.
        let _ = st.apply_event(
            UpdaterEvent::Available {
                candidate: Box::new(make_candidate("1.6.0-beta.2", true)),
                checked_at_unix: 1_700_000_200,
            },
            UpdateChannel::PreRelease,
        );
        assert!(matches!(st.phase, UpdaterPhase::Available(_)));
        let switch_dirty = st.on_channel_changed(UpdateChannel::PreRelease, UpdateChannel::Stable);
        assert!(switch_dirty);
        assert_eq!(st.phase, UpdaterPhase::Idle);

        // Case C: Staged stable update is preserved when switching PreRelease -> Stable.
        let stable_file = updates_dir.join("SlateHUD-Setup-1.6.0-x64.exe");
        fs::write(&stable_file, b"stable").unwrap();
        let stable_staged = make_staged("1.6.0", stable_file, true);
        let _ = st.apply_event(
            UpdaterEvent::Ready {
                staged: stable_staged.clone(),
                release_notes: "- Stable release".to_string(),
                release_url: "https://github.com/TheElement45/slatehud-rs/releases/tag/v1.6.0"
                    .to_string(),
                checked_at_unix: 1_700_000_300,
            },
            UpdateChannel::PreRelease,
        );
        let _ = st.on_channel_changed(UpdateChannel::PreRelease, UpdateChannel::Stable);
        assert_eq!(st.phase, UpdaterPhase::Ready(stable_staged));
        assert_eq!(st.cache.staged_version.as_deref(), Some("1.6.0"));

        // Case D: Available stable update is also preserved on PreRelease -> Stable.
        let stable_cand = make_candidate("1.6.0", false);
        let _ = st.apply_event(
            UpdaterEvent::Available {
                candidate: Box::new(stable_cand.clone()),
                checked_at_unix: 1_700_000_400,
            },
            UpdateChannel::PreRelease,
        );
        let _ = st.on_channel_changed(UpdateChannel::PreRelease, UpdateChannel::Stable);
        assert_eq!(st.phase, UpdaterPhase::Available(stable_cand));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn quit_handoff_policy_matrix_matches_restart_tray_quit_and_external_quit() {
        let staged = make_staged(
            "1.6.0",
            PathBuf::from(r"C:\Temp\SlateHUD-Setup-1.6.0-x64.exe"),
            true,
        );
        let ready = UpdaterPhase::Ready(staged.clone());
        let restart_handoff = UpdateHandoff {
            staged: staged.clone(),
            relaunch: true,
        };

        // 1. Restart to update -> Some(relaunch = true), even if auto_update_enabled = false.
        assert_eq!(
            resolve_quit_handoff(
                Some(&restart_handoff),
                &ready,
                QuitTrigger::Other,
                false,
                UpdateChannel::Stable,
            ),
            Some(UpdateHandoff {
                staged: staged.clone(),
                relaunch: true,
            })
        );

        // 2. User Tray Quit + auto_update_enabled = true + Ready -> Some(relaunch = false).
        assert_eq!(
            resolve_quit_handoff(
                None,
                &ready,
                QuitTrigger::UserTrayQuit,
                true,
                UpdateChannel::Stable,
            ),
            Some(UpdateHandoff {
                staged: staged.clone(),
                relaunch: false,
            })
        );

        // 3. User Tray Quit + auto_update_enabled = false + Ready -> None.
        assert_eq!(
            resolve_quit_handoff(
                None,
                &ready,
                QuitTrigger::UserTrayQuit,
                false,
                UpdateChannel::Stable,
            ),
            None
        );

        // 4. ExternalQuit (SlateHUD.Quit / WM_CLOSE) + auto_update_enabled = true + Ready -> None.
        assert_eq!(
            resolve_quit_handoff(
                None,
                &ready,
                QuitTrigger::ExternalQuit,
                true,
                UpdateChannel::Stable,
            ),
            None
        );

        // 5. Defense-in-depth: Stable channel never silently installs a staged pre-release.
        let staged_pre = make_staged(
            "1.6.0-rc.1",
            PathBuf::from(r"C:\Temp\SlateHUD-Setup-1.6.0-rc.1-x64.exe"),
            true,
        );
        assert_eq!(
            resolve_quit_handoff(
                None,
                &UpdaterPhase::Ready(staged_pre),
                QuitTrigger::UserTrayQuit,
                true,
                UpdateChannel::Stable,
            ),
            None
        );
    }

    #[test]
    fn status_string_formatting_and_github_url_filter() {
        let current = SemVer::parse("1.5.1").unwrap();
        let next = SemVer::parse("1.6.0").unwrap();
        let staged = make_staged(
            "1.6.0",
            PathBuf::from(r"C:\Temp\SlateHUD-Setup-1.6.0-x64.exe"),
            true,
        );

        assert_eq!(
            format_updater_status(&UpdaterPhase::Idle, &current, true),
            "You're on the latest version (v1.5.1)."
        );
        assert_eq!(
            format_updater_status(&UpdaterPhase::Checking, &current, true),
            "Checking for updates..."
        );
        assert_eq!(
            format_updater_status(
                &UpdaterPhase::Available(make_candidate("1.6.0", false)),
                &current,
                false
            ),
            "v1.6.0 is available."
        );
        assert_eq!(
            format_updater_status(
                &UpdaterPhase::Downloading {
                    version: next.clone(),
                    downloaded: 5_000_000,
                    total: Some(10_000_000),
                },
                &current,
                true
            ),
            "Downloading v1.6.0 (50%)..."
        );
        assert_eq!(
            format_updater_status(
                &UpdaterPhase::Downloading {
                    version: next,
                    downloaded: 3_670_016, // 3.5 MiB
                    total: None,
                },
                &current,
                true
            ),
            "Downloading v1.6.0 (3.5 MB)..."
        );
        assert_eq!(
            format_updater_status(&UpdaterPhase::Ready(staged.clone()), &current, true),
            "v1.6.0 ready \u{2014} installs on close"
        );
        assert_eq!(
            format_updater_status(&UpdaterPhase::Ready(staged), &current, false),
            "v1.6.0 ready to install"
        );
        assert_eq!(
            format_updater_status(
                &UpdaterPhase::Error("Could not reach GitHub.".to_string()),
                &current,
                true
            ),
            "Could not reach GitHub."
        );

        // GitHub release link filter strictly allows https://github.com/... only.
        assert!(is_allowed_github_release_url(
            "https://github.com/TheElement45/slatehud-rs/releases/tag/v1.6.0"
        ));
        assert!(!is_allowed_github_release_url(
            "http://github.com/TheElement45/slatehud-rs/releases/tag/v1.6.0"
        ));
        assert!(!is_allowed_github_release_url(
            "https://objects.githubusercontent.com/something"
        ));
        assert!(!is_allowed_github_release_url(
            "https://evil.example/https://github.com/foo"
        ));
        assert!(!is_allowed_github_release_url("javascript:alert(1)"));
    }

    #[test]
    fn startup_load_persists_pruned_cache_and_gates_auto_check_and_notes() {
        let dir = unique_temp_dir("startup_persist");
        let cache_path = dir.join("update-state.json");
        let updates_dir = dir.join("Updates");
        fs::create_dir_all(&updates_dir).unwrap();
        let current = SemVer::parse("1.5.1").unwrap();
        let (tx, _rx) = bounded(8);

        // Seed stale cache on disk referencing missing staged file -> load_and_reconcile prunes & saves.
        let stale_cache = UpdateCacheState {
            last_checked_unix: 1_700_000_000,
            channel: UpdateChannel::Stable,
            latest_version: Some("1.6.0".to_string()),
            release_notes: Some("## Highlights\n- Added auto-updater".to_string()),
            release_url: Some(
                "https://github.com/TheElement45/slatehud-rs/releases/tag/v1.6.0".to_string(),
            ),
            staged_version: Some("1.6.0".to_string()),
            staged_asset_name: Some("SlateHUD-Setup-1.6.0-x64.exe".to_string()),
            staged_path: Some(updates_dir.join("missing.exe")),
            staged_sha256: Some(sample_sha()),
            staged_is_installer: true,
        };
        save_update_cache(&cache_path, &stale_cache).unwrap();

        let mut st = UpdaterState::load_and_reconcile(
            installed_kind(),
            current,
            cache_path.clone(),
            updates_dir.clone(),
            UpdateChannel::Stable,
            tx,
        );
        assert_eq!(st.phase, UpdaterPhase::Idle);
        let reloaded = load_update_cache(&cache_path);
        assert!(reloaded.staged_version.is_none());

        // Release notes accordion summary reads cleaned bullets + validated GitHub URL.
        let notes = st.release_notes_summary().expect("cached release notes");
        assert_eq!(notes.version, "1.6.0");
        assert_eq!(
            notes.lines,
            vec!["Highlights".to_string(), "• Added auto-updater".to_string()]
        );
        assert_eq!(
            notes.github_url.as_deref(),
            Some("https://github.com/TheElement45/slatehud-rs/releases/tag/v1.6.0")
        );

        // Startup auto-check gating: disabled -> false, throttled (<24h) -> false, due (>=24h) -> true.
        assert!(!st.should_run_startup_auto_check(1_700_100_000, false));
        assert!(!st.should_run_startup_auto_check(1_700_003_600, true));
        assert!(st.should_run_startup_auto_check(1_700_086_400, true));

        // Once Ready, startup auto-check skips even when >=24h elapsed.
        let valid_file = updates_dir.join("SlateHUD-Setup-1.6.0-x64.exe");
        fs::write(&valid_file, b"ok").unwrap();
        let _ = st.apply_event(
            UpdaterEvent::Ready {
                staged: make_staged("1.6.0", valid_file, true),
                release_notes: "- Ready notes".to_string(),
                release_url: "https://evil.example/bad".to_string(),
                checked_at_unix: 1_700_000_000,
            },
            UpdateChannel::Stable,
        );
        assert!(!st.should_run_startup_auto_check(1_700_086_400, true));
        // Untrusted release_url is omitted from accordion button while keeping cleaned notes.
        let ready_notes = st.release_notes_summary().expect("ready notes");
        assert_eq!(ready_notes.lines, vec!["• Ready notes".to_string()]);
        assert!(ready_notes.github_url.is_none());

        // Stale pre-release Ready event arriving on Stable channel is ignored cleanly
        // (and when coming from Downloading/Checking returns to Idle).
        st.phase = UpdaterPhase::Checking;
        let pre_file = updates_dir.join("SlateHUD-Setup-1.7.0-rc.1-x64.exe");
        fs::write(&pre_file, b"rc").unwrap();
        let dirty = st.apply_event(
            UpdaterEvent::Ready {
                staged: make_staged("1.7.0-rc.1", pre_file, true),
                release_notes: "- RC".to_string(),
                release_url: "https://github.com/TheElement45/slatehud-rs/releases/tag/v1.7.0-rc.1"
                    .to_string(),
                checked_at_unix: 1_700_100_000,
            },
            UpdateChannel::Stable,
        );
        assert!(!dirty);
        assert_eq!(st.phase, UpdaterPhase::Idle);

        let _ = fs::remove_dir_all(&dir);
    }
}
