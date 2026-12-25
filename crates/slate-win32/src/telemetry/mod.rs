//! Native Windows telemetry engine: CPU, RAM, Pagefile, fixed drives + `IOCTL_DISK_PERFORMANCE`,
//! NVML, HWiNFO SM2, MSI Afterburner MAHM, and optional loopback LibreHardwareMonitor HTTP.

mod lhm;
mod nvml;
mod shm;

use std::collections::{BTreeMap, HashMap};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use slate_core::{
    Config, CpuSnapshot, DiskDriveSnapshot, DiskIoSnapshot, ExternalTelemetry, PagefileSnapshot,
    RamSnapshot, SensorProvider, resolve_external_telemetry,
};
use windows::Win32::Foundation::FILETIME;
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, GetDiskFreeSpaceExW,
    GetDriveTypeW, GetLogicalDrives, OPEN_EXISTING,
};
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::System::ProcessStatus::{
    ENUM_PAGE_FILE_INFORMATION, EnumPageFilesW, GetPerformanceInfo, PERFORMANCE_INFORMATION,
};
use windows::Win32::System::SystemInformation::{
    GetTickCount64, GlobalMemoryStatusEx, MEMORYSTATUSEX,
};
use windows::Win32::System::Threading::GetSystemTimes;
use windows::core::{BOOL, HSTRING, PCWSTR};

use crate::OwnedHandle;
use lhm::LhmHttpClient;
use nvml::NvmlClient;
use shm::SharedMemorySensors;

const DRIVE_FIXED: u32 = 3;
const IOCTL_DISK_PERFORMANCE: u32 = 0x0007_0020;

#[repr(C)]
#[derive(Default)]
struct DiskPerformance {
    bytes_read: i64,
    bytes_written: i64,
    read_time: i64,
    write_time: i64,
    idle_time: i64,
    read_count: u32,
    write_count: u32,
    queue_depth: u32,
    split_count: u32,
    query_time: i64,
    storage_device_number: u32,
    storage_manager_name: [i16; 8],
}

/// Returns estimated system boot Unix timestamp in seconds using `GetTickCount64`.
pub fn system_boot_unix_secs() -> i64 {
    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    // SAFETY: `GetTickCount64` has no preconditions.
    let uptime_secs = unsafe { GetTickCount64() / 1000 } as i64;
    now_unix.saturating_sub(uptime_secs)
}

#[derive(Default, Clone, Copy)]
struct CpuTimes {
    idle: u64,
    kernel: u64,
    user: u64,
}

fn filetime_to_u64(ft: FILETIME) -> u64 {
    (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime)
}

fn read_cpu_times() -> Option<CpuTimes> {
    let (mut idle, mut kernel, mut user) =
        (FILETIME::default(), FILETIME::default(), FILETIME::default());
    // SAFETY: valid stack pointers for `FILETIME`.
    unsafe { GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)) }.ok()?;
    Some(CpuTimes {
        idle: filetime_to_u64(idle),
        kernel: filetime_to_u64(kernel),
        user: filetime_to_u64(user),
    })
}

fn read_ram() -> RamSnapshot {
    let mut status = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: `dwLength` initialized per Win32 spec.
    if unsafe { GlobalMemoryStatusEx(&mut status) }.is_err() || status.ullTotalPhys == 0 {
        return RamSnapshot::default();
    }
    let total = status.ullTotalPhys;
    let used = total.saturating_sub(status.ullAvailPhys);
    RamSnapshot {
        used_bytes: used,
        total_bytes: total,
        pct: (used as f64 / total as f64) * 100.0,
    }
}

struct PagefileAccum {
    page_size: u64,
    used_bytes: u64,
    total_bytes: u64,
}

unsafe extern "system" fn enum_pagefile_cb(
    ctx: *mut std::ffi::c_void,
    info: *mut ENUM_PAGE_FILE_INFORMATION,
    _filename: PCWSTR,
) -> BOOL {
    if !ctx.is_null() && !info.is_null() {
        let acc = unsafe { &mut *ctx.cast::<PagefileAccum>() };
        let pf = unsafe { &*info };
        acc.used_bytes = acc
            .used_bytes
            .saturating_add((pf.TotalInUse as u64).saturating_mul(acc.page_size));
        acc.total_bytes = acc
            .total_bytes
            .saturating_add((pf.TotalSize as u64).saturating_mul(acc.page_size));
    }
    BOOL(1)
}

fn read_pagefile() -> Option<PagefileSnapshot> {
    let mut perf = PERFORMANCE_INFORMATION {
        cb: std::mem::size_of::<PERFORMANCE_INFORMATION>() as u32,
        ..Default::default()
    };
    // SAFETY: `cb` initialized per Win32 spec.
    unsafe { GetPerformanceInfo(&mut perf, perf.cb) }.ok()?;
    let page_size = perf.PageSize as u64;
    if page_size == 0 {
        return None;
    }
    let mut acc = PagefileAccum {
        page_size,
        used_bytes: 0,
        total_bytes: 0,
    };
    // SAFETY: `acc` outlives synchronous `EnumPageFilesW`.
    unsafe { EnumPageFilesW(Some(enum_pagefile_cb), (&raw mut acc).cast()) }.ok()?;
    let pct = if acc.total_bytes > 0 {
        (acc.used_bytes as f64 / acc.total_bytes as f64) * 100.0
    } else {
        0.0
    };
    Some(PagefileSnapshot {
        used_bytes: acc.used_bytes,
        total_bytes: acc.total_bytes,
        pct,
    })
}

/// Enumerates fixed drives with free/total bytes and cumulative `IOCTL_DISK_PERFORMANCE` counters.
/// Uses `dwDesiredAccess = 0` so it works cleanly without administrator rights.
pub fn read_fixed_drives_raw() -> Vec<DiskDriveSnapshot> {
    let mut drives = Vec::new();
    // SAFETY: no preconditions.
    let mask = unsafe { GetLogicalDrives() };
    for idx in 0..26u32 {
        if (mask & (1u32 << idx)) == 0 {
            continue;
        }
        let ch = (b'A' + idx as u8) as char;
        let root_w = HSTRING::from(format!("{ch}:\\"));
        // SAFETY: valid NUL-terminated drive root path.
        if unsafe { GetDriveTypeW(&root_w) } != DRIVE_FIXED {
            continue;
        }

        let mut free_avail = 0u64;
        let mut total = 0u64;
        let mut total_free = 0u64;
        // SAFETY: valid output pointers for fixed drive root.
        let space_ok = unsafe {
            GetDiskFreeSpaceExW(
                &root_w,
                Some(&mut free_avail),
                Some(&mut total),
                Some(&mut total_free),
            )
        }
        .is_ok();
        if !space_ok || total == 0 {
            continue;
        }

        let letter = format!("{ch}:");
        let dev_path = HSTRING::from(format!(r"\\.\{letter}"));
        let mut read_raw = 0u64;
        let mut write_raw = 0u64;
        // SAFETY: `dwDesiredAccess = 0` works non-admin; handle immediately wrapped in RAII `OwnedHandle`.
        if let Ok(raw_h) = unsafe {
            CreateFileW(
                &dev_path,
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(0),
                None,
            )
        } {
            let h = OwnedHandle(raw_h);
            if h.is_valid() {
                let mut perf = DiskPerformance::default();
                let mut bytes_returned = 0u32;
                // SAFETY: querying `IOCTL_DISK_PERFORMANCE` into matching `#[repr(C)]` struct.
                let ok = unsafe {
                    DeviceIoControl(
                        h.0,
                        IOCTL_DISK_PERFORMANCE,
                        None,
                        0,
                        Some((&raw mut perf).cast()),
                        std::mem::size_of::<DiskPerformance>() as u32,
                        Some(&mut bytes_returned),
                        None,
                    )
                }
                .is_ok();
                if ok {
                    read_raw = perf.bytes_read.max(0) as u64;
                    write_raw = perf.bytes_written.max(0) as u64;
                }
            }
        }

        drives.push(DiskDriveSnapshot {
            letter,
            free_bytes: total_free,
            total_bytes: total,
            read_bytes_raw: read_raw,
            write_bytes_raw: write_raw,
            read_rate_bps: 0.0,
            write_rate_bps: 0.0,
        });
    }
    drives
}

/// Converts raw fixed drive counters to a `BTreeMap` suitable for `slate_core::UsageTracker`.
pub fn disk_raw_map(drives: &[DiskDriveSnapshot]) -> BTreeMap<String, [u64; 2]> {
    drives
        .iter()
        .map(|d| (d.letter.clone(), [d.read_bytes_raw, d.write_bytes_raw]))
        .collect()
}

#[derive(Default)]
pub struct TelemetryDiagnostics {
    pub nvml: String,
    pub hwinfo: String,
    pub afterburner: String,
    pub lhm: String,
}

/// Visibility and diagnostic controls for `TelemetryEngine::poll_with_options`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TelemetryPollOptions {
    pub poll_system: bool,
    pub poll_disks: bool,
    pub collect_diag: bool,
}

impl TelemetryPollOptions {
    pub const fn all(collect_diag: bool) -> Self {
        Self {
            poll_system: true,
            poll_disks: true,
            collect_diag,
        }
    }
}

pub struct TelemetryReading {
    pub cpu: CpuSnapshot,
    pub gpu: Option<slate_core::GpuSnapshot>,
    pub ram: RamSnapshot,
    pub pagefile: Option<PagefileSnapshot>,
    pub disks: DiskIoSnapshot,
    pub diagnostics: TelemetryDiagnostics,
}

/// Stateful telemetry collector owning NVML, SHM, and LHM clients.
pub struct TelemetryEngine {
    last_cpu: Option<CpuTimes>,
    last_disk: HashMap<String, (u64, u64)>,
    last_tick: Option<Instant>,
    nvml: NvmlClient,
    shm: SharedMemorySensors,
    lhm: LhmHttpClient,
}

impl TelemetryEngine {
    pub fn new() -> Self {
        Self {
            last_cpu: read_cpu_times(),
            last_disk: HashMap::new(),
            last_tick: None,
            nvml: NvmlClient::new(),
            shm: SharedMemorySensors::new(),
            lhm: LhmHttpClient::new(),
        }
    }

    pub fn poll(&mut self, cfg: &Config, on_battery: bool) -> TelemetryReading {
        self.poll_with_options(cfg, on_battery, TelemetryPollOptions::all(true))
    }

    pub fn poll_with_options(
        &mut self,
        cfg: &Config,
        on_battery: bool,
        opts: TelemetryPollOptions,
    ) -> TelemetryReading {
        let now = Instant::now();
        let dt = self
            .last_tick
            .map(|prev| now.saturating_duration_since(prev).as_secs_f64().max(0.25))
            .unwrap_or(1.0);
        self.last_tick = Some(now);

        let disks = if opts.poll_disks {
            let mut drives = read_fixed_drives_raw();
            let mut total_r = 0.0;
            let mut total_w = 0.0;
            for d in &mut drives {
                if let Some(&(pr, pw)) = self.last_disk.get(&d.letter) {
                    d.read_rate_bps = d.read_bytes_raw.saturating_sub(pr) as f64 / dt;
                    d.write_rate_bps = d.write_bytes_raw.saturating_sub(pw) as f64 / dt;
                    total_r += d.read_rate_bps;
                    total_w += d.write_rate_bps;
                }
                self.last_disk
                    .insert(d.letter.clone(), (d.read_bytes_raw, d.write_bytes_raw));
            }
            DiskIoSnapshot {
                drives,
                total_read_rate_bps: total_r,
                total_write_rate_bps: total_w,
            }
        } else {
            self.last_disk.clear();
            DiskIoSnapshot::default()
        };

        if !opts.poll_system {
            self.last_cpu = None;
            return TelemetryReading {
                cpu: CpuSnapshot::default(),
                gpu: None,
                ram: RamSnapshot::default(),
                pagefile: None,
                disks,
                diagnostics: TelemetryDiagnostics::default(),
            };
        }

        let collect_diag = opts.collect_diag;
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);

        // CPU usage delta.
        let mut cpu_usage = 0.0;
        if let Some(curr) = read_cpu_times() {
            if let Some(prev) = self.last_cpu {
                let idle_d = curr.idle.saturating_sub(prev.idle);
                let total_d = curr
                    .kernel
                    .saturating_sub(prev.kernel)
                    .saturating_add(curr.user.saturating_sub(prev.user));
                if total_d > 0 {
                    cpu_usage = ((total_d.saturating_sub(idle_d)) as f64 / total_d as f64 * 100.0)
                        .clamp(0.0, 100.0);
                }
            }
            self.last_cpu = Some(curr);
        }

        let ram = read_ram();
        let pagefile = read_pagefile();

        // NVML (pause on battery if configured).
        let pause_nvml = cfg.sys_gpu_battery_saver && on_battery;
        let skip_nvml_for_provider = matches!(
            cfg.sys_sensor_provider,
            SensorProvider::HwInfo | SensorProvider::Afterburner | SensorProvider::Lhm
        );
        let (nvml_gpu, nvml_status) = if pause_nvml {
            (
                None,
                if collect_diag {
                    "NVML: paused on battery".to_string()
                } else {
                    String::new()
                },
            )
        } else if skip_nvml_for_provider {
            (
                None,
                if collect_diag {
                    format!(
                        "NVML: skipped (provider={})",
                        cfg.sys_sensor_provider.as_str()
                    )
                } else {
                    String::new()
                },
            )
        } else {
            match self.nvml.poll(now) {
                Some(g) => {
                    let s = if collect_diag {
                        format!(
                            "NVML: ok (usage={:.0}%, temp={}, power={})",
                            g.usage_pct,
                            g.temp_c
                                .map(|t| format!("{t:.0}C"))
                                .unwrap_or_else(|| "n/a".into()),
                            g.power_w
                                .map(|w| format!("{w:.0}W"))
                                .unwrap_or_else(|| "n/a".into())
                        )
                    } else {
                        String::new()
                    };
                    (Some(g), s)
                }
                None => (
                    None,
                    if collect_diag {
                        "NVML: unavailable".to_string()
                    } else {
                        String::new()
                    },
                ),
            }
        };

        // External shared-memory sensors (HWiNFO / Afterburner) run by default in Auto mode;
        // LibreHardwareMonitor HTTP remains strictly opt-in behind `sys_lhm_enabled` (or `provider = Lhm`).
        let shm_enabled = cfg.external_sensors_enabled();
        let need_gpu = nvml_gpu.is_none();

        let (hwinfo, hwinfo_status) = if shm_enabled
            && matches!(
                cfg.sys_sensor_provider,
                SensorProvider::Auto | SensorProvider::HwInfo
            )
        {
            self.shm.read_hwinfo(now, now_unix, collect_diag)
        } else {
            let status = if !collect_diag {
                String::new()
            } else if !shm_enabled {
                "HWiNFO: disabled by config".to_string()
            } else {
                format!(
                    "HWiNFO: skipped (provider={})",
                    cfg.sys_sensor_provider.as_str()
                )
            };
            (ExternalTelemetry::default(), status)
        };

        let (afterburner, afterburner_status) = if shm_enabled
            && matches!(
                cfg.sys_sensor_provider,
                SensorProvider::Auto | SensorProvider::Afterburner
            )
        {
            self.shm.read_afterburner(now, now_unix, collect_diag)
        } else {
            let status = if !collect_diag {
                String::new()
            } else if !shm_enabled {
                "MAHM: disabled by config".to_string()
            } else {
                format!(
                    "MAHM: skipped (provider={})",
                    cfg.sys_sensor_provider.as_str()
                )
            };
            (ExternalTelemetry::default(), status)
        };

        let auto_satisfied = hwinfo.cpu_temp_c.is_some()
            && hwinfo.cpu_power_w.is_some()
            && (!need_gpu || hwinfo.gpu.is_some())
            || (afterburner.cpu_temp_c.is_some()
                && afterburner.cpu_power_w.is_some()
                && (!need_gpu || afterburner.gpu.is_some()));

        let (lhm, lhm_status) = if cfg.sys_sensor_provider == SensorProvider::Lhm
            || (cfg.sys_sensor_provider == SensorProvider::Auto
                && cfg.lhm_http_enabled()
                && !auto_satisfied)
        {
            self.lhm.poll(&cfg.lhm_endpoint, now, collect_diag)
        } else if !collect_diag {
            (ExternalTelemetry::default(), String::new())
        } else if !cfg.lhm_http_enabled() {
            (
                ExternalTelemetry::default(),
                "LHM: skipped (sys_lhm_enabled=false)".to_string(),
            )
        } else if cfg.sys_sensor_provider == SensorProvider::Auto && auto_satisfied {
            (
                ExternalTelemetry::default(),
                "LHM: skipped (satisfied by SHM)".to_string(),
            )
        } else {
            (
                ExternalTelemetry::default(),
                format!(
                    "LHM: skipped (provider={})",
                    cfg.sys_sensor_provider.as_str()
                ),
            )
        };

        let ext = resolve_external_telemetry(
            cfg.sys_sensor_provider,
            hwinfo,
            afterburner,
            lhm,
            need_gpu,
        );

        let gpu = nvml_gpu.or(ext.gpu).or_else(|| {
            pause_nvml.then(|| slate_core::GpuSnapshot {
                paused_on_battery: true,
                ..Default::default()
            })
        });

        let cpu = CpuSnapshot {
            usage_pct: cpu_usage,
            temp_c: ext.cpu_temp_c,
            temp_name: ext.cpu_temp_name,
            temp_source: ext.cpu_temp_source,
            power_w: ext.cpu_power_w,
            power_name: ext.cpu_power_name,
            power_source: ext.cpu_power_source,
        };

        TelemetryReading {
            cpu,
            gpu,
            ram,
            pagefile,
            disks,
            diagnostics: TelemetryDiagnostics {
                nvml: nvml_status,
                hwinfo: hwinfo_status,
                afterburner: afterburner_status,
                lhm: lhm_status,
            },
        }
    }
}

impl Default for TelemetryEngine {
    fn default() -> Self {
        Self::new()
    }
}
