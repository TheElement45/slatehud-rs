//! Native 128 px ARGB PNG icon extractor replacing legacy `IconExport.cs`.
//! All GDI / Shell / COM icon resources are wrapped in strict RAII `Drop` guards.

use std::collections::HashSet;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context as _, Result, bail};
use image::imageops::FilterType;
use image::{ImageFormat, RgbaImage};
use slate_core::write_bytes_atomic;
use windows::Win32::Foundation::{HWND, LPARAM, SIZE, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC,
    DeleteObject, GetDIBits, GetObjectW, HBITMAP, HDC, HGDIOBJ,
};
use windows::Win32::Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    IShellItemImageFactory, SHCreateItemFromParsingName, SHDefExtractIconW, SHFILEINFOW,
    SHGFI_ICON, SHGFI_LARGEICON, SHGFI_PIDL, SHGetFileInfoW, SHParseDisplayName,
    SIIGBF_BIGGERSIZEOK, SIIGBF_ICONONLY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyIcon, GetIconInfo, GetSystemMetrics, HICON, ICON_BIG, ICON_SMALL, ICONINFO,
    IDI_APPLICATION, IMAGE_ICON, IsIconic, IsWindow, LR_DEFAULTCOLOR, LoadIconW, LoadImageW,
    SM_CXICON, SM_CXSMICON, SM_CYICON, SM_CYSMICON, SW_RESTORE, SendMessageW,
    SetForegroundWindow, ShowWindow, WM_SETICON,
};
use windows::core::{BOOL, HSTRING, PCWSTR};

use crate::ComInitGuard;

pub const ICON_SIZE_PX: u32 = 128;
pub const ICON_CACHE_GC_MAX_AGE_SECS: u64 = 300; // 5 minutes
/// Win32 resource ID matching `IDI_APP_ICON` in `assets/slatehud.rc`.
pub const APP_ICON_RESOURCE_ID: u16 = 1;

/// RAII wrapper for owned Win32 `HICON` handles (`DestroyIcon`).
pub struct OwnedHIcon(pub(crate) HICON);

impl OwnedHIcon {
    pub fn is_valid(&self) -> bool {
        !self.0.0.is_null()
    }

    pub(crate) fn raw(&self) -> HICON {
        self.0
    }
}

/// Loads `IDI_APP_ICON` from the current executable's embedded resources at `(width, height)`.
/// Returns `None` cleanly if the resource is absent (e.g. unit-test binaries).
pub fn load_embedded_icon(width: i32, height: i32) -> Option<OwnedHIcon> {
    // SAFETY: querying the current executable module handle (never freed).
    let hmod = unsafe { GetModuleHandleW(None) }.ok()?;
    let res = PCWSTR(usize::from(APP_ICON_RESOURCE_ID) as *const u16);
    // SAFETY: loading an integer resource ID with `IMAGE_ICON` without `LR_SHARED`
    // returns an owned handle released by `OwnedHIcon::drop`.
    let handle = unsafe {
        LoadImageW(
            Some(hmod.into()),
            res,
            IMAGE_ICON,
            width.max(16),
            height.max(16),
            LR_DEFAULTCOLOR,
        )
    }
    .ok()?;
    let hicon = HICON(handle.0);
    (!hicon.0.is_null()).then_some(OwnedHIcon(hicon))
}

/// RAII guard keeping per-window `ICON_BIG` / `ICON_SMALL` handles alive until the window closes.
pub struct WindowIconGuard {
    hwnd: isize,
    _big: Option<OwnedHIcon>,
    _small: Option<OwnedHIcon>,
}

impl Drop for WindowIconGuard {
    fn drop(&mut self) {
        if self.hwnd != 0 {
            let hwnd = HWND(self.hwnd as *mut std::ffi::c_void);
            // SAFETY: clear `WM_SETICON` references before `DestroyIcon` runs on `_big`/`_small`.
            if unsafe { IsWindow(Some(hwnd)) }.as_bool() {
                unsafe {
                    let _ = SendMessageW(hwnd, WM_SETICON, Some(WPARAM(ICON_BIG as usize)), Some(LPARAM(0)));
                    let _ = SendMessageW(hwnd, WM_SETICON, Some(WPARAM(ICON_SMALL as usize)), Some(LPARAM(0)));
                }
            }
        }
    }
}

/// Applies the embedded `IDI_APP_ICON` (with shared `IDI_APPLICATION` fallback) to a top-level HWND.
pub fn apply_window_icon(hwnd_raw: isize) -> WindowIconGuard {
    if hwnd_raw == 0 {
        return WindowIconGuard {
            hwnd: 0,
            _big: None,
            _small: None,
        };
    }
    let hwnd = HWND(hwnd_raw as *mut std::ffi::c_void);
    // SAFETY: reading standard system icon dimensions.
    let (cx_big, cy_big, cx_sm, cy_sm) = unsafe {
        (
            GetSystemMetrics(SM_CXICON),
            GetSystemMetrics(SM_CYICON),
            GetSystemMetrics(SM_CXSMICON),
            GetSystemMetrics(SM_CYSMICON),
        )
    };
    let big = load_embedded_icon(cx_big, cy_big);
    let small = load_embedded_icon(cx_sm, cy_sm);
    let fallback = if big.is_none() || small.is_none() {
        // Shared system icon does not require DestroyIcon.
        unsafe { LoadIconW(None, IDI_APPLICATION) }.ok()
    } else {
        None
    };

    let big_h = big
        .as_ref()
        .map(OwnedHIcon::raw)
        .or(fallback)
        .unwrap_or_default();
    let small_h = small
        .as_ref()
        .map(OwnedHIcon::raw)
        .or(fallback)
        .unwrap_or_default();

    // SAFETY: sending `WM_SETICON` while keeping owned icons alive inside `WindowIconGuard`.
    unsafe {
        if !big_h.0.is_null() {
            let _ = SendMessageW(
                hwnd,
                WM_SETICON,
                Some(WPARAM(ICON_BIG as usize)),
                Some(LPARAM(big_h.0 as isize)),
            );
        }
        if !small_h.0.is_null() {
            let _ = SendMessageW(
                hwnd,
                WM_SETICON,
                Some(WPARAM(ICON_SMALL as usize)),
                Some(LPARAM(small_h.0 as isize)),
            );
        }
    }

    WindowIconGuard {
        hwnd: hwnd_raw,
        _big: big,
        _small: small,
    }
}

/// Sets native dark/light titlebar chrome (`DWMWA_USE_IMMERSIVE_DARK_MODE`).
/// Strictly titlebar color only (no acrylic/blur/backdrop attributes).
pub fn set_window_immersive_dark_mode(hwnd_raw: isize, dark: bool) {
    if hwnd_raw == 0 {
        return;
    }
    let hwnd = HWND(hwnd_raw as *mut std::ffi::c_void);
    let val = BOOL::from(dark);
    // SAFETY: standard `DWMWA_USE_IMMERSIVE_DARK_MODE` BOOL attribute query/set.
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            std::ptr::addr_of!(val).cast(),
            std::mem::size_of::<BOOL>() as u32,
        );
    }
}

/// Restores a minimized window if needed and brings it to the foreground.
pub fn bring_window_to_foreground(hwnd_raw: isize) {
    if hwnd_raw == 0 {
        return;
    }
    let hwnd = HWND(hwnd_raw as *mut std::ffi::c_void);
    // SAFETY: best-effort foreground focus on our own existing HWND.
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        let _ = SetForegroundWindow(hwnd);
    }
}

impl Drop for OwnedHIcon {
    fn drop(&mut self) {
        if self.is_valid() {
            // SAFETY: `self.0` is an owned icon returned by `SHDefExtractIconW` / `SHGetFileInfoW`.
            let _ = unsafe { DestroyIcon(self.0) };
        }
    }
}

/// RAII wrapper for owned GDI `HBITMAP` handles (`DeleteObject`).
pub(crate) struct OwnedBitmap(pub(crate) HBITMAP);

impl Drop for OwnedBitmap {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: `self.0` is an owned bitmap from `GetIconInfo`.
            let _ = unsafe { DeleteObject(HGDIOBJ(self.0.0)) };
        }
    }
}

/// RAII wrapper for owned GDI memory `HDC` handles (`DeleteDC`).
pub(crate) struct OwnedDc(pub(crate) HDC);

impl Drop for OwnedDc {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: `self.0` was created by `CreateCompatibleDC`.
            let _ = unsafe { DeleteDC(self.0) };
        }
    }
}

/// RAII wrapper for shell `ITEMIDLIST` PIDLs allocated by COM (`CoTaskMemFree`).
pub(crate) struct OwnedPidl(pub(crate) *mut ITEMIDLIST);

impl Drop for OwnedPidl {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was allocated by `SHParseDisplayName` / `SHGetSpecialFolderLocation`.
            unsafe { CoTaskMemFree(Some(self.0.cast())) };
        }
    }
}

/// Ensures `<icon_dir>/fallback.png` exists as a valid 128 px RGBA PNG.
pub fn ensure_fallback_icon(icon_dir: &Path) -> Result<PathBuf> {
    fs::create_dir_all(icon_dir)
        .with_context(|| format!("creating icon cache dir {}", icon_dir.display()))?;
    let fallback = icon_dir.join("fallback.png");
    if fallback.is_file() {
        return Ok(fallback);
    }

    // SAFETY: `LoadIconW(None, IDI_APPLICATION)` returns a shared system icon that must NOT be destroyed.
    let shared_icon = unsafe { LoadIconW(None, IDI_APPLICATION) }
        .context("LoadIconW(IDI_APPLICATION) failed")?;
    let rgba = hicon_to_rgba128(shared_icon)?;
    let png = encode_png(&rgba)?;
    write_bytes_atomic(&fallback, &png)?;
    Ok(fallback)
}

/// Extracts a 128 px ARGB PNG for `(shortcut_path, source, icon_index)` and saves atomically to `output_path`.
/// Uses `SHCreateItemFromParsingName` + `IShellItemImageFactory::GetImage` (128 px) for
/// `shell:AppsFolder\` UWP/Store entries (falling back to PIDL `SHGetFileInfoW`),
/// `SHDefExtractIconW(..., 128)` for files/DLLs/EXEs/ICOs, and `SHGetFileInfoW` on `shortcut_path` as fallback.
pub fn extract_icon_png_atomic(
    shortcut_path: Option<&Path>,
    source: &str,
    icon_index: i32,
    output_path: &Path,
) -> Result<bool> {
    let _com = ComInitGuard::init_sta();
    let src_trim = source.trim();
    if is_apps_folder_source(src_trim)
        && let Some(owned_bmp) = extract_shell_item_bitmap(src_trim)
        && let Ok(rgba) = hbitmap_to_rgba128(owned_bmp.0)
    {
        let png = encode_png(&rgba)?;
        write_bytes_atomic(output_path, &png)?;
        return Ok(true);
    }

    let icon = extract_owned_hicon(shortcut_path, src_trim, icon_index);
    let Some(owned) = icon else {
        return Ok(false);
    };
    let rgba = hicon_to_rgba128(owned.0)?;
    let png = encode_png(&rgba)?;
    write_bytes_atomic(output_path, &png)?;
    Ok(true)
}

fn is_apps_folder_source(src: &str) -> bool {
    src.get(..17)
        .is_some_and(|p| p.eq_ignore_ascii_case("shell:AppsFolder\\"))
}

fn extract_shell_item_bitmap(src_trim: &str) -> Option<OwnedBitmap> {
    let src_w = HSTRING::from(src_trim);
    // SAFETY: `ComInitGuard::init_sta()` is active on the calling thread; returned COM interface
    // releases automatically on drop.
    let factory: IShellItemImageFactory =
        unsafe { SHCreateItemFromParsingName(&src_w, None) }.ok()?;
    let target = SIZE {
        cx: ICON_SIZE_PX as i32,
        cy: ICON_SIZE_PX as i32,
    };
    for flags in [SIIGBF_ICONONLY | SIIGBF_BIGGERSIZEOK, SIIGBF_BIGGERSIZEOK] {
        // SAFETY: `GetImage` returns an owned `HBITMAP` transferred directly into `OwnedBitmap`.
        if let Ok(hbm) = unsafe { factory.GetImage(target, flags) }
            && !hbm.0.is_null()
        {
            return Some(OwnedBitmap(hbm));
        }
    }
    None
}

fn hbitmap_to_rgba128(hbm: HBITMAP) -> Result<RgbaImage> {
    // SAFETY: `hdc` is owned and released via `OwnedDc::drop`.
    let hdc = OwnedDc(unsafe { CreateCompatibleDC(None) });
    if hdc.0.0.is_null() {
        bail!("CreateCompatibleDC failed");
    }
    let (w, h) = query_bitmap_size(hbm)?;
    let mut pixels = read_bitmap_bgra_topdown(hdc.0, hbm, w, h)?;

    let mut has_alpha = false;
    let mut seems_premultiplied = true;
    for px in pixels.as_chunks_mut::<4>().0 {
        px.swap(0, 2); // BGRA -> RGBA
        let a = px[3];
        if a != 0 {
            has_alpha = true;
        }
        if px[0] > a || px[1] > a || px[2] > a {
            seems_premultiplied = false;
        }
    }

    if !has_alpha {
        for px in pixels.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
    } else if seems_premultiplied {
        for px in pixels.as_chunks_mut::<4>().0 {
            let a = u16::from(px[3]);
            if a > 0 && a < 255 {
                let half = a / 2;
                px[0] = ((u16::from(px[0]) * 255 + half) / a).min(255) as u8;
                px[1] = ((u16::from(px[1]) * 255 + half) / a).min(255) as u8;
                px[2] = ((u16::from(px[2]) * 255 + half) / a).min(255) as u8;
            }
        }
    }

    let img = RgbaImage::from_raw(w as u32, h as u32, pixels)
        .context("failed to construct RgbaImage from shell item bitmap")?;
    if img.width() == ICON_SIZE_PX && img.height() == ICON_SIZE_PX {
        Ok(img)
    } else {
        Ok(image::imageops::resize(
            &img,
            ICON_SIZE_PX,
            ICON_SIZE_PX,
            FilterType::Lanczos3,
        ))
    }
}

fn extract_owned_hicon(
    shortcut_path: Option<&Path>,
    source: &str,
    icon_index: i32,
) -> Option<OwnedHIcon> {
    let src_trim = source.trim();
    let is_apps_folder = is_apps_folder_source(src_trim);

    if is_apps_folder {
        let src_w = HSTRING::from(src_trim);
        let mut raw_pidl: *mut ITEMIDLIST = std::ptr::null_mut();
        let mut attrs = 0u32;
        // SAFETY: `raw_pidl` is immediately transferred into `OwnedPidl` on success.
        let hr = unsafe {
            SHParseDisplayName(&src_w, None, &mut raw_pidl, 0, Some(&mut attrs))
        };
        if hr.is_ok() && !raw_pidl.is_null() {
            let pidl = OwnedPidl(raw_pidl);
            let mut info = SHFILEINFOW::default();
            // SAFETY: `pidl.0` stays valid for the duration of `SHGetFileInfoW`.
            let ret = unsafe {
                SHGetFileInfoW(
                    PCWSTR(pidl.0.cast()),
                    FILE_FLAGS_AND_ATTRIBUTES(0),
                    Some(&mut info),
                    std::mem::size_of::<SHFILEINFOW>() as u32,
                    SHGFI_ICON | SHGFI_PIDL | SHGFI_LARGEICON,
                )
            };
            if ret != 0 && !info.hIcon.0.is_null() {
                return Some(OwnedHIcon(info.hIcon));
            }
        }
    } else if !src_trim.is_empty() {
        let src_w = HSTRING::from(src_trim);
        let mut large = HICON::default();
        // SAFETY: `large` is wrapped immediately into `OwnedHIcon` if non-null.
        let hr = unsafe {
            SHDefExtractIconW(
                &src_w,
                icon_index,
                0,
                Some(&mut large),
                None,
                ICON_SIZE_PX,
            )
        };
        if hr.is_ok() && !large.0.is_null() {
            return Some(OwnedHIcon(large));
        }
    }

    if let Some(sc_path) = shortcut_path
        && sc_path.exists()
    {
        let sc_w = HSTRING::from(sc_path.as_os_str());
        let mut info = SHFILEINFOW::default();
        // SAFETY: `info.hIcon` is immediately wrapped into `OwnedHIcon` if non-null.
        let ret = unsafe {
            SHGetFileInfoW(
                &sc_w,
                FILE_FLAGS_AND_ATTRIBUTES(0),
                Some(&mut info),
                std::mem::size_of::<SHFILEINFOW>() as u32,
                SHGFI_ICON | SHGFI_LARGEICON,
            )
        };
        if ret != 0 && !info.hIcon.0.is_null() {
            return Some(OwnedHIcon(info.hIcon));
        }
    }

    None
}

fn hicon_to_rgba128(hicon: HICON) -> Result<RgbaImage> {
    let mut icon_info = ICONINFO::default();
    // SAFETY: `icon_info.hbmColor` and `icon_info.hbmMask` are wrapped immediately in `OwnedBitmap`.
    unsafe { GetIconInfo(hicon, &mut icon_info) }.context("GetIconInfo failed")?;
    let hbm_color = OwnedBitmap(icon_info.hbmColor);
    let hbm_mask = OwnedBitmap(icon_info.hbmMask);

    // SAFETY: `hdc` is owned and released via `OwnedDc::drop`.
    let hdc = OwnedDc(unsafe { CreateCompatibleDC(None) });
    if hdc.0.0.is_null() {
        bail!("CreateCompatibleDC failed");
    }

    let img = if !hbm_color.0.0.is_null() {
        read_color_icon(hdc.0, hbm_color.0, hbm_mask.0)?
    } else if !hbm_mask.0.0.is_null() {
        read_mono_icon(hdc.0, hbm_mask.0)?
    } else {
        bail!("HICON has neither color nor mask bitmap");
    };

    if img.width() == ICON_SIZE_PX && img.height() == ICON_SIZE_PX {
        Ok(img)
    } else {
        Ok(image::imageops::resize(
            &img,
            ICON_SIZE_PX,
            ICON_SIZE_PX,
            FilterType::Lanczos3,
        ))
    }
}

fn read_bitmap_bgra_topdown(hdc: HDC, hbm: HBITMAP, w: i32, h: i32) -> Result<Vec<u8>> {
    if w <= 0 || h <= 0 {
        bail!("invalid icon bitmap dimensions {w}x{h}");
    }
    let mut bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h, // top-down scanlines
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut buf = vec![0u8; (w as usize) * (h as usize) * 4];
    // SAFETY: `buf` holds exactly `w * h * 4` bytes matching 32-bit `BITMAPINFO`.
    let lines = unsafe {
        GetDIBits(
            hdc,
            hbm,
            0,
            h as u32,
            Some(buf.as_mut_ptr().cast()),
            &mut bmi,
            DIB_RGB_COLORS,
        )
    };
    if lines == 0 {
        bail!("GetDIBits failed for {w}x{h} bitmap");
    }
    Ok(buf)
}

fn query_bitmap_size(hbm: HBITMAP) -> Result<(i32, i32)> {
    let mut bm = BITMAP::default();
    // SAFETY: `bm` is a properly sized stack struct.
    let n = unsafe {
        GetObjectW(
            HGDIOBJ(hbm.0),
            std::mem::size_of::<BITMAP>() as i32,
            Some((&raw mut bm).cast()),
        )
    };
    if n == 0 || bm.bmWidth <= 0 || bm.bmHeight <= 0 {
        bail!("GetObjectW failed on icon bitmap");
    }
    Ok((bm.bmWidth, bm.bmHeight))
}

fn read_color_icon(hdc: HDC, hbm_color: HBITMAP, hbm_mask: HBITMAP) -> Result<RgbaImage> {
    let (w, h) = query_bitmap_size(hbm_color)?;
    let mut pixels = read_bitmap_bgra_topdown(hdc, hbm_color, w, h)?;

    let mut has_alpha = false;
    for px in pixels.as_chunks_mut::<4>().0 {
        px.swap(0, 2); // BGRA -> RGBA
        if px[3] != 0 {
            has_alpha = true;
        }
    }

    if !has_alpha {
        if !hbm_mask.0.is_null()
            && let Ok((mw, mh)) = query_bitmap_size(hbm_mask)
            && mw == w
            && mh == h
            && let Ok(mask_bgra) = read_bitmap_bgra_topdown(hdc, hbm_mask, w, h)
        {
            for (px, mk) in pixels
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(mask_bgra.as_chunks::<4>().0)
            {
                // Monochrome AND mask expanded to 32-bit RGB: 0 = opaque, non-zero (white) = transparent.
                px[3] = if mk[0] == 0 && mk[1] == 0 && mk[2] == 0 {
                    255
                } else {
                    0
                };
            }
        } else {
            for px in pixels.as_chunks_mut::<4>().0 {
                px[3] = 255;
            }
        }
    }

    RgbaImage::from_raw(w as u32, h as u32, pixels)
        .context("failed to construct RgbaImage from icon buffer")
}

fn read_mono_icon(hdc: HDC, hbm_mask: HBITMAP) -> Result<RgbaImage> {
    let (w, full_h) = query_bitmap_size(hbm_mask)?;
    let h = full_h / 2;
    if h <= 0 {
        bail!("invalid monochrome icon mask height {full_h}");
    }
    let full = read_bitmap_bgra_topdown(hdc, hbm_mask, w, full_h)?;
    let half_bytes = (w as usize) * (h as usize) * 4;
    let and_plane = &full[..half_bytes];
    let xor_plane = &full[half_bytes..half_bytes * 2];
    let mut out = vec![0u8; half_bytes];
    for i in 0..((w as usize) * (h as usize)) {
        let base = i * 4;
        let and_white = and_plane[base] != 0;
        let xor_white = xor_plane[base] != 0;
        if and_white && !xor_white {
            // Transparent
            out[base + 3] = 0;
        } else if !and_white && xor_white {
            // White opaque
            out[base] = 255;
            out[base + 1] = 255;
            out[base + 2] = 255;
            out[base + 3] = 255;
        } else {
            // Black opaque (or invert rendered as dark glyph)
            out[base + 3] = 255;
        }
    }
    RgbaImage::from_raw(w as u32, h as u32, out)
        .context("failed to construct monochrome RgbaImage")
}

fn encode_png(image: &RgbaImage) -> Result<Vec<u8>> {
    let mut buf = Vec::with_capacity(16_384);
    image
        .write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
        .context("encoding 128px PNG icon")?;
    Ok(buf)
}

/// Deletes stale unreferenced `<64-hex>.png` icon files older than `max_age` (default 5 min),
/// always retaining `fallback.png` and every filename in `active_filenames`.
pub fn gc_icon_cache(icon_dir: &Path, active_filenames: &HashSet<String>, max_age: Duration) -> usize {
    let Ok(read_dir) = fs::read_dir(icon_dir) else {
        return 0;
    };
    let now = SystemTime::now();
    let mut deleted = 0usize;

    for entry in read_dir.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if name.eq_ignore_ascii_case("fallback.png") {
            continue;
        }
        if !is_sha256_png_name(name) {
            continue;
        }
        if active_filenames.contains(&name.to_ascii_lowercase()) {
            continue;
        }
        let modified = entry.metadata().ok().and_then(|m| m.modified().ok());
        let is_old = modified
            .and_then(|m| now.duration_since(m).ok())
            .is_some_and(|age| age > max_age);
        if is_old && fs::remove_file(&path).is_ok() {
            deleted += 1;
        }
    }
    deleted
}

fn is_sha256_png_name(name: &str) -> bool {
    name.is_ascii()
        && name.len() == 68
        && name[64..].eq_ignore_ascii_case(".png")
        && name[..64].bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_sha256_png_name_handles_68_byte_non_ascii_without_panicking() {
        // 2 + 21*3 + 3 = 68 bytes with byte index 64 falling inside the 21st CJK character.
        let non_ascii = format!("aa{}png", "中".repeat(21));
        assert_eq!(non_ascii.len(), 68);
        assert!(!non_ascii.is_char_boundary(64));
        assert!(!is_sha256_png_name(&non_ascii));

        let valid = format!("{}.png", "a1b2c3d4".repeat(8));
        assert!(is_sha256_png_name(&valid));
        assert!(!is_sha256_png_name("fallback.png"));
    }
}
