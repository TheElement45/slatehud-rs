//! RAII shared-memory readers for HWiNFO (`HWiNFO_SENS_SM2`) and MSI Afterburner (`MAHMSharedMemory`).

use std::time::{Duration, Instant};

use slate_core::{
    ExternalTelemetry, ShmParseDiag, is_shm_timestamp_fresh, parse_afterburner_buffer_diag,
    parse_hwinfo_buffer_diag, peek_afterburner_timestamp, peek_hwinfo_timestamp,
};
use windows::Win32::System::Memory::{
    FILE_MAP_READ, MEM_COMMIT, MEMORY_BASIC_INFORMATION, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
    OpenFileMappingW, PAGE_GUARD, PAGE_NOACCESS, UnmapViewOfFile, VirtualQuery,
};
use windows::core::HSTRING;

use crate::OwnedHandle;

const MAX_SHM_BYTES: usize = 4 * 1024 * 1024; // 4 MiB hard cap
const HEADER_PEEK_BYTES: usize = 24;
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
    fn open_any(names: &[&'static str], collect_diag: bool) -> Result<Self, String> {
        let mut errors = if collect_diag {
            Vec::with_capacity(names.len())
        } else {
            Vec::new()
        };
        for &name in names {
            let name_w = HSTRING::from(name);
            // SAFETY: read-only mapping (`FILE_MAP_READ`) wrapped immediately in `OwnedHandle`.
            let handle = match unsafe { OpenFileMappingW(FILE_MAP_READ.0, false, &name_w) } {
                Ok(h) => h,
                Err(err) => {
                    if collect_diag {
                        errors.push(format!("{name}: {err}"));
                    }
                    continue;
                }
            };
            let map_handle = OwnedHandle(handle);
            if !map_handle.is_valid() {
                if collect_diag {
                    errors.push(format!("{name}: invalid handle"));
                }
                continue;
            }
            // SAFETY: mapping read-only view of valid section handle.
            let view = unsafe { MapViewOfFile(map_handle.0, FILE_MAP_READ, 0, 0, 0) };
            if view.Value.is_null() {
                if collect_diag {
                    errors.push(format!(
                        "{name}: MapViewOfFile failed ({})",
                        std::io::Error::last_os_error()
                    ));
                }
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
            if queried == 0
                || mbi.RegionSize == 0
                || mbi.State != MEM_COMMIT
                || (mbi.Protect.0 & (PAGE_NOACCESS.0 | PAGE_GUARD.0)) != 0
            {
                if collect_diag {
                    errors.push(format!(
                        "{name}: VirtualQuery rejected region (queried={queried} size={} state={:#x} protect={:#x})",
                        mbi.RegionSize, mbi.State.0, mbi.Protect.0
                    ));
                }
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
        Err(if collect_diag {
            errors.join("; ")
        } else {
            String::new()
        })
    }

    fn peek_header(&self, out: &mut [u8; HEADER_PEEK_BYTES]) -> usize {
        let len = out.len().min(self.region_size);
        if len == 0 {
            return 0;
        }
        // SAFETY: `self.view.Value` is readable for at least `self.region_size` bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(self.view.Value.cast::<u8>(), out.as_mut_ptr(), len);
        }
        len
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

/// Pure timestamp-aware SHM read cache shared by live `MappedView` reads and unit tests.
#[derive(Default)]
struct ShmTimestampCache {
    last_timestamp: Option<i64>,
    last_reading: Option<ExternalTelemetry>,
}

impl ShmTimestampCache {
    fn clear(&mut self) {
        self.last_timestamp = None;
        self.last_reading = None;
    }

    /// Checks `header` before copying/parsing the full mapping. Returns `Some(cached)` when the
    /// header timestamp is non-zero, unchanged, and still fresh (`<= 15 s` old).
    fn try_hit(
        &self,
        header: &[u8],
        now_unix: i64,
        peek_ts: impl FnOnce(&[u8]) -> Option<i64>,
    ) -> Option<(ExternalTelemetry, i64)> {
        let ts = peek_ts(header)?;
        if ts > 0
            && self.last_timestamp == Some(ts)
            && is_shm_timestamp_fresh(ts, now_unix)
            && let Some(ref reading) = self.last_reading
        {
            return Some((reading.clone(), ts));
        }
        None
    }

    fn store(&mut self, timestamp: i64, reading: &ExternalTelemetry) {
        if timestamp > 0 && reading.reachable {
            self.last_timestamp = Some(timestamp);
            self.last_reading = Some(reading.clone());
        } else {
            self.clear();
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
    cache: ShmTimestampCache,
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
            cache: ShmTimestampCache::default(),
        }
    }

    fn read(
        &mut self,
        now: Instant,
        now_unix: i64,
        collect_diag: bool,
        peek_ts: impl Fn(&[u8]) -> Option<i64>,
        parse: impl FnOnce(&[u8], bool) -> (ExternalTelemetry, ShmParseDiag),
    ) -> (ExternalTelemetry, String) {
        if self.mapping.is_none() {
            if let Some(retry_at) = self.next_retry
                && now < retry_at
            {
                let status = if collect_diag {
                    let rem = retry_at.saturating_duration_since(now).as_secs();
                    format!(
                        "{}: unavailable (backoff {rem}s; last: {})",
                        self.label, self.last_open_error
                    )
                } else {
                    String::new()
                };
                return (ExternalTelemetry::default(), status);
            }
            match MappedView::open_any(self.names, collect_diag) {
                Ok(m) => {
                    self.mapping = Some(m);
                    self.next_retry = None;
                    self.last_open_error.clear();
                    self.cache.clear();
                }
                Err(err) => {
                    self.last_open_error = err;
                    self.next_retry = Some(now + RETRY_INTERVAL);
                    self.cache.clear();
                    let status = if collect_diag {
                        format!("{}: open failed [{}]", self.label, self.last_open_error)
                    } else {
                        String::new()
                    };
                    return (ExternalTelemetry::default(), status);
                }
            }
        }

        let Some(map) = self.mapping.as_ref() else {
            return (
                ExternalTelemetry::default(),
                if collect_diag {
                    format!("{}: unavailable", self.label)
                } else {
                    String::new()
                },
            );
        };
        let mapped_name = map.name;
        let region_size = map.region_size;

        // Fast-path: peek only the 24-byte header directly in the mapped view before copying up
        // to 4 MiB; if the producer timestamp is unchanged and still fresh, skip copy & parse.
        let mut pre_hdr = [0u8; HEADER_PEEK_BYTES];
        let mut pre_len = map.peek_header(&mut pre_hdr);
        if let Some((cached, ts)) = self.cache.try_hit(&pre_hdr[..pre_len], now_unix, &peek_ts) {
            let status = if collect_diag {
                let age_text = if now_unix > 0 {
                    format!("{}s", now_unix - ts)
                } else {
                    "n/a".to_string()
                };
                format!("{}: cached {mapped_name} (ts={ts} age={age_text})", self.label)
            } else {
                String::new()
            };
            return (cached, status);
        }

        // Copy with post-copy header re-peek (retry once on mismatch) so torn reads during a
        // concurrent producer update are never cached.
        let mut consistent_ts: Option<i64> = None;
        for attempt in 0..2 {
            if attempt > 0 {
                pre_len = map.peek_header(&mut pre_hdr);
            }
            let pre_ts = peek_ts(&pre_hdr[..pre_len]);
            if !map.copy_capped(MAX_SHM_BYTES, &mut self.scratch) {
                self.mapping = None;
                self.cache.clear();
                self.next_retry = Some(now + RETRY_INTERVAL);
                if collect_diag {
                    self.last_open_error =
                        format!("{mapped_name}: empty mapped region ({region_size} B)");
                    return (
                        ExternalTelemetry::default(),
                        format!("{}: {}", self.label, self.last_open_error),
                    );
                }
                return (ExternalTelemetry::default(), String::new());
            }
            let scratch_ts = peek_ts(&self.scratch);
            let mut post_hdr = [0u8; HEADER_PEEK_BYTES];
            let post_len = map.peek_header(&mut post_hdr);
            let post_ts = peek_ts(&post_hdr[..post_len]);
            if let (Some(a), Some(b), Some(c)) = (pre_ts, scratch_ts, post_ts)
                && a == b
                && b == c
            {
                consistent_ts = Some(b);
                break;
            }
        }

        let (parsed, diag) = parse(&self.scratch, collect_diag);
        if !parsed.reachable {
            self.mapping = None;
            self.cache.clear();
            self.next_retry = Some(now + RETRY_INTERVAL);
            if collect_diag {
                let reason = diag
                    .rejection_reason
                    .unwrap_or_else(|| "invalid/unreachable buffer".to_string());
                self.last_open_error = format!("{mapped_name}: rejected ({reason})");
                let status = format!(
                    "{}: opened {mapped_name} ({region_size} B) REJECTED: {reason}",
                    self.label
                );
                return (parsed, status);
            }
            return (parsed, String::new());
        }

        if let Some(ts) = consistent_ts
            && ts == diag.timestamp
        {
            self.cache.store(ts, &parsed);
        } else {
            self.cache.clear();
        }

        let status = if collect_diag {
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
        } else {
            String::new()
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

    pub(crate) fn read_hwinfo(
        &mut self,
        now: Instant,
        now_unix: i64,
        collect_diag: bool,
    ) -> (ExternalTelemetry, String) {
        self.hwinfo.read(
            now,
            now_unix,
            collect_diag,
            peek_hwinfo_timestamp,
            |buf, diag| parse_hwinfo_buffer_diag(buf, now_unix, diag),
        )
    }

    pub(crate) fn read_afterburner(
        &mut self,
        now: Instant,
        now_unix: i64,
        collect_diag: bool,
    ) -> (ExternalTelemetry, String) {
        self.afterburner.read(
            now,
            now_unix,
            collect_diag,
            peek_afterburner_timestamp,
            |buf, diag| parse_afterburner_buffer_diag(buf, now_unix, diag),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_mahm_buf(timestamp: u32, cpu_temp: f32) -> Vec<u8> {
        const HEADER_SIZE: usize = 32;
        const ENTRY_SIZE: usize = 1324;
        let mut buf = vec![0u8; HEADER_SIZE + ENTRY_SIZE];
        buf[0..4].copy_from_slice(&0x4D41_484Du32.to_le_bytes());
        buf[4..8].copy_from_slice(&0x0002_0000u32.to_le_bytes());
        buf[8..12].copy_from_slice(&(HEADER_SIZE as u32).to_le_bytes());
        buf[12..16].copy_from_slice(&1u32.to_le_bytes());
        buf[16..20].copy_from_slice(&(ENTRY_SIZE as u32).to_le_bytes());
        buf[20..24].copy_from_slice(&timestamp.to_le_bytes());
        let base = HEADER_SIZE;
        buf[base..base + 15].copy_from_slice(b"CPU temperature");
        buf[base + 260..base + 261].copy_from_slice(b"C");
        buf[base + 1300..base + 1304].copy_from_slice(&cpu_temp.to_le_bytes());
        buf[base + 1316..base + 1320].copy_from_slice(&u32::MAX.to_le_bytes());
        buf
    }

    #[test]
    fn shm_timestamp_cache_skips_reparse_until_timestamp_advances_or_expires() {
        const T0: i64 = 1_766_600_000;
        let mut cache = ShmTimestampCache::default();
        let mut parse_calls = 0usize;

        fn read_once(
            cache: &mut ShmTimestampCache,
            parse_calls: &mut usize,
            buf: &[u8],
            now_unix: i64,
        ) -> ExternalTelemetry {
            if let Some((cached, _)) =
                cache.try_hit(&buf[..24], now_unix, peek_afterburner_timestamp)
            {
                return cached;
            }
            *parse_calls += 1;
            let (parsed, diag) = parse_afterburner_buffer_diag(buf, now_unix, false);
            cache.store(diag.timestamp, &parsed);
            parsed
        }

        let buf_t0 = sample_mahm_buf((T0 - 1) as u32, 51.0);
        let r1 = read_once(&mut cache, &mut parse_calls, &buf_t0, T0);
        assert!(r1.reachable);
        assert_eq!(r1.cpu_temp_c, Some(51.0));
        assert_eq!(parse_calls, 1);

        // Same timestamp & still fresh -> cache hit, zero re-parse.
        let r2 = read_once(&mut cache, &mut parse_calls, &buf_t0, T0 + 2);
        assert_eq!(r2.cpu_temp_c, Some(51.0));
        assert_eq!(parse_calls, 1);

        // Producer updates timestamp -> cache miss, re-parses new reading.
        let buf_t1 = sample_mahm_buf((T0 + 3) as u32, 57.5);
        let r3 = read_once(&mut cache, &mut parse_calls, &buf_t1, T0 + 4);
        assert_eq!(r3.cpu_temp_c, Some(57.5));
        assert_eq!(parse_calls, 2);

        // Unchanged timestamp becomes stale (> 15 s) -> bypasses cache and rejects cleanly.
        let r_stale = read_once(&mut cache, &mut parse_calls, &buf_t1, T0 + 25);
        assert!(!r_stale.reachable);
        assert_eq!(parse_calls, 3);
    }
}
