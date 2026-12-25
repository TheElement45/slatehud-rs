//! Safe RAII Win32 UTF-16 clipboard writer (`OpenClipboard` / `CloseClipboard`).

use anyhow::{Context as _, Result, bail};
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};

const CF_UNICODETEXT_FMT: u32 = 13;

struct ClipboardGuard;

impl ClipboardGuard {
    fn open() -> Result<Self> {
        // SAFETY: opening the clipboard for the current task with no owner HWND.
        unsafe { OpenClipboard(None) }.context("OpenClipboard failed")?;
        Ok(Self)
    }
}

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        // SAFETY: balanced with successful `OpenClipboard`.
        let _ = unsafe { CloseClipboard() };
    }
}

struct OwnedGlobalMem {
    handle: HGLOBAL,
    owned: bool,
}

impl OwnedGlobalMem {
    fn alloc_moveable(byte_len: usize) -> Result<Self> {
        // SAFETY: allocating a moveable global block sized for UTF-16 text + NUL.
        let handle = unsafe { GlobalAlloc(GMEM_MOVEABLE, byte_len) }
            .context("GlobalAlloc(GMEM_MOVEABLE) failed")?;
        if handle.0.is_null() {
            bail!("GlobalAlloc returned null handle");
        }
        Ok(Self {
            handle,
            owned: true,
        })
    }

    fn disarm(&mut self) {
        self.owned = false;
    }
}

impl Drop for OwnedGlobalMem {
    fn drop(&mut self) {
        if self.owned && !self.handle.0.is_null() {
            // SAFETY: freeing block only if ownership was not transferred to Windows via `SetClipboardData`.
            let _ = unsafe { GlobalFree(Some(self.handle)) };
        }
    }
}

struct GlobalLockGuard {
    handle: HGLOBAL,
}

impl Drop for GlobalLockGuard {
    fn drop(&mut self) {
        // SAFETY: balanced with successful `GlobalLock`.
        let _ = unsafe { GlobalUnlock(self.handle) };
    }
}

/// Copies UTF-8 text to the Windows clipboard as native NUL-terminated UTF-16 (`CF_UNICODETEXT`).
pub fn set_clipboard_text(text: &str) -> Result<()> {
    let utf16: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let byte_len = utf16
        .len()
        .checked_mul(std::mem::size_of::<u16>())
        .context("clipboard text size overflow")?;

    let _clipboard = ClipboardGuard::open()?;
    // SAFETY: clipboard is open and guarded by `ClipboardGuard`.
    unsafe { EmptyClipboard() }.context("EmptyClipboard failed")?;

    let mut mem = OwnedGlobalMem::alloc_moveable(byte_len)?;
    {
        // SAFETY: `mem.handle` is a valid moveable block allocated for `byte_len` bytes.
        let ptr = unsafe { GlobalLock(mem.handle) };
        if ptr.is_null() {
            bail!("GlobalLock returned null pointer");
        }
        let _lock = GlobalLockGuard { handle: mem.handle };
        // SAFETY: destination is locked and large enough for `byte_len` bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(utf16.as_ptr().cast::<u8>(), ptr.cast::<u8>(), byte_len);
        }
    }

    // SAFETY: ownership transfers to the OS ONLY when `SetClipboardData` succeeds.
    unsafe { SetClipboardData(CF_UNICODETEXT_FMT, Some(HANDLE(mem.handle.0))) }
        .context("SetClipboardData(CF_UNICODETEXT) failed")?;
    mem.disarm();
    Ok(())
}
