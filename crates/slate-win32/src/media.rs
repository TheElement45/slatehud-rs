//! Native WinRT SMTC media backend, cover artwork extraction (magic-byte sniffing,
//! atomic cache writes, 12-bin HSL dominant accent, iTunes fallback), player preference
//! lock/selection, window-scoring focus, and cover cache GC.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, bail};
use crossbeam_channel::{Receiver, Sender, bounded};
use image::imageops::FilterType;
use sha2::{Digest as _, Sha256};
use slate_core::{
    ARTWORK_HTTP_TIMEOUT_MS, ARTWORK_MAX_REDIRECTS, CardVisibilityMask, CoverSchedule,
    MAX_HTTP_ARTWORK_BYTES, MAX_SESSION_LIST_ENTRIES, MAX_SMTC_THUMBNAIL_BYTES, MediaCommand,
    MediaControlsCaps, MediaSessionInfo, MediaSnapshot, PLAYER_POSITION_LEAD_MS,
    PLAYER_TIMELINE_THROTTLE_MS, PlaybackState, PlayerPreference, RepeatMode, build_itunes_queries,
    calculate_seek_ticks, candidate_process_names, choose_session_index, clean_media_text,
    cover_filename, extract_dominant_accent_rgba, friendly_player_name, gc_cover_cache,
    interpolate_position_ms, is_browser_player, is_high_res_square, is_music_app,
    is_safe_uwp_aumid, match_itunes_artwork_url, percent_encode_query, score_focus_window,
    sniff_image_format, write_bytes_atomic,
};
use windows::Foundation::TypedEventHandler;
use windows::Media::Control::{
    CurrentSessionChangedEventArgs, GlobalSystemMediaTransportControlsSession,
    GlobalSystemMediaTransportControlsSessionManager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus, MediaPropertiesChangedEventArgs,
    PlaybackInfoChangedEventArgs, SessionsChangedEventArgs, TimelinePropertiesChangedEventArgs,
};
use windows::Media::MediaPlaybackAutoRepeatMode;
use windows::Storage::Streams::{DataReader, IRandomAccessStreamReference};
use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, BringWindowToTop, EnumWindows, GW_OWNER, GWL_EXSTYLE, GetWindow,
    GetWindowLongPtrW, GetWindowRect, GetWindowTextLengthW, GetWindowTextW,
    GetWindowThreadProcessId, IsIconic, IsWindowVisible, SW_RESTORE, SetForegroundWindow,
    ShowWindow, WS_EX_TOOLWINDOW,
};
use windows::core::{BOOL, RuntimeType};
use windows_future::{AsyncOperationCompletedHandler, AsyncStatus, IAsyncOperation};

use crate::http::http_get_bytes_with_redirects;
use crate::{OwnedHandle, RoInitGuard, utf16_nul_to_string};

const SMTC_ASYNC_TIMEOUT: Duration = Duration::from_millis(1500);
const COVER_GC_INTERVAL: Duration = Duration::from_secs(60);
/// 100-ns ticks between Windows FILETIME epoch (1601-01-01) and Unix epoch (1970-01-01).
const FILETIME_UNIX_DIFF_100NS: i64 = 116_444_736_000_000_000;

/// Shared wake signal triggered by WinRT SMTC callbacks and external commands.
struct WakeSignal {
    lock: Mutex<bool>,
    cond: Condvar,
    follow_up: AtomicBool,
    tl_duration_missing: AtomicBool,
    last_timeline_ms: AtomicU64,
    epoch: Instant,
}

impl WakeSignal {
    fn new() -> Self {
        Self {
            lock: Mutex::new(false),
            cond: Condvar::new(),
            follow_up: AtomicBool::new(false),
            tl_duration_missing: AtomicBool::new(false),
            last_timeline_ms: AtomicU64::new(0),
            epoch: Instant::now(),
        }
    }

    fn signal(&self, request_follow_up: bool) {
        let bypass_throttle =
            request_follow_up || self.tl_duration_missing.load(Ordering::Acquire);
        if !bypass_throttle {
            let now_ms = self.epoch.elapsed().as_millis() as u64;
            let prev = self.last_timeline_ms.load(Ordering::Relaxed);
            if prev != 0 && now_ms.saturating_sub(prev) < PLAYER_TIMELINE_THROTTLE_MS {
                return;
            }
            self.last_timeline_ms.store(now_ms, Ordering::Relaxed);
        } else {
            self.follow_up.store(true, Ordering::Release);
        }
        let mut guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        *guard = true;
        self.cond.notify_one();
    }

    /// Waits up to `timeout` and returns `true` if a follow-up wake was requested.
    fn wait_timeout(&self, timeout: Duration) -> bool {
        let guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let (mut guard, _) = self
            .cond
            .wait_timeout_while(guard, timeout, |flag| !*flag)
            .unwrap_or_else(|e| e.into_inner());
        *guard = false;
        self.follow_up.swap(false, Ordering::AcqRel)
    }

    /// Parks indefinitely until explicitly signaled (0 wakeups/sec when media card + accent are off).
    fn wait_parked(&self) -> bool {
        let guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut guard = self
            .cond
            .wait_while(guard, |flag| !*flag)
            .unwrap_or_else(|e| e.into_inner());
        *guard = false;
        self.follow_up.swap(false, Ordering::AcqRel)
    }
}

/// Bounded synchronous wait for any WinRT `IAsyncOperation<T>` (cancels on timeout).
fn await_op<T: RuntimeType + 'static>(op: &IAsyncOperation<T>, timeout: Duration) -> Result<T> {
    let (tx, rx) = bounded::<AsyncStatus>(1);
    let handler = AsyncOperationCompletedHandler::<T>::new(move |_sender, status| {
        let _ = tx.try_send(status);
        Ok(())
    });
    op.SetCompleted(&handler).context("SetCompleted")?;
    match rx.recv_timeout(timeout) {
        Ok(AsyncStatus::Completed) => op.GetResults().context("IAsyncOperation::GetResults"),
        Ok(AsyncStatus::Canceled) => bail!("WinRT async operation canceled"),
        Ok(AsyncStatus::Error) => match op.GetResults() {
            Ok(_) => bail!("WinRT async operation failed"),
            Err(err) => Err(err).context("WinRT async operation error"),
        },
        Ok(_) => bail!("WinRT async operation ended in unexpected state"),
        Err(_) => {
            let _ = op.Cancel();
            bail!("WinRT async operation timed out after {} ms", timeout.as_millis())
        }
    }
}

/// RAII guard for SMTC manager event subscriptions.
struct ManagerEventGuard {
    mgr: GlobalSystemMediaTransportControlsSessionManager,
    sessions_token: Option<i64>,
    current_token: Option<i64>,
}

impl ManagerEventGuard {
    fn attach(
        mgr: GlobalSystemMediaTransportControlsSessionManager,
        wake: &Arc<WakeSignal>,
    ) -> Self {
        let w1 = Arc::clone(wake);
        let sessions_token = mgr
            .SessionsChanged(&TypedEventHandler::<
                GlobalSystemMediaTransportControlsSessionManager,
                SessionsChangedEventArgs,
            >::new(move |_, _| {
                w1.signal(true);
                Ok(())
            }))
            .ok();

        let w2 = Arc::clone(wake);
        let current_token = mgr
            .CurrentSessionChanged(&TypedEventHandler::<
                GlobalSystemMediaTransportControlsSessionManager,
                CurrentSessionChangedEventArgs,
            >::new(move |_, _| {
                w2.signal(true);
                Ok(())
            }))
            .ok();

        Self {
            mgr,
            sessions_token,
            current_token,
        }
    }
}

impl Drop for ManagerEventGuard {
    fn drop(&mut self) {
        if let Some(tok) = self.sessions_token.take() {
            let _ = self.mgr.RemoveSessionsChanged(tok);
        }
        if let Some(tok) = self.current_token.take() {
            let _ = self.mgr.RemoveCurrentSessionChanged(tok);
        }
    }
}

/// RAII guard for SMTC session event subscriptions.
struct SessionEventGuard {
    session: GlobalSystemMediaTransportControlsSession,
    id: String,
    media_token: Option<i64>,
    playback_token: Option<i64>,
    timeline_token: Option<i64>,
}

impl SessionEventGuard {
    fn attach(
        session: GlobalSystemMediaTransportControlsSession,
        id: String,
        wake: &Arc<WakeSignal>,
        artwork_version: &Arc<AtomicU64>,
    ) -> Self {
        let w1 = Arc::clone(wake);
        let av = Arc::clone(artwork_version);
        let media_token = session
            .MediaPropertiesChanged(&TypedEventHandler::<
                GlobalSystemMediaTransportControlsSession,
                MediaPropertiesChangedEventArgs,
            >::new(move |_, _| {
                av.fetch_add(1, Ordering::AcqRel);
                w1.signal(true);
                Ok(())
            }))
            .ok();

        let w2 = Arc::clone(wake);
        let playback_token = session
            .PlaybackInfoChanged(&TypedEventHandler::<
                GlobalSystemMediaTransportControlsSession,
                PlaybackInfoChangedEventArgs,
            >::new(move |_, _| {
                w2.signal(true);
                Ok(())
            }))
            .ok();

        let w3 = Arc::clone(wake);
        let timeline_token = session
            .TimelinePropertiesChanged(&TypedEventHandler::<
                GlobalSystemMediaTransportControlsSession,
                TimelinePropertiesChangedEventArgs,
            >::new(move |_, _| {
                // Throttled at 250 ms inside `WakeSignal`.
                w3.signal(false);
                Ok(())
            }))
            .ok();

        Self {
            session,
            id,
            media_token,
            playback_token,
            timeline_token,
        }
    }
}

impl Drop for SessionEventGuard {
    fn drop(&mut self) {
        if let Some(tok) = self.media_token.take() {
            let _ = self.session.RemoveMediaPropertiesChanged(tok);
        }
        if let Some(tok) = self.playback_token.take() {
            let _ = self.session.RemovePlaybackInfoChanged(tok);
        }
        if let Some(tok) = self.timeline_token.take() {
            let _ = self.session.RemoveTimelinePropertiesChanged(tok);
        }
    }
}

/// Shared artwork state protected by a mutex so the background iTunes worker can
/// commit results safely only when `generation` and `track_key` still match.
#[derive(Default)]
struct ArtworkState {
    generation: u64,
    active_cover_path: Option<PathBuf>,
    active_cover_accent: Option<[u8; 3]>,
    last_track_key: String,
    last_track_album: String,
    last_duration_ms: u64,
    last_cover_hash: String,
    stale_cover_hash: String,
    stale_cover_source_track: String,
    online_lookup_key: String,
    online_artwork_track: String,
    schedule: CoverSchedule,
    online_cancel: Option<Arc<AtomicBool>>,
}

impl ArtworkState {
    fn update_track_identity(&mut self, track_key: &str, title: &str, album: &str) {
        if track_key == self.last_track_key {
            return;
        }
        self.generation = self.generation.wrapping_add(1);
        self.last_duration_ms = 0;
        if title == "No Track Playing" {
            self.last_cover_hash.clear();
            self.stale_cover_hash.clear();
            self.stale_cover_source_track.clear();
            self.active_cover_path = None;
            self.active_cover_accent = None;
        } else {
            let same_album = !self.last_track_album.trim().is_empty()
                && album.eq_ignore_ascii_case(&self.last_track_album);
            if track_key == self.stale_cover_source_track {
                self.stale_cover_hash.clear();
                self.stale_cover_source_track.clear();
            } else if !same_album && !self.last_cover_hash.is_empty() {
                self.stale_cover_hash = self.last_cover_hash.clone();
                self.stale_cover_source_track = self.last_track_key.clone();
            }
            self.active_cover_path = None;
            self.active_cover_accent = None;
            self.last_cover_hash.clear();
        }
        self.last_track_key = track_key.to_string();
        self.last_track_album = album.to_string();
        self.online_artwork_track.clear();
    }

    fn reset_for_session_change(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.cancel_online();
        self.schedule = CoverSchedule::default();
        self.active_cover_path = None;
        self.active_cover_accent = None;
        self.last_cover_hash.clear();
        self.stale_cover_hash.clear();
        self.stale_cover_source_track.clear();
        self.last_track_key.clear();
        self.last_track_album.clear();
        self.last_duration_ms = 0;
        self.online_lookup_key.clear();
        self.online_artwork_track.clear();
    }

    fn invalidate(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.cancel_online();
        self.schedule = CoverSchedule::default();
        self.online_lookup_key.clear();
        self.online_artwork_track.clear();
        self.stale_cover_hash.clear();
        self.stale_cover_source_track.clear();
        self.last_cover_hash.clear();
        self.active_cover_path = None;
        self.active_cover_accent = None;
    }

    fn cancel_online(&mut self) {
        if let Some(flag) = self.online_cancel.take() {
            flag.store(true, Ordering::Release);
        }
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    hex::encode(digest)
}

/// Sniffs magic bytes (PNG/JPEG/WebP), atomically writes cover with its true extension,
/// and extracts 12-bin HSL dominant color + high-res square flag.
/// Returns `(path, accent, high_res, wrote_new_file)`.
fn publish_and_analyze_cover(
    cover_dir: &Path,
    bytes: &[u8],
    hash_hex: &str,
    check_high_res: bool,
) -> Option<(PathBuf, Option<[u8; 3]>, bool, bool)> {
    let fmt = sniff_image_format(bytes)?;
    let path = cover_dir.join(cover_filename(hash_hex, fmt));
    let mut wrote_new = false;
    if !path.exists() {
        if write_bytes_atomic(&path, bytes).is_err() {
            return None;
        }
        wrote_new = true;
    }
    let (accent, high_res) = analyze_cover_bytes(bytes, check_high_res);
    Some((path, accent, high_res, wrote_new))
}

fn cover_dir_has_any_cover(dir: &Path) -> bool {
    let Ok(read_dir) = fs::read_dir(dir) else {
        return false;
    };
    read_dir.flatten().any(|entry| {
        entry
            .file_name()
            .to_str()
            .is_some_and(|name| {
                let lower = name.to_ascii_lowercase();
                lower.starts_with("cover_")
                    && (lower.ends_with(".png")
                        || lower.ends_with(".jpg")
                        || lower.ends_with(".webp"))
            })
    })
}

fn analyze_cover_bytes(bytes: &[u8], check_high_res: bool) -> (Option<[u8; 3]>, bool) {
    let Ok(img) = image::load_from_memory(bytes) else {
        return (None, false);
    };
    let high_res = check_high_res && is_high_res_square(img.width(), img.height());
    let small = img.resize_exact(16, 16, FilterType::Triangle).to_rgba8();
    let pixels: Vec<[u8; 4]> = small
        .pixels()
        .map(|p| [p[0], p[1], p[2], p[3]])
        .collect();
    let accent = extract_dominant_accent_rgba(&pixels);
    (accent, high_res)
}

fn read_smtc_thumbnail_bytes(thumb: &IRandomAccessStreamReference) -> Option<Vec<u8>> {
    let open_op = thumb.OpenReadAsync().ok()?;
    let stream = await_op(&open_op, SMTC_ASYNC_TIMEOUT).ok()?;
    let size = stream.Size().ok()?;
    if size == 0 || size as usize > MAX_SMTC_THUMBNAIL_BYTES {
        let _ = stream.Close();
        return None;
    }
    let input = stream.GetInputStreamAt(0).ok()?;
    let reader = DataReader::CreateDataReader(&input).ok()?;
    let loaded = (|| {
        let load_op = reader.LoadAsync(size as u32).ok()?;
        let n = await_op(&load_op, SMTC_ASYNC_TIMEOUT).ok()?;
        if n != size as u32 {
            return None;
        }
        let mut buf = vec![0u8; size as usize];
        reader.ReadBytes(&mut buf).ok()?;
        Some(buf)
    })();
    let _ = reader.Close();
    let _ = input.Close();
    let _ = stream.Close();
    loaded
}

fn fetch_itunes_artwork(title: &str, artist: &str, cancel: &AtomicBool) -> Option<Vec<u8>> {
    for (query, eff_title, eff_artist) in build_itunes_queries(title, artist) {
        if cancel.load(Ordering::Acquire) {
            return None;
        }
        let url = format!(
            "https://itunes.apple.com/search?term={}&media=music&entity=song&limit=5",
            percent_encode_query(&query)
        );
        let Ok(json_bytes) = http_get_bytes_with_redirects(
            &url,
            ARTWORK_HTTP_TIMEOUT_MS,
            MAX_HTTP_ARTWORK_BYTES,
            ARTWORK_MAX_REDIRECTS,
            true,
        ) else {
            continue;
        };
        if cancel.load(Ordering::Acquire) || json_bytes.is_empty() {
            return None;
        }
        let Ok(json_text) = std::str::from_utf8(&json_bytes) else {
            continue;
        };
        let Some(art_url) = match_itunes_artwork_url(json_text, &eff_title, &eff_artist) else {
            continue;
        };
        if cancel.load(Ordering::Acquire) {
            return None;
        }
        if let Ok(img_bytes) = http_get_bytes_with_redirects(
            &art_url,
            ARTWORK_HTTP_TIMEOUT_MS,
            MAX_HTTP_ARTWORK_BYTES,
            ARTWORK_MAX_REDIRECTS,
            true,
        ) && !img_bytes.is_empty()
            && sniff_image_format(&img_bytes).is_some()
        {
            return Some(img_bytes);
        }
    }
    None
}

struct OnlineArtworkRequest {
    title: String,
    artist: String,
    track_key: String,
    request_gen: u64,
    cover_dir: PathBuf,
    artwork: Arc<Mutex<ArtworkState>>,
    wake: Arc<WakeSignal>,
    cover_written_since_gc: Arc<AtomicBool>,
}

fn spawn_online_artwork_lookup(req: OnlineArtworkRequest) {
    let OnlineArtworkRequest {
        title,
        artist,
        track_key,
        request_gen,
        cover_dir,
        artwork,
        wake,
        cover_written_since_gc,
    } = req;
    let cancel = Arc::new(AtomicBool::new(false));
    {
        let mut guard = artwork.lock().unwrap_or_else(|e| e.into_inner());
        guard.cancel_online();
        guard.online_cancel = Some(Arc::clone(&cancel));
    }

    let _ = thread::Builder::new()
        .name("slate-itunes-art".to_string())
        .spawn(move || {
            let Some(bytes) = fetch_itunes_artwork(&title, &artist, &cancel) else {
                return;
            };
            if cancel.load(Ordering::Acquire) {
                return;
            }
            {
                let guard = artwork.lock().unwrap_or_else(|e| e.into_inner());
                if guard.generation != request_gen || guard.last_track_key != track_key {
                    return;
                }
            }
            let hash = sha256_hex(&bytes);
            let Some((path, accent, _, wrote_new)) =
                publish_and_analyze_cover(&cover_dir, &bytes, &hash, false)
            else {
                return;
            };
            if wrote_new {
                cover_written_since_gc.store(true, Ordering::Release);
            }
            let committed = {
                let mut guard = artwork.lock().unwrap_or_else(|e| e.into_inner());
                if guard.generation != request_gen || guard.last_track_key != track_key {
                    false
                } else {
                    guard.active_cover_path = Some(path);
                    guard.active_cover_accent = accent;
                    guard.online_artwork_track = track_key;
                    guard.last_cover_hash = hash;
                    guard.stale_cover_hash.clear();
                    guard.stale_cover_source_track.clear();
                    true
                }
            };
            if committed {
                wake.signal(true);
            }
        });
}

fn read_player_pref(cache_dir: &Path) -> PlayerPreference {
    let path = cache_dir.join("media_player.txt");
    match fs::read_to_string(path) {
        Ok(text) => PlayerPreference::parse(&text),
        Err(_) => PlayerPreference::default(),
    }
}

fn write_player_pref(cache_dir: &Path, pref: &PlayerPreference) -> Result<()> {
    let path = cache_dir.join("media_player.txt");
    let formatted = pref.format();
    if formatted.is_empty() {
        let _ = fs::remove_file(path);
        return Ok(());
    }
    write_bytes_atomic(&path, formatted.as_bytes())
}

fn reset_player_pref(cache_dir: &Path) -> Result<()> {
    let path = cache_dir.join("media_player.txt");
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).context("removing media_player.txt"),
    }
}

struct EnumCtx {
    pids: HashSet<u32>,
    aumid: String,
    track_title: String,
    best_main: HWND,
    best_score: i32,
    best_area: i64,
    fallback_wnd: HWND,
    fallback_area: i64,
}

unsafe extern "system" fn enum_player_windows(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: `lparam` points to the stack-allocated `EnumCtx` for the duration of `EnumWindows`.
    let ctx = unsafe { &mut *(lparam.0 as *mut EnumCtx) };
    let visible = unsafe { IsWindowVisible(hwnd).as_bool() };
    let iconic = unsafe { IsIconic(hwnd).as_bool() };
    if !visible && !iconic {
        return BOOL(1);
    }

    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if !ctx.pids.contains(&pid) {
        return BOOL(1);
    }

    let area = if !iconic {
        let mut r = RECT::default();
        if unsafe { GetWindowRect(hwnd, &mut r) }.is_err() {
            return BOOL(1);
        }
        let w = i64::from(r.right - r.left);
        let h = i64::from(r.bottom - r.top);
        if w <= 1 || h <= 1 {
            return BOOL(1);
        }
        w * h
    } else {
        100_000
    };

    let owned = unsafe { GetWindow(hwnd, GW_OWNER) }
        .map(|w| !w.0.is_null())
        .unwrap_or(false);
    let exstyle = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
    let tool = (exstyle & WS_EX_TOOLWINDOW.0) != 0;
    let text_len = unsafe { GetWindowTextLengthW(hwnd) };

    if !owned && !tool && text_len > 0 {
        let mut buf = vec![0u16; (text_len as usize + 1).min(512)];
        let copied = unsafe { GetWindowTextW(hwnd, &mut buf) };
        let title = if copied > 0 {
            String::from_utf16_lossy(&buf[..copied as usize])
        } else {
            String::new()
        };
        let score = score_focus_window(&title, &ctx.aumid, &ctx.track_title);
        if score > ctx.best_score || (score == ctx.best_score && area > ctx.best_area) {
            ctx.best_score = score;
            ctx.best_area = area;
            ctx.best_main = hwnd;
        }
    } else if area > ctx.fallback_area {
        ctx.fallback_area = area;
        ctx.fallback_wnd = hwnd;
    }

    BOOL(1)
}

fn find_matching_pids(candidates: &[String]) -> HashSet<u32> {
    let mut pids = HashSet::new();
    if candidates.is_empty() {
        return pids;
    }
    let Ok(raw_snap) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return pids;
    };
    let snap = OwnedHandle(raw_snap);
    if !snap.is_valid() {
        return pids;
    }
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    if unsafe { Process32FirstW(snap.0, &mut entry) }.is_ok() {
        loop {
            let exe = utf16_nul_to_string(&entry.szExeFile);
            let stem = exe
                .strip_suffix(".exe")
                .or_else(|| exe.strip_suffix(".EXE"))
                .unwrap_or(&exe);
            if candidates.iter().any(|c| c.eq_ignore_ascii_case(stem)) {
                pids.insert(entry.th32ProcessID);
            }
            if unsafe { Process32NextW(snap.0, &mut entry) }.is_err() {
                break;
            }
        }
    }
    pids
}

fn focus_player_window(aumid: &str, track_title: &str) -> bool {
    let trimmed = aumid.trim();
    if trimmed.is_empty() {
        return false;
    }
    let candidates = candidate_process_names(trimmed);
    let pids = find_matching_pids(&candidates);

    if !pids.is_empty() {
        let mut ctx = EnumCtx {
            pids,
            aumid: trimmed.to_string(),
            track_title: track_title.to_string(),
            best_main: HWND(std::ptr::null_mut()),
            best_score: -1,
            best_area: -1,
            fallback_wnd: HWND(std::ptr::null_mut()),
            fallback_area: -1,
        };
        // SAFETY: `ctx` outlives `EnumWindows`.
        let _ = unsafe { EnumWindows(Some(enum_player_windows), LPARAM((&raw mut ctx) as isize)) };
        let target = if !ctx.best_main.0.is_null() {
            ctx.best_main
        } else {
            ctx.fallback_wnd
        };
        if !target.0.is_null() {
            // SAFETY: valid top-level HWND returned by `EnumWindows`.
            unsafe {
                let _ = AllowSetForegroundWindow(u32::MAX);
                if IsIconic(target).as_bool() {
                    let _ = ShowWindow(target, SW_RESTORE);
                }
                let _ = BringWindowToTop(target);
                let _ = SetForegroundWindow(target);
            }
            return true;
        }
    }

    if is_safe_uwp_aumid(trimmed) {
        return crate::launcher::launch_app_or_uri(
            "explorer.exe",
            Some(&format!("shell:AppsFolder\\{trimmed}")),
            None,
        )
        .is_ok();
    }

    false
}

fn now_filetime_100ns() -> i64 {
    let unix_100ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| (d.as_nanos() / 100) as i64)
        .unwrap_or(0);
    unix_100ns.saturating_add(FILETIME_UNIX_DIFF_100NS)
}

fn select_best_session(
    mgr: &GlobalSystemMediaTransportControlsSessionManager,
    pref: &PlayerPreference,
) -> (
    Option<GlobalSystemMediaTransportControlsSession>,
    Vec<MediaSessionInfo>,
    Vec<GlobalSystemMediaTransportControlsSession>,
) {
    let current_id = mgr
        .GetCurrentSession()
        .ok()
        .and_then(|s| s.SourceAppUserModelId().ok())
        .map(|h| h.to_string())
        .unwrap_or_default();

    let mut raw_sessions = Vec::new();
    let mut infos = Vec::new();

    if let Ok(list) = mgr.GetSessions() {
        let count = list.Size().unwrap_or(0);
        for i in 0..count {
            if let Ok(s) = list.GetAt(i) {
                let id = s
                    .SourceAppUserModelId()
                    .map(|h| h.to_string().trim().to_string())
                    .unwrap_or_default();
                let playing = s
                    .GetPlaybackInfo()
                    .and_then(|pb| pb.PlaybackStatus())
                    .map(|st| st == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing)
                    .unwrap_or(false);
                infos.push(MediaSessionInfo {
                    friendly_name: clean_media_text(&friendly_player_name(&id), &id),
                    is_music: is_music_app(&id),
                    is_current: !current_id.is_empty() && id.eq_ignore_ascii_case(&current_id),
                    playing,
                    id,
                });
                raw_sessions.push(s);
            }
        }
    }

    if raw_sessions.is_empty() {
        if let Ok(cur) = mgr.GetCurrentSession() {
            let id = cur
                .SourceAppUserModelId()
                .map(|h| h.to_string().trim().to_string())
                .unwrap_or_default();
            let playing = cur
                .GetPlaybackInfo()
                .and_then(|pb| pb.PlaybackStatus())
                .map(|st| st == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing)
                .unwrap_or(false);
            infos.push(MediaSessionInfo {
                friendly_name: clean_media_text(&friendly_player_name(&id), &id),
                is_music: is_music_app(&id),
                is_current: true,
                playing,
                id,
            });
            raw_sessions.push(cur);
        } else {
            return (None, infos, raw_sessions);
        }
    }

    let best_idx = choose_session_index(&infos, pref).unwrap_or(0);
    let selected = raw_sessions.get(best_idx).cloned();
    (selected, infos, raw_sessions)
}

fn dedup_session_infos(all: &[MediaSessionInfo]) -> Vec<MediaSessionInfo> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for info in all {
        if out.len() >= MAX_SESSION_LIST_ENTRIES {
            break;
        }
        if info.id.is_empty() {
            continue;
        }
        let key = info.id.to_ascii_lowercase();
        if seen.insert(key) {
            out.push(info.clone());
        }
    }
    out
}

enum WorkerCmd {
    Command(MediaCommand),
    Shutdown,
}

/// Safe handle to the dedicated WinRT MTA media & artwork worker thread.
pub struct MediaEngine {
    cmd_tx: Sender<WorkerCmd>,
    wake: Arc<WakeSignal>,
    events_rx: Receiver<MediaSnapshot>,
    snapshot: Arc<Mutex<MediaSnapshot>>,
    thread: Option<JoinHandle<()>>,
}

impl MediaEngine {
    pub fn start(cache_dir: PathBuf) -> Self {
        Self::start_with_visibility(
            cache_dir,
            Arc::new(AtomicU32::new(CardVisibilityMask::ALL_ACTIVE)),
        )
    }

    pub fn start_with_visibility(cache_dir: PathBuf, visibility: Arc<AtomicU32>) -> Self {
        let (cmd_tx, cmd_rx) = bounded::<WorkerCmd>(32);
        let (events_tx, events_rx) = bounded::<MediaSnapshot>(32);
        let wake = Arc::new(WakeSignal::new());
        let snapshot = Arc::new(Mutex::new(MediaSnapshot::no_track()));

        let w_wake = Arc::clone(&wake);
        let w_snap = Arc::clone(&snapshot);
        let thread = thread::Builder::new()
            .name("slate-winrt-smtc".to_string())
            .spawn(move || {
                media_worker(cache_dir, cmd_rx, w_wake, events_tx, w_snap, visibility);
            })
            .expect("failed to spawn slate-winrt-smtc thread");

        Self {
            cmd_tx,
            wake,
            events_rx,
            snapshot,
            thread: Some(thread),
        }
    }

    pub fn snapshot(&self) -> MediaSnapshot {
        self.snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn events(&self) -> &Receiver<MediaSnapshot> {
        &self.events_rx
    }

    pub fn send_command(&self, cmd: MediaCommand) {
        let _ = self.cmd_tx.try_send(WorkerCmd::Command(cmd));
        self.wake.signal(true);
    }

    /// Wakes `media_worker` immediately (e.g. when `show_now_playing` or `media_cover_accent` turns on).
    pub fn wake(&self) {
        self.wake.signal(true);
    }
}

impl Drop for MediaEngine {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(WorkerCmd::Shutdown);
        self.wake.signal(true);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn read_shuffle_active(
    pb_info: Option<&windows::Media::Control::GlobalSystemMediaTransportControlsSessionPlaybackInfo>,
) -> bool {
    pb_info
        .and_then(|pb| pb.IsShuffleActive().ok())
        .and_then(|r| r.Value().ok())
        .unwrap_or(false)
}

fn read_repeat_mode(
    pb_info: Option<&windows::Media::Control::GlobalSystemMediaTransportControlsSessionPlaybackInfo>,
) -> RepeatMode {
    pb_info
        .and_then(|pb| pb.AutoRepeatMode().ok())
        .and_then(|r| r.Value().ok())
        .map(|m| match m {
            MediaPlaybackAutoRepeatMode::Track => RepeatMode::Track,
            MediaPlaybackAutoRepeatMode::List => RepeatMode::List,
            _ => RepeatMode::Off,
        })
        .unwrap_or(RepeatMode::Off)
}

fn execute_media_command(
    cmd: MediaCommand,
    mgr: Option<&GlobalSystemMediaTransportControlsSessionManager>,
    cache_dir: &Path,
    pref: &mut PlayerPreference,
    artwork: &Arc<Mutex<ArtworkState>>,
) -> bool {
    if matches!(cmd, MediaCommand::RefetchCover) {
        artwork.lock().unwrap_or_else(|e| e.into_inner()).invalidate();
        return false;
    }
    if matches!(cmd, MediaCommand::ResetPlayer) {
        let _ = reset_player_pref(cache_dir);
        *pref = PlayerPreference::default();
        return false;
    }

    let Some(mgr) = mgr else {
        return false;
    };
    let (Some(session), infos, raw_sessions) = select_best_session(mgr, pref) else {
        return false;
    };
    let active_id = session
        .SourceAppUserModelId()
        .map(|h| h.to_string())
        .unwrap_or_default();

    let mut poll_state_change = false;
    match cmd {
        MediaCommand::PlayPause => {
            if let Ok(op) = session.TryTogglePlayPauseAsync() {
                let _ = await_op(&op, SMTC_ASYNC_TIMEOUT);
            }
        }
        MediaCommand::Next => {
            if let Ok(op) = session.TrySkipNextAsync() {
                let _ = await_op(&op, SMTC_ASYNC_TIMEOUT);
            }
        }
        MediaCommand::Prev => {
            if let Ok(op) = session.TrySkipPreviousAsync() {
                let _ = await_op(&op, SMTC_ASYNC_TIMEOUT);
            }
        }
        MediaCommand::SeekPercent(pct) => {
            if let Ok(tl) = session.GetTimelineProperties()
                && let (Ok(start), Ok(end)) = (tl.StartTime(), tl.EndTime())
                && end.Duration > start.Duration
            {
                let target_ticks = calculate_seek_ticks(start.Duration, end.Duration, pct);
                if let Ok(op) = session.TryChangePlaybackPositionAsync(target_ticks) {
                    let _ = await_op(&op, SMTC_ASYNC_TIMEOUT);
                }
            }
        }
        MediaCommand::ToggleShuffle => {
            let pb = session.GetPlaybackInfo().ok();
            let next_shuffle = !read_shuffle_active(pb.as_ref());
            match session.TryChangeShuffleActiveAsync(next_shuffle) {
                Ok(op) => match await_op(&op, SMTC_ASYNC_TIMEOUT) {
                    Ok(true) => poll_state_change = true,
                    Ok(false) => {
                        eprintln!("[media] ToggleShuffle({next_shuffle}) rejected by '{active_id}'");
                    }
                    Err(err) => {
                        eprintln!("[media] ToggleShuffle({next_shuffle}) failed for '{active_id}': {err:#}");
                    }
                },
                Err(err) => {
                    eprintln!("[media] TryChangeShuffleActiveAsync failed for '{active_id}': {err:#}");
                }
            }
        }
        MediaCommand::CycleRepeat => {
            let pb = session.GetPlaybackInfo().ok();
            let current = read_repeat_mode(pb.as_ref());
            let next_repeat = current.next();
            let next_mode = match next_repeat {
                RepeatMode::List => MediaPlaybackAutoRepeatMode::List,
                RepeatMode::Track => MediaPlaybackAutoRepeatMode::Track,
                RepeatMode::Off => MediaPlaybackAutoRepeatMode::None,
            };
            match session.TryChangeAutoRepeatModeAsync(next_mode) {
                Ok(op) => match await_op(&op, SMTC_ASYNC_TIMEOUT) {
                    Ok(true) => poll_state_change = true,
                    Ok(false) => {
                        eprintln!("[media] CycleRepeat({next_repeat:?}) rejected by '{active_id}'");
                    }
                    Err(err) => {
                        eprintln!("[media] CycleRepeat({next_repeat:?}) failed for '{active_id}': {err:#}");
                    }
                },
                Err(err) => {
                    eprintln!("[media] TryChangeAutoRepeatModeAsync failed for '{active_id}': {err:#}");
                }
            }
        }
        MediaCommand::NextPlayer => {
            if raw_sessions.len() > 1
                && let Some(pos) = infos
                    .iter()
                    .position(|s| s.id.eq_ignore_ascii_case(&active_id))
            {
                let next = &infos[(pos + 1) % infos.len()];
                let updated = PlayerPreference {
                    id: next.id.clone(),
                    locked: pref.locked,
                };
                if write_player_pref(cache_dir, &updated).is_ok() {
                    *pref = updated;
                }
            }
        }
        MediaCommand::SelectPlayer(target_id) => {
            let trimmed = target_id.trim();
            if !trimmed.is_empty()
                && infos.iter().any(|s| s.id.eq_ignore_ascii_case(trimmed))
            {
                let matched_id = infos
                    .iter()
                    .find(|s| s.id.eq_ignore_ascii_case(trimmed))
                    .map(|s| s.id.clone())
                    .unwrap_or_else(|| trimmed.to_string());
                let updated = PlayerPreference {
                    id: matched_id,
                    locked: pref.locked,
                };
                if write_player_pref(cache_dir, &updated).is_ok() {
                    *pref = updated;
                }
            }
        }
        MediaCommand::ToggleLockPlayer => {
            let next_lock = !(pref.locked && pref.id.eq_ignore_ascii_case(&active_id));
            let updated = PlayerPreference {
                id: active_id,
                locked: next_lock,
            };
            if write_player_pref(cache_dir, &updated).is_ok() {
                *pref = updated;
            }
        }
        MediaCommand::FocusPlayer => {
            let title = session
                .TryGetMediaPropertiesAsync()
                .ok()
                .and_then(|op| await_op(&op, SMTC_ASYNC_TIMEOUT).ok())
                .and_then(|p| p.Title().ok())
                .map(|h| clean_media_text(&h.to_string(), ""))
                .unwrap_or_default();
            let _ = focus_player_window(&active_id, &title);
        }
        MediaCommand::RefetchCover | MediaCommand::ResetPlayer => unreachable!(),
    }
    poll_state_change
}

#[derive(Clone, Copy)]
struct SnapshotContext<'a> {
    artwork: &'a Arc<Mutex<ArtworkState>>,
    artwork_version: &'a Arc<AtomicU64>,
    cover_dir: &'a Path,
    wake: &'a Arc<WakeSignal>,
    cover_written_since_gc: &'a Arc<AtomicBool>,
    clock_start: Instant,
}

fn build_snapshot(
    mgr: &GlobalSystemMediaTransportControlsSessionManager,
    pref: &PlayerPreference,
    session_guard: &mut Option<SessionEventGuard>,
    ctx: SnapshotContext<'_>,
) -> Result<MediaSnapshot> {
    let SnapshotContext {
        artwork,
        artwork_version,
        cover_dir,
        wake,
        cover_written_since_gc,
        clock_start,
    } = ctx;
    let (selected, all_infos, _) = select_best_session(mgr, pref);
    let Some(session) = selected else {
        if session_guard.is_some() {
            *session_guard = None;
            artwork
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .reset_for_session_change();
        }
        return Ok(MediaSnapshot::no_track());
    };

    let player_id = session
        .SourceAppUserModelId()
        .map(|h| h.to_string())
        .unwrap_or_default();

    let needs_reattach = session_guard
        .as_ref()
        .map(|g| !g.id.eq_ignore_ascii_case(&player_id))
        .unwrap_or(true);
    if needs_reattach {
        *session_guard = None;
        artwork
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reset_for_session_change();
        *session_guard = Some(SessionEventGuard::attach(
            session.clone(),
            player_id.clone(),
            wake,
            artwork_version,
        ));
    }

    let props_op = session
        .TryGetMediaPropertiesAsync()
        .context("TryGetMediaPropertiesAsync")?;
    let props = await_op(&props_op, SMTC_ASYNC_TIMEOUT).ok();

    let title = props
        .as_ref()
        .and_then(|p| p.Title().ok())
        .map(|h| clean_media_text(&h.to_string(), "No Track Playing"))
        .unwrap_or_else(|| "No Track Playing".to_string());
    let artist = props
        .as_ref()
        .and_then(|p| p.Artist().ok())
        .map(|h| clean_media_text(&h.to_string(), "Unknown Artist"))
        .unwrap_or_else(|| "Unknown Artist".to_string());
    let album_raw = props
        .as_ref()
        .and_then(|p| p.AlbumTitle().ok())
        .map(|h| h.to_string().trim().to_string())
        .unwrap_or_default();
    let album = clean_media_text(&album_raw, "");

    let track_key = format!("{player_id}\t{title}\t{artist}\t{album_raw}");
    {
        artwork
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .update_track_identity(&track_key, &title, &album_raw);
    }

    let pb_info = session.GetPlaybackInfo().ok();
    let state = pb_info
        .as_ref()
        .and_then(|pb| pb.PlaybackStatus().ok())
        .map(|st| match st {
            GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing => {
                PlaybackState::Playing
            }
            GlobalSystemMediaTransportControlsSessionPlaybackStatus::Paused => {
                PlaybackState::Paused
            }
            _ => PlaybackState::Stopped,
        })
        .unwrap_or(PlaybackState::Stopped);

    let (position_ms, duration_ms, progress_pct) = {
        let mut cached_dur = artwork
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last_duration_ms;
        if let Ok(tl) = session.GetTimelineProperties() {
            let start_ticks = tl.StartTime().map(|t| t.Duration).unwrap_or(0).max(0);
            let raw_end_ticks = tl.EndTime().map(|t| t.Duration).unwrap_or(0).max(0);
            let max_seek_ticks = tl.MaxSeekTime().map(|t| t.Duration).unwrap_or(0).max(0);
            let end_ticks = if raw_end_ticks > start_ticks {
                raw_end_ticks
            } else if max_seek_ticks > start_ticks {
                max_seek_ticks
            } else if cached_dur > 0 {
                start_ticks.saturating_add((cached_dur as i64).saturating_mul(10_000))
            } else {
                raw_end_ticks
            };
            let start_ms = (start_ticks / 10_000) as u64;
            let end_ms = (end_ticks / 10_000) as u64;
            let raw_pos_ms = (tl.Position().map(|t| t.Duration).unwrap_or(0).max(0) / 10_000) as u64;
            let elapsed_ms = tl.LastUpdatedTime().ok().and_then(|dt| {
                let now_ft = now_filetime_100ns();
                if dt.UniversalTime > 0 && now_ft > dt.UniversalTime {
                    Some(((now_ft - dt.UniversalTime) / 10_000) as u64)
                } else {
                    None
                }
            });
            let (pos, dur, pct) = interpolate_position_ms(
                raw_pos_ms,
                start_ms,
                end_ms,
                state,
                elapsed_ms,
                PLAYER_POSITION_LEAD_MS,
            );
            if dur > 0 {
                cached_dur = dur;
                artwork
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .last_duration_ms = dur;
            }
            (pos, dur.max(cached_dur), pct)
        } else {
            (0, cached_dur, 0)
        }
    };
    wake.tl_duration_missing.store(
        state == PlaybackState::Playing && duration_ms == 0,
        Ordering::Release,
    );

    let controls = pb_info.as_ref().and_then(|pb| pb.Controls().ok());
    let caps = MediaControlsCaps {
        previous: controls
            .as_ref()
            .and_then(|c| c.IsPreviousEnabled().ok())
            .unwrap_or(false),
        play_pause: controls
            .as_ref()
            .and_then(|c| c.IsPlayPauseToggleEnabled().ok())
            .unwrap_or(false),
        next: controls
            .as_ref()
            .and_then(|c| c.IsNextEnabled().ok())
            .unwrap_or(false),
        seek: controls
            .as_ref()
            .and_then(|c| c.IsPlaybackPositionEnabled().ok())
            .unwrap_or(false)
            && duration_ms > 0,
        shuffle: controls
            .as_ref()
            .and_then(|c| c.IsShuffleEnabled().ok())
            .unwrap_or(false),
        repeat: controls
            .as_ref()
            .and_then(|c| c.IsRepeatEnabled().ok())
            .unwrap_or(false),
    };
    let shuffle = read_shuffle_active(pb_info.as_ref());
    let repeat = read_repeat_mode(pb_info.as_ref());

    // Artwork extraction & iTunes fallback.
    let now_secs = clock_start.elapsed().as_secs_f64();
    let av = artwork_version.load(Ordering::Acquire);
    let cover_key = format!("{player_id}\n{title}\n{artist}\n{album_raw}\n{duration_ms}");
    let is_browser = is_browser_player(&player_id);

    let (should_check, need_smtc_read, req_gen) = {
        let mut guard = artwork.lock().unwrap_or_else(|e| e.into_inner());
        let due = guard.schedule.due(&cover_key, av, now_secs);
        let need_read = if due && title != "No Track Playing" {
            let has_valid =
                guard.active_cover_path.is_some() && guard.stale_cover_hash.is_empty();
            let skip_steady = has_valid && !guard.schedule.in_retry_window(now_secs);
            !skip_steady
                && (track_key != guard.online_artwork_track || guard.active_cover_path.is_none())
        } else {
            false
        };
        if due && title == "No Track Playing" {
            guard.active_cover_path = None;
            guard.active_cover_accent = None;
            guard.schedule.attempted(now_secs);
        }
        (due, need_read, guard.generation)
    };

    if should_check && need_smtc_read {
        let smtc_bytes = props
            .as_ref()
            .and_then(|p| p.Thumbnail().ok())
            .and_then(|thumb| read_smtc_thumbnail_bytes(&thumb));

        let mut published: Option<(PathBuf, Option<[u8; 3]>, bool, String)> = None;
        let mut is_stale = false;

        if let Some(ref bytes) = smtc_bytes
            && !bytes.is_empty()
        {
            let hash = sha256_hex(bytes);
            let unchanged_valid = {
                let guard = artwork.lock().unwrap_or_else(|e| e.into_inner());
                is_stale = !guard.stale_cover_hash.is_empty()
                    && hash.eq_ignore_ascii_case(&guard.stale_cover_hash);
                !is_stale
                    && guard.active_cover_path.is_some()
                    && hash.eq_ignore_ascii_case(&guard.last_cover_hash)
            };
            if !is_stale
                && !unchanged_valid
                && let Some((path, accent, high_res, wrote_new)) =
                    publish_and_analyze_cover(cover_dir, bytes, &hash, is_browser)
            {
                if wrote_new {
                    cover_written_since_gc.store(true, Ordering::Release);
                }
                published = Some((path, accent, high_res, hash));
            }
        }

        let mut guard = artwork.lock().unwrap_or_else(|e| e.into_inner());
        if guard.generation == req_gen && guard.last_track_key == track_key {
            if track_key != guard.online_artwork_track || guard.active_cover_path.is_none() {
                if smtc_bytes.is_some() {
                    if is_stale {
                        guard.active_cover_path = None;
                        guard.active_cover_accent = None;
                    } else if let Some((path, accent, high_res, hash)) = published {
                        guard.active_cover_path = Some(path);
                        guard.active_cover_accent = accent;
                        guard.last_cover_hash = hash;
                        guard.stale_cover_hash.clear();
                        guard.stale_cover_source_track.clear();
                        if is_browser && high_res {
                            guard.online_lookup_key = track_key.clone();
                        }
                    }
                } else {
                    guard.active_cover_path = None;
                    guard.active_cover_accent = None;
                }
            }
            guard.schedule.attempted(now_secs);
        }
    } else if should_check && title != "No Track Playing" {
        artwork
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .schedule
            .attempted(now_secs);
    }

    let (cover_path, cover_accent, trigger_online, online_gen) = {
        let mut guard = artwork.lock().unwrap_or_else(|e| e.into_inner());
        let trigger = title != "No Track Playing"
            && (guard.active_cover_path.is_none() || is_browser)
            && track_key != guard.online_lookup_key;
        if trigger {
            guard.online_lookup_key = track_key.clone();
        }
        (
            guard.active_cover_path.clone(),
            guard.active_cover_accent,
            trigger,
            guard.generation,
        )
    };

    if trigger_online {
        spawn_online_artwork_lookup(OnlineArtworkRequest {
            title: title.clone(),
            artist: artist.clone(),
            track_key,
            request_gen: online_gen,
            cover_dir: cover_dir.to_path_buf(),
            artwork: Arc::clone(artwork),
            wake: Arc::clone(wake),
            cover_written_since_gc: Arc::clone(cover_written_since_gc),
        });
    }

    let locked = pref.locked && !pref.id.is_empty() && pref.id.eq_ignore_ascii_case(&player_id);
    let player_clean = clean_media_text(&player_id, "Media player");
    let player_name = clean_media_text(&friendly_player_name(&player_id), &player_clean);

    Ok(MediaSnapshot {
        title,
        artist,
        album,
        state,
        position_ms,
        duration_ms,
        progress_pct,
        cover_path,
        cover_accent,
        player_id: player_clean,
        player_name,
        locked,
        session_count: all_infos.len(),
        sessions: dedup_session_infos(&all_infos),
        caps,
        can_shuffle: caps.shuffle,
        can_repeat: caps.repeat,
        shuffle,
        repeat,
    })
}

fn media_worker(
    cache_dir: PathBuf,
    cmd_rx: Receiver<WorkerCmd>,
    wake: Arc<WakeSignal>,
    events_tx: Sender<MediaSnapshot>,
    shared: Arc<Mutex<MediaSnapshot>>,
    visibility: Arc<AtomicU32>,
) {
    // `_ro` declared first so it drops LAST after every WinRT object and event guard.
    let _ro = RoInitGuard::init_mta();

    let cover_dir = cache_dir.join("Covers");
    let _ = fs::create_dir_all(&cover_dir);

    let mut pref = read_player_pref(&cache_dir);
    let artwork = Arc::new(Mutex::new(ArtworkState::default()));
    let artwork_version = Arc::new(AtomicU64::new(0));
    let cover_written_since_gc = Arc::new(AtomicBool::new(cover_dir_has_any_cover(&cover_dir)));
    let clock_start = Instant::now();
    let mut next_gc = Instant::now() + COVER_GC_INTERVAL;

    let mut mgr_guard: Option<ManagerEventGuard> = None;
    let mut session_guard: Option<SessionEventGuard> = None;
    let mut last_published: Option<MediaSnapshot> = None;
    let mut follow_up = false;
    let mut state_poll_retries: u8 = 0;

    loop {
        let mut shutdown = false;
        let mut cmd_requested_state_poll = false;
        let prev_shuf_rep = last_published.as_ref().map(|s| (s.shuffle, s.repeat));
        while let Ok(msg) = cmd_rx.try_recv() {
            match msg {
                WorkerCmd::Shutdown => {
                    shutdown = true;
                    break;
                }
                WorkerCmd::Command(cmd) => {
                    if execute_media_command(
                        cmd,
                        mgr_guard.as_ref().map(|g| &g.mgr),
                        &cache_dir,
                        &mut pref,
                        &artwork,
                    ) {
                        cmd_requested_state_poll = true;
                    }
                    follow_up = true;
                }
            }
        }
        if shutdown {
            break;
        }

        // Park with 0 wakeups/sec when both `NowPlaying` card and `media_cover_accent` are off.
        let media_active =
            CardVisibilityMask::from_bits(visibility.load(Ordering::Acquire)).media_worker_active();
        if !media_active {
            artwork.lock().unwrap_or_else(|e| e.into_inner()).cancel_online();
            session_guard = None;
            mgr_guard = None;
            follow_up = false;
            state_poll_retries = 0;
            let _ = wake.wait_parked();
            continue;
        }

        if cmd_requested_state_poll {
            state_poll_retries = 4;
        }

        if mgr_guard.is_none()
            && let Ok(op) = GlobalSystemMediaTransportControlsSessionManager::RequestAsync()
            && let Ok(mgr) = await_op(&op, SMTC_ASYNC_TIMEOUT)
        {
            mgr_guard = Some(ManagerEventGuard::attach(mgr, &wake));
        }

        let snap = if let Some(ref mg) = mgr_guard {
            let snapshot_ctx = SnapshotContext {
                artwork: &artwork,
                artwork_version: &artwork_version,
                cover_dir: &cover_dir,
                wake: &wake,
                cover_written_since_gc: &cover_written_since_gc,
                clock_start,
            };
            match build_snapshot(&mg.mgr, &pref, &mut session_guard, snapshot_ctx) {
                Ok(s) => s,
                Err(_) => {
                    session_guard = None;
                    mgr_guard = None;
                    artwork
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .reset_for_session_change();
                    MediaSnapshot::no_track()
                }
            }
        } else {
            MediaSnapshot::no_track()
        };

        let is_playing = snap.state == PlaybackState::Playing;
        let missing_duration = is_playing && snap.duration_ms == 0;
        let session_count = snap.session_count;
        let cur_shuf_rep = (snap.shuffle, snap.repeat);
        if state_poll_retries > 0 {
            if prev_shuf_rep.is_some_and(|prev| prev != cur_shuf_rep) {
                state_poll_retries = 0;
            } else {
                state_poll_retries = state_poll_retries.saturating_sub(1);
            }
        }
        if last_published.as_ref() != Some(&snap) {
            *shared.lock().unwrap_or_else(|e| e.into_inner()) = snap.clone();
            if events_tx.try_send(snap.clone()).is_ok() {
                last_published = Some(snap);
            }
        }

        if Instant::now() >= next_gc {
            next_gc = Instant::now() + COVER_GC_INTERVAL;
            if cover_written_since_gc.swap(false, Ordering::AcqRel) {
                let active = artwork
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .active_cover_path
                    .clone();
                let _ = gc_cover_cache(&cover_dir, active.as_deref(), SystemTime::now());
            }
        }

        let delay = if state_poll_retries > 0 {
            Duration::from_millis(100)
        } else if follow_up {
            Duration::from_millis(150)
        } else if missing_duration {
            Duration::from_millis(500)
        } else if is_playing {
            Duration::from_millis(1000)
        } else if session_count == 0 {
            // Rely on `SessionsChanged` / `CurrentSessionChanged` callbacks for instant wake.
            Duration::from_secs(10)
        } else {
            Duration::from_millis(2000)
        };
        follow_up = wake.wait_timeout(delay);
    }

    artwork.lock().unwrap_or_else(|e| e.into_inner()).cancel_online();
    drop(session_guard);
    drop(mgr_guard);
}
