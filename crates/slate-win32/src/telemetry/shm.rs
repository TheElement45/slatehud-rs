//! RAII shared-memory readers for HWiNFO (`HWiNFO_SENS_SM2`) and MSI Afterburner (`MAHMSharedMemory`).

use std::time::{Duration, Instant};

use slate_core::{
    ExternalTelemetry, ShmParseDiag, parse_afterburner_buffer_diag, parse_hwinfo_buffer_diag,
};
use windows::Win32::System::Memory::{
    FILE_MAP_READ, MEMORY_BASIC_INFORMATION, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
    OpenFileMappingW, UnmapViewOfFile, VirtualQuery,
};
use windows::core::HSTRING;

use crate::OwnedHandle;

const MAX_SHM_BYTES: usize = 4 * 1024 * 1024; // 4 MiB hard cap
const RETRY_INTERVAL: Duration = Duration::from_secs(15);

const HWINFO_NAMES: &[&str] = &[
    r"Global\HWiNFO_SENS_SM2",
    r"Local\HWiNFO_SENS_SM2",
    "HWiNFO_SENS_SM2",
];
const AFTERBURNER_NAMES: &[&str] = &["MAHMSharedMemory", r"Global\MAHMSharedMemory"];

/// RAII mapped view ensuring `UnmapViewOfFile` runs before closing the mapping handle.
struct MappedView {
    name: &'static str,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    region_size: usize,
    _map_handle: OwnedHandle,
}

impl MappedView {
    fn open_any(names: &[&'static str]) -> Result<Self, String> {
        let mut errors = Vec::with_capacity(names.len());
        for &name in names {
            let name_w = HSTRING::from(name);
            // SAFETY: read-only mapping (`FILE_MAP_READ`) wrapped immediately in `OwnedHandle`.
            let handle = match unsafe { OpenFileMappingW(FILE_MAP_READ.0, false, &name_w) } {
                Ok(h) => h,
                Err(err) => {
                    errors.push(format!("{name}: {err}"));
                    continue;
                }
            };
            let map_handle = OwnedHandle(handle);
            if !map_handle.is_valid() {
                errors.push(format!("{name}: invalid handle"));
                continue;
            }
            // SAFETY: mapping read-only view of valid section handle.
            let view = unsafe { MapViewOfFile(map_handle.0, FILE_MAP_READ, 0, 0, 0) };
            if view.Value.is_null() {
                errors.push(format!(
                    "{name}: MapViewOfFile failed ({})",
                    std::io::Error::last_os_error()
                ));
                continue;
            }
            let mut mbi = MEMORY_BASIC_INFORMATION::default();
            // SAFETY: querying committed size of mapped region.
            let queried = unsafe {
                VirtualQuery(
                    Some(view.Value),
                    &mut mbi,
                    std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
                )
            };
            if queried == 0 || mbi.RegionSize == 0 {
                errors.push(format!(
                    "{name}: VirtualQuery failed ({})",
                    std::io::Error::last_os_error()
                ));
                unsafe {
                    let _ = UnmapViewOfFile(view);
                }
                continue;
            }
            return Ok(Self {
                name,
                view,
                region_size: mbi.RegionSize,
                _map_handle: map_handle,
            });
        }
        Err(errors.join("; "))
    }

    fn copy_capped(&self, needed: usize, out: &mut Vec<u8>) -> bool {
        let len = needed.min(MAX_SHM_BYTES).min(self.region_size);
        if len == 0 {
            return false;
        }
        out.resize(len, 0);
        // SAFETY: `self.view.Value` is readable for at least `self.region_size` bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(self.view.Value.cast::<u8>(), out.as_mut_ptr(), len);
        }
        true
    }
}

impl Drop for MappedView {
    fn drop(&mut self) {
        if !self.view.Value.is_null() {
            // SAFETY: `self.view` was mapped by `MapViewOfFile` and is unmapped before `_map_handle` drops.
            let _ = unsafe { UnmapViewOfFile(self.view) };
        }
    }
}

struct CachedShm {
    label: &'static str,
    names: &'static [&'static str],
    mapping: Option<MappedView>,
    next_retry: Option<Instant>,
    last_open_error: String,
    scratch: Vec<u8>,
}

impl CachedShm {
    fn new(label: &'static str, names: &'static [&'static str]) -> Self {
        Self {
            label,
            names,
            mapping: None,
            next_retry: None,
            last_open_error: String::new(),
            scratch: Vec::new(),
        }
    }

    fn read(
        &mut self,
        now: Instant,
        parse: impl FnOnce(&[u8]) -> (ExternalTelemetry, ShmParseDiag),
    ) -> (ExternalTelemetry, String) {
        if self.mapping.is_none() {
            if let Some(retry_at) = self.next_retry
                && now < retry_at
            {
                let rem = retry_at.saturating_duration_since(now).as_secs();
                return (
                    ExternalTelemetry::default(),
                    format!(
                        "{}: unavailable (backoff {rem}s; last: {})",
                        self.label, self.last_open_error
                    ),
                );
            }
            match MappedView::open_any(self.names) {
                Ok(m) => {
                    self.mapping = Some(m);
                    self.next_retry = None;
                    self.last_open_error.clear();
                }
                Err(err) => {
                    self.last_open_error = err;
                    self.next_retry = Some(now + RETRY_INTERVAL);
                    return (
                        ExternalTelemetry::default(),
                        format!("{}: open failed [{}]", self.label, self.last_open_error),
                    );
                }
            }
        }

        let Some(map) = self.mapping.as_ref() else {
            return (
                ExternalTelemetry::default(),
                format!("{}: unavailable", self.label),
            );
        };
        let mapped_name = map.name;
        let region_size = map.region_size;
        if !map.copy_capped(MAX_SHM_BYTES, &mut self.scratch) {
            self.mapping = None;
            self.next_retry = Some(now + RETRY_INTERVAL);
            self.last_open_error = format!("{mapped_name}: empty mapped region ({region_size} B)");
            return (
                ExternalTelemetry::default(),
                format!("{}: {}", self.label, self.last_open_error),
            );
        }

        let (parsed, diag) = parse(&self.scratch);
        let status = if !parsed.reachable {
            let reason = diag
                .rejection_reason
                .unwrap_or_else(|| "invalid/unreachable buffer".to_string());
            self.last_open_error = format!("{mapped_name}: rejected ({reason})");
            self.mapping = None;
            self.next_retry = Some(now + RETRY_INTERVAL);
            format!(
                "{}: opened {mapped_name} ({region_size} B) REJECTED: {reason}",
                self.label
            )
        } else {
            let age_text = diag
                .age_secs
                .map(|a| format!("{a}s"))
                .unwrap_or_else(|| "n/a".to_string());
            let temp_text = parsed
                .cpu_temp_c
                .map(|t| format!("{t:.1}C"))
                .unwrap_or_else(|| "n/a".to_string());
            let pwr_text = parsed
                .cpu_power_w
                .map(|w| format!("{w:.1}W"))
                .unwrap_or_else(|| "n/a".to_string());
            let gpu_text = parsed
                .gpu
                .as_ref()
                .map(|g| format!("{:.0}%", g.usage_pct))
                .unwrap_or_else(|| "n/a".to_string());
            let extra = if parsed.cpu_temp_c.is_none() || parsed.cpu_power_w.is_none() {
                if diag.cpu_candidates.is_empty() {
                    " cpu_candidates=[]".to_string()
                } else {
                    format!(" cpu_candidates=[{}]", diag.cpu_candidates.join(", "))
                }
            } else {
                String::new()
            };
            format!(
                "{}: opened {mapped_name} (sig={:#010x} ver={:#010x} entries={} entry_size={} age={age_text}) -> matched CPU temp={temp_text} power={pwr_text} GPU={gpu_text}{extra}",
                self.label, diag.signature, diag.version, diag.entry_count, diag.entry_size
            )
        };

        (parsed, status)
    }
}

pub(crate) struct SharedMemorySensors {
    hwinfo: CachedShm,
    afterburner: CachedShm,
}

impl SharedMemorySensors {
    pub(crate) fn new() -> Self {
        Self {
            hwinfo: CachedShm::new("HWiNFO", HWINFO_NAMES),
            afterburner: CachedShm::new("MAHM", AFTERBURNER_NAMES),
        }
    }

    pub(crate) fn read_hwinfo(&mut self, now: Instant, now_unix: i64) -> (ExternalTelemetry, String) {
        self.hwinfo
            .read(now, |buf| parse_hwinfo_buffer_diag(buf, now_unix))
    }

    pub(crate) fn read_afterburner(
        &mut self,
        now: Instant,
        now_unix: i64,
    ) -> (ExternalTelemetry, String) {
        self.afterburner
            .read(now, |buf| parse_afterburner_buffer_diag(buf, now_unix))
    }
}
