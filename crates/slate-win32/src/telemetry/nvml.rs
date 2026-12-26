//! Dynamic `nvml.dll` loader (GPU index 0) with RAII shutdown and 30 s retry backoff.

use std::ffi::c_void;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use libloading::Library;
use libloading::os::windows::Library as WinLibrary;
use slate_core::{GpuSnapshot, SensorSource};
use windows::Win32::System::LibraryLoader::{
    LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32,
};

const RETRY_INTERVAL: Duration = Duration::from_secs(30);
const NVML_ERROR_NOT_SUPPORTED: i32 = 3;

#[repr(C)]
#[derive(Default)]
struct NvmlUtilization {
    gpu: u32,
    memory: u32,
}

#[repr(C)]
#[derive(Default)]
struct NvmlMemory {
    total: u64,
    free: u64,
    used: u64,
}

type FnNvmlInitV2 = unsafe extern "C" fn() -> i32;
type FnNvmlShutdown = unsafe extern "C" fn() -> i32;
type FnGetHandle = unsafe extern "C" fn(u32, *mut *mut c_void) -> i32;
type FnGetUtil = unsafe extern "C" fn(*mut c_void, *mut NvmlUtilization) -> i32;
type FnGetMem = unsafe extern "C" fn(*mut c_void, *mut NvmlMemory) -> i32;
type FnGetTemp = unsafe extern "C" fn(*mut c_void, u32, *mut u32) -> i32;
type FnGetPower = unsafe extern "C" fn(*mut c_void, *mut u32) -> i32;
type FnGetFan = unsafe extern "C" fn(*mut c_void, *mut u32) -> i32;

struct ActiveNvml {
    _lib: Library,
    device: *mut c_void,
    shutdown: Option<FnNvmlShutdown>,
    get_util: FnGetUtil,
    get_mem: FnGetMem,
    get_temp: Option<FnGetTemp>,
    get_power: Option<FnGetPower>,
    get_fan: Option<FnGetFan>,
    power_unsupported: bool,
    fan_unsupported: bool,
}

impl Drop for ActiveNvml {
    fn drop(&mut self) {
        // SAFETY: `Drop::drop` runs before `_lib` is dropped and unmapped.
        if let Some(shutdown) = self.shutdown {
            unsafe {
                let _ = shutdown();
            }
        }
    }
}

/// Safe wrapper over dynamically loaded `nvml.dll`.
pub(crate) struct NvmlClient {
    active: Option<ActiveNvml>,
    next_retry: Option<Instant>,
}

fn load_nvml_library() -> Option<Library> {
    // SAFETY: loading `nvml.dll` strictly from System32 (never CWD) prevents DLL hijacking.
    if let Ok(lib) =
        unsafe { WinLibrary::load_with_flags("nvml.dll", LOAD_LIBRARY_SEARCH_SYSTEM32.0) }
    {
        return Some(lib.into());
    }
    let nvsmi_path = std::env::var_os("ProgramFiles")
        .map(PathBuf::from)
        .map(|p| p.join(r"NVIDIA Corporation\NVSMI\nvml.dll"))?;
    if !nvsmi_path.is_file() {
        return None;
    }
    // SAFETY: explicit absolute NVSMI path loaded with restricted DLL search directories.
    unsafe {
        WinLibrary::load_with_flags(
            &nvsmi_path,
            (LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32).0,
        )
    }
    .ok()
    .map(Into::into)
}

impl NvmlClient {
    pub(crate) fn new() -> Self {
        Self {
            active: None,
            next_retry: None,
        }
    }

    pub(crate) fn poll(&mut self, now: Instant) -> Option<GpuSnapshot> {
        if self.active.is_none() {
            if self.next_retry.is_some_and(|t| now < t) {
                return None;
            }
            if !self.try_init() {
                self.next_retry = Some(now + RETRY_INTERVAL);
                return None;
            }
        }

        let res = self.read_device();
        if res.is_none() {
            // Drop cleanly calls `nvmlShutdown`, then back off for 30 s.
            self.active = None;
            self.next_retry = Some(now + RETRY_INTERVAL);
        }
        res
    }

    fn try_init(&mut self) -> bool {
        let Some(lib) = load_nvml_library() else {
            return false;
        };
        let init_ok = unsafe {
            lib.get::<FnNvmlInitV2>(b"nvmlInit_v2\0")
                .is_ok_and(|f| f() == 0)
        };
        if !init_ok {
            return false;
        }
        let shutdown = unsafe { lib.get::<FnNvmlShutdown>(b"nvmlShutdown\0").ok().map(|s| *s) };
        let mut device: *mut c_void = std::ptr::null_mut();
        let handle_ok = unsafe {
            lib.get::<FnGetHandle>(b"nvmlDeviceGetHandleByIndex_v2\0")
                .is_ok_and(|f| f(0, &mut device) == 0 && !device.is_null())
        };
        if !handle_ok {
            if let Some(s) = shutdown {
                unsafe {
                    let _ = s();
                }
            }
            return false;
        }

        // Resolve and cache all 5 polling function pointers once (zero GetProcAddress per tick).
        let get_util = unsafe {
            lib.get::<FnGetUtil>(b"nvmlDeviceGetUtilizationRates\0")
                .ok()
                .map(|s| *s)
        };
        let get_mem = unsafe {
            lib.get::<FnGetMem>(b"nvmlDeviceGetMemoryInfo\0")
                .ok()
                .map(|s| *s)
        };
        let (Some(get_util), Some(get_mem)) = (get_util, get_mem) else {
            if let Some(s) = shutdown {
                unsafe {
                    let _ = s();
                }
            }
            return false;
        };
        let get_temp = unsafe {
            lib.get::<FnGetTemp>(b"nvmlDeviceGetTemperature\0")
                .ok()
                .map(|s| *s)
        };
        let get_power = unsafe {
            lib.get::<FnGetPower>(b"nvmlDeviceGetPowerUsage\0")
                .ok()
                .map(|s| *s)
        };
        let get_fan = unsafe {
            lib.get::<FnGetFan>(b"nvmlDeviceGetFanSpeed\0")
                .ok()
                .map(|s| *s)
        };

        self.active = Some(ActiveNvml {
            _lib: lib,
            device,
            shutdown,
            get_util,
            get_mem,
            get_temp,
            get_power,
            get_fan,
            power_unsupported: false,
            fan_unsupported: false,
        });
        self.next_retry = None;
        true
    }

    fn read_device(&mut self) -> Option<GpuSnapshot> {
        let nvml = self.active.as_mut()?;
        let mut util = NvmlUtilization::default();
        let mut mem = NvmlMemory::default();
        let mut temp_c = 0u32;
        let mut power_mw = 0u32;
        let mut fan_pct = 0u32;

        // SAFETY: `nvml.device` and all cached function pointers belong to `nvml._lib`.
        unsafe {
            if (nvml.get_util)(nvml.device, &mut util) != 0
                || (nvml.get_mem)(nvml.device, &mut mem) != 0
                || mem.total == 0
            {
                return None;
            }

            let temp = nvml
                .get_temp
                .and_then(|f| (f(nvml.device, 0, &mut temp_c) == 0).then_some(f64::from(temp_c)));

            let power_w = if nvml.power_unsupported {
                None
            } else {
                nvml.get_power.and_then(|f| {
                    let rc = f(nvml.device, &mut power_mw);
                    if rc == 0 {
                        Some((f64::from(power_mw) / 1000.0).round())
                    } else {
                        if rc == NVML_ERROR_NOT_SUPPORTED {
                            nvml.power_unsupported = true;
                        }
                        None
                    }
                })
            };

            let fan_value = if nvml.fan_unsupported {
                None
            } else {
                nvml.get_fan.and_then(|f| {
                    let rc = f(nvml.device, &mut fan_pct);
                    if rc == 0 {
                        Some(fan_pct)
                    } else {
                        if rc == NVML_ERROR_NOT_SUPPORTED {
                            nvml.fan_unsupported = true;
                        }
                        None
                    }
                })
            };

            Some(GpuSnapshot {
                usage_pct: f64::from(util.gpu),
                vram_used_mib: Some(mem.used / 1_048_576),
                vram_total_mib: Some(mem.total / 1_048_576),
                temp_c: temp,
                power_w,
                fan_value,
                fan_unit: "%",
                source: Some(SensorSource::Nvml),
                paused_on_battery: false,
            })
        }
    }
}
