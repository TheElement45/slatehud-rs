//! Battery status (`GetSystemPowerStatus`), health/wear/charge-rate via `setupapi`
//! `GUID_DEVCLASS_BATTERY` IOCTLs, and Windows power mode read/cycle via `powrprof.dll`.

use std::ffi::c_void;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use libloading::Library;
use libloading::os::windows::Library as WinLibrary;
use slate_core::{BatterySnapshot, PowerMode, compute_battery_health, next_power_mode};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, HDEVINFO, SP_DEVICE_INTERFACE_DATA,
    SP_DEVICE_INTERFACE_DETAIL_DATA_W, SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces,
    SetupDiGetClassDevsW, SetupDiGetDeviceInterfaceDetailW,
};
use windows::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, LocalFree, HLOCAL};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::System::LibraryLoader::LOAD_LIBRARY_SEARCH_SYSTEM32;
use windows::Win32::System::Power::{
    GetSystemPowerStatus, PowerGetActiveScheme, PowerSetActiveScheme, SYSTEM_POWER_STATUS,
};
use windows::core::{GUID, PCWSTR};

use crate::{OwnedHandle, utf16_nul_to_string};

const IOCTL_BATTERY_QUERY_TAG: u32 = 0x0029_4040;
const IOCTL_BATTERY_QUERY_INFORMATION: u32 = 0x0029_4044;
const IOCTL_BATTERY_QUERY_STATUS: u32 = 0x0029_404C;
const BATTERY_UNKNOWN_RATE: i32 = i32::MIN;
const BATTERY_CAPACITY_RELATIVE: u32 = 0x4000_0000;
const BATTERY_FLAG_UNKNOWN: u8 = 255;
const BATTERY_INFO_REFRESH_INTERVAL: Duration = Duration::from_secs(60);

const GUID_DEVCLASS_BATTERY: GUID = GUID::from_u128(0x7263_1e54_78a4_11d0_bcf7_00aa_00b7_b32a);

const OVERLAY_EFFICIENCY: GUID = GUID::from_u128(0x961c_c777_2547_4f9d_8174_7d86_181b_8a7a);
const OVERLAY_BALANCED: GUID = GUID::from_u128(0x0000_0000_0000_0000_0000_0000_0000_0000);
const OVERLAY_PERFORMANCE: GUID = GUID::from_u128(0xded5_74b5_45a0_4f42_8737_4634_5c09_c238);

const SCHEME_POWER_SAVER: GUID = GUID::from_u128(0xa184_1308_3541_4fab_bc81_f715_56f2_0b4a);
const SCHEME_BALANCED: GUID = GUID::from_u128(0x381b_4222_f694_41f0_9685_ff5b_b260_df2e);
const SCHEME_HIGH_PERF: GUID = GUID::from_u128(0x8c5e_7fda_e8bf_4a96_9a85_a6e2_3a8c_635c);

type FnGetOverlay = unsafe extern "system" fn(*mut GUID) -> u32;
type FnSetOverlay = unsafe extern "system" fn(*const GUID) -> u32;

struct PowrProfApi {
    _lib: Library,
    get_overlay: Option<FnGetOverlay>,
    set_overlay: Option<FnSetOverlay>,
}

static POWRPROF_API: OnceLock<Option<PowrProfApi>> = OnceLock::new();

fn powrprof_api() -> Option<&'static PowrProfApi> {
    POWRPROF_API
        .get_or_init(|| {
            // SAFETY: loading system `powrprof.dll` strictly from System32 once for process
            // lifetime; `_lib` stays alive inside this `'static` `OnceLock`.
            let lib: Library = unsafe {
                WinLibrary::load_with_flags("powrprof.dll", LOAD_LIBRARY_SEARCH_SYSTEM32.0)
            }
            .ok()?
            .into();
            let get_overlay = unsafe {
                lib.get::<FnGetOverlay>(b"PowerGetEffectiveOverlayScheme\0")
                    .ok()
                    .map(|s| *s)
            };
            let set_overlay = unsafe {
                lib.get::<FnSetOverlay>(b"PowerSetActiveOverlayScheme\0")
                    .ok()
                    .map(|s| *s)
            };
            Some(PowrProfApi {
                _lib: lib,
                get_overlay,
                set_overlay,
            })
        })
        .as_ref()
}

struct OwnedDevInfo(HDEVINFO);

impl Drop for OwnedDevInfo {
    fn drop(&mut self) {
        if !self.0.is_invalid() && self.0.0 != 0 {
            // SAFETY: `self.0` was returned by `SetupDiGetClassDevsW`.
            let _ = unsafe { SetupDiDestroyDeviceInfoList(self.0) };
        }
    }
}

struct OwnedLocalGuid(*mut GUID);

impl Drop for OwnedLocalGuid {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `PowerGetActiveScheme` allocates via `LocalAlloc`.
            let _ = unsafe { LocalFree(Some(HLOCAL(self.0.cast()))) };
        }
    }
}

#[repr(C)]
struct BatteryQueryInformation {
    battery_tag: u32,
    information_level: i32,
    at_rate: i32,
}

#[repr(C)]
#[derive(Default)]
struct BatteryInformation {
    capabilities: u32,
    technology: u8,
    reserved: [u8; 3],
    chemistry: u32,
    designed_capacity: u32,
    full_charged_capacity: u32,
    default_alert1: u32,
    default_alert2: u32,
    critical_bias: u32,
    cycle_count: u32,
}

#[repr(C)]
#[derive(Default)]
struct BatteryWaitStatus {
    battery_tag: u32,
    timeout: u32,
    power_state: u32,
    low_capacity: u32,
    high_capacity: u32,
}

#[repr(C)]
#[derive(Default)]
struct BatteryStatus {
    power_state: u32,
    capacity: u32,
    voltage: u32,
    rate: i32,
}

fn overlay_guid_to_mode(g: GUID) -> PowerMode {
    if g == OVERLAY_EFFICIENCY {
        PowerMode::Efficiency
    } else if g == OVERLAY_PERFORMANCE {
        PowerMode::Performance
    } else {
        PowerMode::Balanced
    }
}

fn scheme_guid_to_mode(g: GUID) -> PowerMode {
    if g == SCHEME_POWER_SAVER {
        PowerMode::Efficiency
    } else if g == SCHEME_HIGH_PERF {
        PowerMode::Performance
    } else {
        PowerMode::Balanced
    }
}

/// Reads the current Windows power mode (`overlay` preferred, legacy scheme fallback).
pub fn read_power_mode() -> PowerMode {
    if let Some(api) = powrprof_api()
        && let Some(get_overlay) = api.get_overlay
    {
        let mut g = GUID::default();
        // SAFETY: `get_overlay` was resolved from `powrprof.dll` kept alive by `POWRPROF_API`.
        if unsafe { get_overlay(&mut g) } == 0 {
            return overlay_guid_to_mode(g);
        }
    }

    let mut ptr: *mut GUID = std::ptr::null_mut();
    // SAFETY: `ptr` is freed via `OwnedLocalGuid` (`LocalFree`).
    let err = unsafe { PowerGetActiveScheme(None, &mut ptr) };
    if err.0 == 0 && !ptr.is_null() {
        let guard = OwnedLocalGuid(ptr);
        let guid = unsafe { *guard.0 };
        return scheme_guid_to_mode(guid);
    }
    PowerMode::Balanced
}

/// Applies the requested Windows power mode (overlay preferred, scheme fallback).
pub fn set_power_mode(target: PowerMode) -> bool {
    let (overlay, scheme) = match target {
        PowerMode::Efficiency => (OVERLAY_EFFICIENCY, SCHEME_POWER_SAVER),
        PowerMode::Balanced => (OVERLAY_BALANCED, SCHEME_BALANCED),
        PowerMode::Performance => (OVERLAY_PERFORMANCE, SCHEME_HIGH_PERF),
    };

    if let Some(api) = powrprof_api()
        && let Some(set_overlay) = api.set_overlay
        // SAFETY: `set_overlay` was resolved from `powrprof.dll` kept alive by `POWRPROF_API`.
        && unsafe { set_overlay(&overlay) } == 0
    {
        return true;
    }

    // SAFETY: valid scheme GUID constant.
    unsafe { PowerSetActiveScheme(None, Some(&scheme)) }.0 == 0
}

/// Cycles power mode: `Efficiency -> Balanced -> Performance -> Efficiency`.
pub fn cycle_power_mode() -> Option<PowerMode> {
    let next = next_power_mode(read_power_mode());
    set_power_mode(next).then_some(next)
}

fn enumerate_battery_paths() -> Vec<String> {
    let mut paths = Vec::new();
    // SAFETY: querying present battery device interfaces; handle owned by `OwnedDevInfo`.
    let Ok(hdev) = (unsafe {
        SetupDiGetClassDevsW(
            Some(&GUID_DEVCLASS_BATTERY),
            PCWSTR::null(),
            None,
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        )
    }) else {
        return paths;
    };
    let dev_info = OwnedDevInfo(hdev);

    for idx in 0..8u32 {
        let mut if_data = SP_DEVICE_INTERFACE_DATA {
            cbSize: std::mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
            ..Default::default()
        };
        if unsafe {
            SetupDiEnumDeviceInterfaces(
                dev_info.0,
                None,
                &GUID_DEVCLASS_BATTERY,
                idx,
                &mut if_data,
            )
        }
        .is_err()
        {
            break;
        }

        let mut req_size = 0u32;
        let _ = unsafe {
            SetupDiGetDeviceInterfaceDetailW(
                dev_info.0,
                &if_data,
                None,
                0,
                Some(&mut req_size),
                None,
            )
        };
        let header_size = std::mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
        if (req_size as usize) < header_size || req_size > 8192 {
            continue;
        }

        // Align backing storage properly for `SP_DEVICE_INTERFACE_DETAIL_DATA_W`.
        let word_count = (req_size as usize).div_ceil(4);
        let mut buf = vec![0u32; word_count];
        let detail_ptr = buf.as_mut_ptr().cast::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
        unsafe {
            (*detail_ptr).cbSize = header_size as u32;
            if SetupDiGetDeviceInterfaceDetailW(
                dev_info.0,
                &if_data,
                Some(detail_ptr),
                req_size,
                None,
                None,
            )
            .is_ok()
            {
                // Project raw flexible-array pointer without forming `&[u16; 1]` and bound to `req_size`.
                let path_ptr = std::ptr::addr_of!((*detail_ptr).DevicePath).cast::<u16>();
                let offset = std::mem::offset_of!(SP_DEVICE_INTERFACE_DETAIL_DATA_W, DevicePath);
                let max_units = (req_size as usize).saturating_sub(offset) / 2;
                let units = std::slice::from_raw_parts(path_ptr, max_units);
                let path = utf16_nul_to_string(units);
                if !path.is_empty() {
                    paths.push(path);
                }
            }
        }
    }

    paths
}

#[derive(Clone, Copy)]
struct CachedBatteryInfo {
    tag: u32,
    capabilities: u32,
    designed_capacity: u32,
    full_charged_capacity: u32,
    refreshed_at: Instant,
}

/// Stateful battery monitor caching device paths and static battery capacity metadata cleanly.
pub struct BatteryMonitor {
    paths: Vec<String>,
    cached_info: Vec<Option<CachedBatteryInfo>>,
    paths_expire: Option<Instant>,
    desktop_no_battery: bool,
}

impl BatteryMonitor {
    pub fn new() -> Self {
        Self {
            paths: Vec::new(),
            cached_info: Vec::new(),
            paths_expire: None,
            desktop_no_battery: false,
        }
    }

    pub fn poll(&mut self) -> BatterySnapshot {
        let mut status = SYSTEM_POWER_STATUS::default();
        // SAFETY: querying OS system power status.
        let status_ok = unsafe { GetSystemPowerStatus(&mut status) }.is_ok();
        let on_ac = if status_ok {
            status.ACLineStatus == 1
        } else {
            true
        };
        let battery_flag_known = status_ok && status.BatteryFlag != BATTERY_FLAG_UNKNOWN;
        let no_system_battery = battery_flag_known && (status.BatteryFlag & 128) != 0;

        // Desktop fast-path: once confirmed absent, skip SetupDi/CreateFile/IOCTL hardware queries
        // while `GetSystemPowerStatus` continues reporting no system battery.
        if no_system_battery && self.desktop_no_battery {
            return BatterySnapshot {
                has_battery: false,
                percent: None,
                on_ac,
                charging: false,
                remaining_secs: None,
                design_mwh: None,
                full_charge_mwh: None,
                health_pct: None,
                wear_pct: None,
                rate_mw: None,
                power_mode: read_power_mode(),
            };
        }
        if !no_system_battery && self.desktop_no_battery {
            self.desktop_no_battery = false;
            self.paths_expire = None;
        }

        let charging = battery_flag_known && (status.BatteryFlag & 8) != 0;
        let percent = if status_ok && status.BatteryLifePercent <= 100 {
            Some(status.BatteryLifePercent)
        } else {
            None
        };
        let remaining_secs = if status_ok && status.BatteryLifeTime != u32::MAX {
            Some(status.BatteryLifeTime)
        } else {
            None
        };
        let power_mode = read_power_mode();

        let now = Instant::now();
        if self.paths_expire.is_none_or(|t| now >= t) {
            self.paths = enumerate_battery_paths();
            self.cached_info.clear();
            self.cached_info.resize(self.paths.len(), None);
            self.paths_expire = Some(
                now + Duration::from_secs(if self.paths.is_empty() { 60 } else { 60 }),
            );
            if self.paths.is_empty() && no_system_battery {
                self.desktop_no_battery = true;
            }
        }

        let mut total_design = 0u32;
        let mut total_full = 0u32;
        let mut combined_caps = 0u32;
        let mut total_rate = 0i32;
        let mut has_rate = false;
        let mut found_battery = (battery_flag_known && !no_system_battery) || percent.is_some();

        for idx in 0..self.paths.len() {
            let path_w = windows::core::HSTRING::from(&self.paths[idx]);
            let Ok(raw_h) = (unsafe {
                CreateFileW(
                    &path_w,
                    (GENERIC_READ | GENERIC_WRITE).0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    None,
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL,
                    None,
                )
            }) else {
                self.paths_expire = None;
                self.cached_info[idx] = None;
                continue;
            };
            let h = OwnedHandle(raw_h);
            if !h.is_valid() {
                continue;
            }

            let timeout = 0u32;
            let mut tag = 0u32;
            let mut returned = 0u32;
            let tag_ok = unsafe {
                DeviceIoControl(
                    h.0,
                    IOCTL_BATTERY_QUERY_TAG,
                    Some((&raw const timeout).cast()),
                    4,
                    Some((&raw mut tag).cast()),
                    4,
                    Some(&mut returned),
                    None,
                )
            }
            .is_ok();
            if !tag_ok || tag == 0 {
                self.cached_info[idx] = None;
                continue;
            }

            found_battery = true;
            let static_info = match self.cached_info[idx] {
                Some(cached)
                    if cached.tag == tag
                        && now.duration_since(cached.refreshed_at)
                            < BATTERY_INFO_REFRESH_INTERVAL =>
                {
                    Some(cached)
                }
                _ => {
                    let qinfo = BatteryQueryInformation {
                        battery_tag: tag,
                        information_level: 0,
                        at_rate: 0,
                    };
                    let mut binfo = BatteryInformation::default();
                    if unsafe {
                        DeviceIoControl(
                            h.0,
                            IOCTL_BATTERY_QUERY_INFORMATION,
                            Some((&raw const qinfo).cast()),
                            std::mem::size_of::<BatteryQueryInformation>() as u32,
                            Some((&raw mut binfo).cast()),
                            std::mem::size_of::<BatteryInformation>() as u32,
                            Some(&mut returned),
                            None,
                        )
                    }
                    .is_ok()
                    {
                        let fresh = CachedBatteryInfo {
                            tag,
                            capabilities: binfo.capabilities,
                            designed_capacity: binfo.designed_capacity,
                            full_charged_capacity: binfo.full_charged_capacity,
                            refreshed_at: now,
                        };
                        self.cached_info[idx] = Some(fresh);
                        Some(fresh)
                    } else {
                        self.cached_info[idx].filter(|c| c.tag == tag)
                    }
                }
            };

            if let Some(info) = static_info {
                if (info.capabilities & BATTERY_CAPACITY_RELATIVE) != 0 {
                    combined_caps |= BATTERY_CAPACITY_RELATIVE;
                } else if info.designed_capacity > 0 && info.full_charged_capacity > 0 {
                    total_design = total_design.saturating_add(info.designed_capacity);
                    total_full = total_full.saturating_add(info.full_charged_capacity);
                }
            }

            let wait = BatteryWaitStatus {
                battery_tag: tag,
                ..Default::default()
            };
            let mut bstatus = BatteryStatus::default();
            if unsafe {
                DeviceIoControl(
                    h.0,
                    IOCTL_BATTERY_QUERY_STATUS,
                    Some((&raw const wait).cast()),
                    std::mem::size_of::<BatteryWaitStatus>() as u32,
                    Some((&raw mut bstatus).cast()),
                    std::mem::size_of::<BatteryStatus>() as u32,
                    Some(&mut returned),
                    None,
                )
            }
            .is_ok()
                && bstatus.rate != BATTERY_UNKNOWN_RATE
            {
                has_rate = true;
                total_rate = total_rate.saturating_add(bstatus.rate);
            }
        }

        let (health_pct, wear_pct) =
            compute_battery_health(total_design, total_full, combined_caps);

        BatterySnapshot {
            has_battery: found_battery,
            percent,
            on_ac,
            charging,
            remaining_secs,
            design_mwh: (total_design > 0).then_some(total_design),
            full_charge_mwh: (total_full > 0).then_some(total_full),
            health_pct,
            wear_pct,
            rate_mw: has_rate.then_some(total_rate),
            power_mode,
        }
    }
}

impl Default for BatteryMonitor {
    fn default() -> Self {
        Self::new()
    }
}

// Keep unused-warning clean on future re-exports.
#[allow(dead_code)]
fn _assert_send_safe(_: *mut c_void) {}
