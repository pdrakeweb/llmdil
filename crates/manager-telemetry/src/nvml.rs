//! NVML-backed telemetry source (primary).
//!
//! Reads the GPUs through the driver's own library, in this process:
//! no child process, no console host, no XML. A poll is a handful of
//! function calls that return in well under a millisecond each, so the
//! cadence is a UI choice rather than a cost — the `nvidia-smi` source
//! it replaces cost a process launch (plus a console host and an
//! antivirus scan) per tick, forever.
//!
//! NVML is loaded **at runtime**, not link time (`LoadLibraryExW` on
//! `nvml.dll`, restricted to System32 so a planted copy beside the
//! executable or on `PATH` is never picked up), because the app must
//! start and run its nvidia-smi fallback on machines where NVML is
//! absent or unusable. Every entry point is resolved up front; if any
//! required one is missing (a driver older than the process-list ABI
//! this module uses) the source reports itself unavailable and the
//! [`crate::store::FallbackSource`] keeps using `nvidia-smi`, exactly as
//! before. A tick that fails at run time (a GPU handle gone, a call
//! refused) falls back for that tick and tries NVML again on the next.
//!
//! ## What is shared with the nvidia-smi source
//!
//! Both produce the same [`GpuSample`] / [`ProcessSample`] values, so
//! nothing downstream can tell them apart except
//! [`GpuSample::source`]: GPU index (the minor number when the driver
//! has one, else enumeration order — the rule the XML parser applies),
//! whole-MiB memory figures, `N/A` readings as `None` (never zero), the
//! driver model that decides which process rows the WDDM fixup
//! rewrites, and process names as full image paths.
//!
//! ## Hung drivers
//!
//! NVML calls can block for a long time when a GPU is wedged (the same
//! failure mode the nvidia-smi source guards with a kill-on-timeout). A
//! blocked call cannot be killed, so each poll runs on a blocking
//! thread under a timeout, and while one is still outstanding the next
//! polls fail fast (and fall back) instead of piling up threads.

use async_trait::async_trait;
#[cfg(test)]
use chrono::Utc;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::{
    DriverModel, GpuSample, PowerAbsence, ProcessSample, TelemetryError, TelemetrySource,
    TelemetrySourceKind,
};

/// Upper bound on one NVML poll (matches the nvidia-smi source's).
pub const NVML_QUERY_TIMEOUT: Duration = Duration::from_secs(15);

/// How long a failed library load/init is remembered before the next
/// poll tries again. Long enough that a machine with no NVIDIA driver
/// does not retry the load every tick; short enough that a driver that
/// was still coming up at boot is picked up without an app restart.
const INIT_RETRY_AFTER: Duration = Duration::from_secs(60);

// ---------------------------------------------------------------------------
// Raw readings -> samples (platform independent, unit-tested)
// ---------------------------------------------------------------------------

/// One NVML call's outcome: the value, or the `nvmlReturn_t` code that
/// refused it.
pub(crate) type Nv<T> = Result<T, i32>;

/// `NVML_ERROR_NOT_SUPPORTED`: the device does not offer this reading
/// (a fan on a passively cooled card, power on some boards).
pub(crate) const NVML_ERROR_NOT_SUPPORTED: i32 = 3;
/// `NVML_VALUE_NOT_AVAILABLE` for the 64-bit per-process memory field:
/// what WDDM reports, because the OS owns that accounting.
pub(crate) const NVML_VALUE_NOT_AVAILABLE: u64 = u64::MAX;
const MIB: u64 = 1024 * 1024;

/// What the per-device NVML calls returned for one GPU.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) struct RawGpu {
    /// Enumeration order (NVML index).
    pub order: u32,
    pub name: Nv<String>,
    pub minor: Nv<u32>,
    /// (total, used) bytes.
    pub memory: Nv<(u64, u64)>,
    /// (gpu %, memory-controller %).
    pub utilization: Nv<(u32, u32)>,
    pub temp_c: Nv<u32>,
    pub power_mw: Nv<u32>,
    pub power_limit_mw: Nv<u32>,
    pub fan_pct: Nv<u32>,
    pub clock_graphics_mhz: Nv<u32>,
    pub clock_mem_mhz: Nv<u32>,
    /// `nvmlDriverModel_t`: 0 = WDDM, 1 = WDM (what nvidia-smi calls TCC).
    pub driver_model: Nv<u32>,
}

/// One entry of an NVML running-process list.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RawProc {
    pub pid: u32,
    pub used_bytes: u64,
}

/// One GPU's readings plus its two process lists.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) struct GpuRead {
    pub gpu: RawGpu,
    pub compute: Nv<Vec<RawProc>>,
    pub graphics: Nv<Vec<RawProc>>,
}

fn mib(bytes: u64) -> u64 {
    bytes / MIB
}

fn refused(index: u32, name: &str, what: &str, rc: i32) -> TelemetryError {
    TelemetryError::NvmlUnavailable(format!(
        "gpu {index} ({name}): NVML refused the required reading '{what}' (code {rc})"
    ))
}

/// The union of a GPU's compute and graphics process lists, one row per
/// pid. When a pid is in both and only one list knows its memory, that
/// figure wins; an unavailable figure stays `None`, never 0.
fn merge_processes(lists: [&[RawProc]; 2]) -> Vec<(u32, Option<u64>)> {
    let mut merged: Vec<(u32, Option<u64>)> = Vec::new();
    for p in lists.iter().flat_map(|l| l.iter()) {
        let bytes = (p.used_bytes != NVML_VALUE_NOT_AVAILABLE).then_some(p.used_bytes);
        match merged.iter_mut().find(|(pid, _)| *pid == p.pid) {
            Some((_, known)) => {
                *known = match (*known, bytes) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (a, b) => a.or(b),
                };
            }
            None => merged.push((p.pid, bytes)),
        }
    }
    merged
}

/// Turn raw readings into the values the store takes. A required
/// reading (memory, utilization, temperature) that NVML refused fails
/// the whole poll — like the XML parser, it never invents a zero — and
/// the fallback source answers that tick.
pub(crate) fn assemble(
    reads: Vec<GpuRead>,
    ts: chrono::DateTime<chrono::Utc>,
    name_of: &mut dyn FnMut(u32) -> String,
) -> Result<(Vec<GpuSample>, Vec<ProcessSample>), TelemetryError> {
    let mut samples = Vec::with_capacity(reads.len());
    let mut processes = Vec::new();
    for read in reads {
        let g = &read.gpu;
        let index = g.minor.unwrap_or(g.order);
        let name = g
            .name
            .clone()
            .unwrap_or_else(|_| format!("gpu-{}", g.order));
        let (total, used) = g.memory.map_err(|rc| refused(index, &name, "memory", rc))?;
        let (gpu_util, mem_util) = g
            .utilization
            .map_err(|rc| refused(index, &name, "utilization", rc))?;
        let temp = g
            .temp_c
            .map_err(|rc| refused(index, &name, "temperature", rc))?;

        // Power is optional (see `PowerAbsence`): the driver saying "not
        // supported" is a hardware state; any other refusal means the
        // reading was not obtained for a reason we do not understand.
        let (power_w, power_absence) = match g.power_mw {
            Ok(mw) => (Some(mw as f32 / 1000.0), None),
            Err(NVML_ERROR_NOT_SUPPORTED) => (None, Some(PowerAbsence::DriverNotAvailable)),
            Err(_) => (None, Some(PowerAbsence::FieldMissing)),
        };
        let driver_model = match g.driver_model {
            Ok(0) => Some(DriverModel::Wddm),
            Ok(1) => Some(DriverModel::Tcc),
            _ => None,
        };
        samples.push(GpuSample {
            index,
            name,
            ts,
            utilization_pct: gpu_util as f32,
            vram_used_mib: mib(used),
            vram_total_mib: mib(total),
            temp_c: temp as f32,
            power_w,
            power_absence,
            stale: false,
            down: false,
            source: TelemetrySourceKind::Nvml,
            mem_util_pct: Some(mem_util as f32),
            fan_pct: g.fan_pct.ok().map(|v| v as f32),
            power_limit_w: g.power_limit_mw.ok().map(|mw| mw as f32 / 1000.0),
            clocks_graphics_mhz: g.clock_graphics_mhz.ok(),
            clocks_mem_mhz: g.clock_mem_mhz.ok(),
            driver_model,
        });

        // Process attribution: either list may be unsupported on its own
        // (TCC cards have no graphics list); both failing for any other
        // reason is a broken query, not an empty GPU.
        let none: Vec<RawProc> = Vec::new();
        let (compute, graphics) = match (&read.compute, &read.graphics) {
            (Ok(c), Ok(gr)) => (c, gr),
            (Ok(c), Err(_)) => (c, &none),
            (Err(_), Ok(gr)) => (&none, gr),
            (Err(a), Err(b)) => {
                if *a == NVML_ERROR_NOT_SUPPORTED && *b == NVML_ERROR_NOT_SUPPORTED {
                    (&none, &none)
                } else {
                    return Err(TelemetryError::NvmlUnavailable(format!(
                        "gpu {index}: NVML refused the process lists (codes {a}, {b})"
                    )));
                }
            }
        };
        for (pid, bytes) in merge_processes([compute, graphics]) {
            processes.push(ProcessSample {
                pid,
                name: name_of(pid),
                vram_mib: bytes.map(mib),
                gpu_index: index,
                backend_id: None,
            });
        }
    }
    Ok((samples, processes))
}

// ---------------------------------------------------------------------------
// The library (Windows)
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod win {
    use super::{GpuRead, Nv, RawGpu, RawProc};
    use crate::TelemetryError;
    use std::ffi::{c_void, CStr};
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HMODULE};
    use windows_sys::Win32::System::LibraryLoader::{
        GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
        LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    type Device = *mut c_void;

    #[repr(C)]
    struct Memory {
        total: u64,
        free: u64,
        used: u64,
    }
    #[repr(C)]
    struct Utilization {
        gpu: u32,
        memory: u32,
    }
    /// `nvmlProcessInfo_t` as the `_v3` process-list calls fill it.
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct ProcessInfo {
        pid: u32,
        used_gpu_memory: u64,
        gpu_instance_id: u32,
        compute_instance_id: u32,
    }

    type InitFn = unsafe extern "system" fn() -> i32;
    type CountFn = unsafe extern "system" fn(*mut u32) -> i32;
    type HandleFn = unsafe extern "system" fn(u32, *mut Device) -> i32;
    type NameFn = unsafe extern "system" fn(Device, *mut u8, u32) -> i32;
    type MemoryFn = unsafe extern "system" fn(Device, *mut Memory) -> i32;
    type UtilFn = unsafe extern "system" fn(Device, *mut Utilization) -> i32;
    type TempFn = unsafe extern "system" fn(Device, u32, *mut u32) -> i32;
    type U32Fn = unsafe extern "system" fn(Device, *mut u32) -> i32;
    type ClockFn = unsafe extern "system" fn(Device, u32, *mut u32) -> i32;
    type DriverModelFn = unsafe extern "system" fn(Device, *mut u32, *mut u32) -> i32;
    type ProcsFn = unsafe extern "system" fn(Device, *mut u32, *mut ProcessInfo) -> i32;

    const SUCCESS: i32 = 0;
    const INSUFFICIENT_SIZE: i32 = 7;
    const CLOCK_GRAPHICS: u32 = 0;
    const CLOCK_MEM: u32 = 2;
    const TEMPERATURE_GPU: u32 = 0;

    /// The resolved entry points of a loaded and initialized NVML. The
    /// module stays loaded for the life of the process (the source is a
    /// process-lifetime singleton), so the function pointers never dangle.
    pub(super) struct Api {
        _module: usize,
        count: CountFn,
        handle: HandleFn,
        name: NameFn,
        memory: MemoryFn,
        util: UtilFn,
        temp: TempFn,
        compute: ProcsFn,
        graphics: ProcsFn,
        power: Option<U32Fn>,
        power_limit: Option<U32Fn>,
        fan: Option<U32Fn>,
        minor: Option<U32Fn>,
        clock: Option<ClockFn>,
        driver_model: Option<DriverModelFn>,
    }

    fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    }

    fn open_library(path: Option<&Path>) -> Result<HMODULE, String> {
        // An absolute path may not be searched for dependencies the
        // default way (the application directory is first): confine that
        // to system locations and the DLL's own directory.
        let absolute_flags = LOAD_LIBRARY_SEARCH_DEFAULT_DIRS | LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR;
        let load_absolute = |p: &Path| -> Result<HMODULE, String> {
            let w = wide(p.as_os_str());
            let h = unsafe { LoadLibraryExW(w.as_ptr(), std::ptr::null_mut(), absolute_flags) };
            if h.is_null() {
                Err(format!("cannot load {}: error {}", p.display(), unsafe {
                    GetLastError()
                }))
            } else {
                Ok(h)
            }
        };
        if let Some(p) = path {
            return load_absolute(p);
        }
        // System32 only: never the application directory or PATH.
        let w = wide(std::ffi::OsStr::new("nvml.dll"));
        let h = unsafe {
            LoadLibraryExW(
                w.as_ptr(),
                std::ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        };
        if !h.is_null() {
            return Ok(h);
        }
        let system32_error = unsafe { GetLastError() };
        // Some driver packages ship NVML only beside nvidia-smi.
        if let Some(pf) = std::env::var_os("ProgramFiles") {
            let p = PathBuf::from(pf)
                .join("NVIDIA Corporation")
                .join("NVSMI")
                .join("nvml.dll");
            if p.is_file() {
                return load_absolute(&p);
            }
        }
        Err(format!(
            "nvml.dll is not in System32 (error {system32_error}) or the NVSMI folder"
        ))
    }

    /// Resolve `name` as a function pointer of type `T`.
    unsafe fn symbol<T: Copy>(module: HMODULE, name: &CStr) -> Option<T> {
        let p = GetProcAddress(module, name.as_ptr() as *const u8)?;
        debug_assert_eq!(std::mem::size_of::<T>(), std::mem::size_of_val(&p));
        Some(std::mem::transmute_copy::<_, T>(&p))
    }

    fn need<T>(found: Option<T>, name: &str) -> Result<T, String> {
        found.ok_or_else(|| format!("nvml.dll has no {name} (driver too old)"))
    }

    fn nv<T>(rc: i32, value: T) -> Nv<T> {
        if rc == SUCCESS {
            Ok(value)
        } else {
            Err(rc)
        }
    }

    impl Api {
        /// Load NVML (from `path` when given, else System32) and run
        /// `nvmlInit_v2`. Any missing required entry point is an error.
        pub(super) fn load(path: Option<&Path>) -> Result<Api, String> {
            let module = open_library(path)?;
            unsafe {
                let init: InitFn = need(symbol(module, c"nvmlInit_v2"), "nvmlInit_v2")?;
                let api = Api {
                    _module: module as usize,
                    count: need(
                        symbol(module, c"nvmlDeviceGetCount_v2"),
                        "nvmlDeviceGetCount_v2",
                    )?,
                    handle: need(
                        symbol(module, c"nvmlDeviceGetHandleByIndex_v2"),
                        "nvmlDeviceGetHandleByIndex_v2",
                    )?,
                    name: need(symbol(module, c"nvmlDeviceGetName"), "nvmlDeviceGetName")?,
                    memory: need(
                        symbol(module, c"nvmlDeviceGetMemoryInfo"),
                        "nvmlDeviceGetMemoryInfo",
                    )?,
                    util: need(
                        symbol(module, c"nvmlDeviceGetUtilizationRates"),
                        "nvmlDeviceGetUtilizationRates",
                    )?,
                    temp: need(
                        symbol(module, c"nvmlDeviceGetTemperature"),
                        "nvmlDeviceGetTemperature",
                    )?,
                    compute: need(
                        symbol(module, c"nvmlDeviceGetComputeRunningProcesses_v3"),
                        "nvmlDeviceGetComputeRunningProcesses_v3",
                    )?,
                    graphics: need(
                        symbol(module, c"nvmlDeviceGetGraphicsRunningProcesses_v3"),
                        "nvmlDeviceGetGraphicsRunningProcesses_v3",
                    )?,
                    power: symbol(module, c"nvmlDeviceGetPowerUsage"),
                    power_limit: symbol(module, c"nvmlDeviceGetPowerManagementLimit"),
                    fan: symbol(module, c"nvmlDeviceGetFanSpeed"),
                    minor: symbol(module, c"nvmlDeviceGetMinorNumber"),
                    clock: symbol(module, c"nvmlDeviceGetClockInfo"),
                    driver_model: symbol(module, c"nvmlDeviceGetDriverModel"),
                };
                let rc = init();
                if rc != SUCCESS {
                    return Err(format!("nvmlInit_v2 failed (code {rc})"));
                }
                Ok(api)
            }
        }

        /// Read every GPU. Blocking; call from a blocking thread.
        pub(super) fn read(&self) -> Result<Vec<GpuRead>, TelemetryError> {
            let unavailable = |msg: String| TelemetryError::NvmlUnavailable(msg);
            let mut count = 0u32;
            let rc = unsafe { (self.count)(&mut count) };
            if rc != SUCCESS {
                return Err(unavailable(format!("device count failed (code {rc})")));
            }
            let mut reads = Vec::with_capacity(count as usize);
            for order in 0..count {
                let mut dev: Device = std::ptr::null_mut();
                let rc = unsafe { (self.handle)(order, &mut dev) };
                if rc != SUCCESS || dev.is_null() {
                    return Err(unavailable(format!(
                        "gpu {order}: no device handle (code {rc})"
                    )));
                }
                reads.push(unsafe { self.read_device(order, dev) });
            }
            Ok(reads)
        }

        unsafe fn read_device(&self, order: u32, dev: Device) -> GpuRead {
            let u32_of = |f: Option<U32Fn>| -> Nv<u32> {
                match f {
                    Some(f) => {
                        let mut v = 0u32;
                        nv(f(dev, &mut v), v)
                    }
                    None => Err(super::NVML_ERROR_NOT_SUPPORTED),
                }
            };
            let clock = |kind: u32| -> Nv<u32> {
                match self.clock {
                    Some(f) => {
                        let mut v = 0u32;
                        nv(f(dev, kind, &mut v), v)
                    }
                    None => Err(super::NVML_ERROR_NOT_SUPPORTED),
                }
            };
            let name = {
                let mut buf = [0u8; 96];
                let rc = (self.name)(dev, buf.as_mut_ptr(), buf.len() as u32);
                let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
                nv(rc, String::from_utf8_lossy(&buf[..len]).trim().to_string())
            };
            let memory = {
                let mut m = Memory {
                    total: 0,
                    free: 0,
                    used: 0,
                };
                nv((self.memory)(dev, &mut m), (m.total, m.used))
            };
            let utilization = {
                let mut u = Utilization { gpu: 0, memory: 0 };
                nv((self.util)(dev, &mut u), (u.gpu, u.memory))
            };
            let temp_c = {
                let mut t = 0u32;
                nv((self.temp)(dev, TEMPERATURE_GPU, &mut t), t)
            };
            let driver_model = match self.driver_model {
                Some(f) => {
                    let (mut current, mut pending) = (0u32, 0u32);
                    nv(f(dev, &mut current, &mut pending), current)
                }
                None => Err(super::NVML_ERROR_NOT_SUPPORTED),
            };
            GpuRead {
                gpu: RawGpu {
                    order,
                    name,
                    minor: u32_of(self.minor),
                    memory,
                    utilization,
                    temp_c,
                    power_mw: u32_of(self.power),
                    power_limit_mw: u32_of(self.power_limit),
                    fan_pct: u32_of(self.fan),
                    clock_graphics_mhz: clock(CLOCK_GRAPHICS),
                    clock_mem_mhz: clock(CLOCK_MEM),
                    driver_model,
                },
                compute: self.processes(self.compute, dev),
                graphics: self.processes(self.graphics, dev),
            }
        }

        /// One running-process list, using NVML's size negotiation: ask
        /// with no room, grow to the count it reports (plus slack for a
        /// process that starts in between), and retry a few times.
        unsafe fn processes(&self, f: ProcsFn, dev: Device) -> Nv<Vec<RawProc>> {
            let mut infos: Vec<ProcessInfo> = Vec::new();
            let mut capacity = 0u32;
            for _ in 0..4 {
                let mut count = capacity;
                let buf = if infos.is_empty() {
                    std::ptr::null_mut()
                } else {
                    infos.as_mut_ptr()
                };
                match f(dev, &mut count, buf) {
                    SUCCESS => {
                        let n = (count as usize).min(infos.len());
                        return Ok(infos[..n]
                            .iter()
                            .map(|p| RawProc {
                                pid: p.pid,
                                used_bytes: p.used_gpu_memory,
                            })
                            .collect());
                    }
                    INSUFFICIENT_SIZE => {
                        capacity = count.saturating_add(8);
                        infos = vec![ProcessInfo::default(); capacity as usize];
                    }
                    other => return Err(other),
                }
            }
            Err(INSUFFICIENT_SIZE)
        }
    }

    /// The full image path of `pid` (what nvidia-smi prints as the
    /// process name on Windows), or an empty name — as nvidia-smi gives —
    /// when the OS will not say.
    pub(super) fn process_name(pid: u32) -> String {
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            return String::new();
        }
        let mut buf = vec![0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len) };
        unsafe { CloseHandle(handle) };
        if ok == 0 {
            return String::new();
        }
        String::from_utf16_lossy(&buf[..len as usize])
    }
}

#[cfg(not(windows))]
mod win {
    use super::GpuRead;
    use crate::TelemetryError;
    use std::path::Path;

    /// NVML is only wired on Windows builds of this app.
    pub(super) struct Api;

    impl Api {
        pub(super) fn load(_path: Option<&Path>) -> Result<Api, String> {
            Err("NVML is only available on Windows builds of this app".to_string())
        }

        pub(super) fn read(&self) -> Result<Vec<GpuRead>, TelemetryError> {
            Err(TelemetryError::NvmlUnavailable(
                "NVML is only available on Windows builds of this app".to_string(),
            ))
        }
    }

    pub(super) fn process_name(_pid: u32) -> String {
        String::new()
    }
}

// ---------------------------------------------------------------------------
// The source
// ---------------------------------------------------------------------------

enum NvmlState {
    /// No load attempted yet.
    Uninit,
    /// The load or init failed; the reason is remembered so a machine
    /// without NVML does not retry the load on every poll tick, and the
    /// next attempt waits [`INIT_RETRY_AFTER`].
    Failed { reason: String, at: Instant },
    /// Library loaded and initialized.
    Ready(Arc<win::Api>),
}

struct Inner {
    state: Mutex<NvmlState>,
    /// Load this exact library instead of System32's (tests).
    library: Option<PathBuf>,
    /// A poll is running on a blocking thread (see the module docs).
    busy: AtomicBool,
}

impl Inner {
    fn api(&self) -> Result<Arc<win::Api>, TelemetryError> {
        // A poisoned mutex means a previous holder panicked; the state is
        // still readable, so recover rather than panicking the poll loop.
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let NvmlState::Ready(api) = &*state {
            return Ok(api.clone());
        }
        if let NvmlState::Failed { reason, at } = &*state {
            if at.elapsed() < INIT_RETRY_AFTER {
                return Err(TelemetryError::NvmlUnavailable(reason.clone()));
            }
        }
        match win::Api::load(self.library.as_deref()) {
            Ok(api) => {
                let api = Arc::new(api);
                *state = NvmlState::Ready(api.clone());
                Ok(api)
            }
            Err(reason) => {
                *state = NvmlState::Failed {
                    reason: reason.clone(),
                    at: Instant::now(),
                };
                Err(TelemetryError::NvmlUnavailable(reason))
            }
        }
    }

    fn query(&self) -> Result<(Vec<GpuSample>, Vec<ProcessSample>), TelemetryError> {
        let api = self.api()?;
        let reads = api.read()?;
        assemble(reads, chrono::Utc::now(), &mut win::process_name)
    }
}

/// Clears [`Inner::busy`] when the blocking poll ends — also after the
/// awaiting side gave up on it.
struct BusyGuard(Arc<Inner>);

impl BusyGuard {
    fn acquire(inner: &Arc<Inner>) -> Result<BusyGuard, TelemetryError> {
        if inner.busy.swap(true, Ordering::AcqRel) {
            return Err(TelemetryError::NvmlUnavailable(
                "a previous NVML poll is still running".to_string(),
            ));
        }
        Ok(BusyGuard(inner.clone()))
    }
}

impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.0.busy.store(false, Ordering::Release);
    }
}

/// NVML-backed source (primary).
pub struct NvmlSource {
    inner: Arc<Inner>,
}

impl NvmlSource {
    pub fn new() -> Self {
        Self::build(None)
    }

    /// A source that loads this exact library instead of System32's.
    #[cfg(test)]
    pub(crate) fn with_library_path(path: impl Into<PathBuf>) -> Self {
        Self::build(Some(path.into()))
    }

    fn build(library: Option<PathBuf>) -> Self {
        Self {
            inner: Arc::new(Inner {
                state: Mutex::new(NvmlState::Uninit),
                library,
                busy: AtomicBool::new(false),
            }),
        }
    }

    /// Load and initialize NVML if that has not happened. A failure is
    /// remembered for [`INIT_RETRY_AFTER`] and returned without retrying
    /// the load.
    pub fn try_init(&self) -> Result<(), TelemetryError> {
        self.inner.api().map(|_| ())
    }

    /// Reports whether NVML is loaded and initialized.
    pub fn is_ready(&self) -> bool {
        matches!(
            *self.inner.state.lock().unwrap_or_else(|e| e.into_inner()),
            NvmlState::Ready(_)
        )
    }
}

impl Default for NvmlSource {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl TelemetrySource for NvmlSource {
    fn kind(&self) -> TelemetrySourceKind {
        TelemetrySourceKind::Nvml
    }

    async fn sample(&self) -> Result<Vec<GpuSample>, TelemetryError> {
        let (samples, _) = self.sample_with_processes().await?;
        Ok(samples)
    }

    async fn processes(&self) -> Result<Vec<ProcessSample>, TelemetryError> {
        let (_, processes) = self.sample_with_processes().await?;
        Ok(processes)
    }

    async fn sample_with_processes(
        &self,
    ) -> Result<(Vec<GpuSample>, Vec<ProcessSample>), TelemetryError> {
        let guard = BusyGuard::acquire(&self.inner)?;
        let inner = self.inner.clone();
        let task = tokio::task::spawn_blocking(move || {
            let _guard = guard;
            inner.query()
        });
        match tokio::time::timeout(NVML_QUERY_TIMEOUT, task).await {
            Ok(Ok(result)) => result,
            Ok(Err(e)) => Err(TelemetryError::NvmlUnavailable(format!(
                "NVML poll task failed: {e}"
            ))),
            Err(_) => Err(TelemetryError::NvmlUnavailable(format!(
                "NVML poll did not finish within {}s",
                NVML_QUERY_TIMEOUT.as_secs()
            ))),
        }
    }
}

/// Convenience constructor for tests that need a timestamped sample.
#[cfg(test)]
pub(crate) fn test_sample(index: u32) -> GpuSample {
    let mut s = GpuSample::fresh(
        index,
        "test-gpu",
        10.0,
        1024,
        16384,
        50.0,
        60.0,
        TelemetrySourceKind::Nvml,
    );
    s.ts = Utc::now();
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A library path that cannot exist, so the load fails on any machine
    /// (including ones with an NVIDIA driver).
    fn missing_library() -> NvmlSource {
        NvmlSource::with_library_path(std::env::temp_dir().join("llmdil-no-such-dir/nvml.dll"))
    }

    #[test]
    fn try_init_reports_unavailable_without_nvml() {
        let src = missing_library();
        let err = src.try_init().expect_err("no NVML at that path");
        assert!(matches!(err, TelemetryError::NvmlUnavailable(_)));
        assert!(!src.is_ready());
    }

    #[test]
    fn init_failure_is_cached() {
        let src = missing_library();
        let first = src.try_init().expect_err("expected failure").to_string();
        let second = src
            .try_init()
            .expect_err("expected cached failure")
            .to_string();
        assert_eq!(
            first, second,
            "failure reason must be cached, not recomputed"
        );
    }

    #[tokio::test]
    async fn sample_without_nvml_errors() {
        let src = missing_library();
        let err = src.sample().await.expect_err("expected NvmlUnavailable");
        assert!(matches!(err, TelemetryError::NvmlUnavailable(_)));
        let err = src.processes().await.expect_err("expected NvmlUnavailable");
        assert!(matches!(err, TelemetryError::NvmlUnavailable(_)));
    }

    #[test]
    fn kind_is_nvml() {
        assert_eq!(NvmlSource::new().kind(), TelemetrySourceKind::Nvml);
    }

    /// While a poll is outstanding (a wedged driver), the next ones fail
    /// fast instead of stacking blocked threads; the fallback answers.
    #[tokio::test]
    async fn an_outstanding_poll_fails_the_next_fast() {
        let src = missing_library();
        src.inner.busy.store(true, Ordering::Release);
        let err = src
            .sample_with_processes()
            .await
            .expect_err("busy source must refuse");
        assert!(err.to_string().contains("still running"), "{err}");
        // A refused poll does not clear the flag that belongs to the
        // outstanding one.
        assert!(src.inner.busy.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn a_finished_poll_releases_the_busy_flag() {
        let src = missing_library();
        let _ = src.sample_with_processes().await;
        assert!(!src.inner.busy.load(Ordering::Acquire));
    }

    // --- raw readings -> samples ---

    fn ok_gpu(order: u32, minor: Nv<u32>, name: &str, model: Nv<u32>) -> RawGpu {
        RawGpu {
            order,
            name: Ok(name.to_string()),
            minor,
            memory: Ok((16_384 * MIB, 3_965 * MIB + 12_345)),
            utilization: Ok((10, 4)),
            temp_c: Ok(51),
            power_mw: Ok(42_060),
            power_limit_mw: Ok(140_000),
            fan_pct: Ok(41),
            clock_graphics_mhz: Ok(1560),
            clock_mem_mhz: Ok(7001),
            driver_model: model,
        }
    }

    fn read(gpu: RawGpu, compute: Nv<Vec<RawProc>>, graphics: Nv<Vec<RawProc>>) -> GpuRead {
        GpuRead {
            gpu,
            compute,
            graphics,
        }
    }

    fn names(pid: u32) -> String {
        format!("C:\\bin\\p{pid}.exe")
    }

    #[test]
    fn readings_become_a_sample() {
        let ts = chrono::Utc::now();
        let (samples, procs) = assemble(
            vec![read(
                ok_gpu(1, Err(NVML_ERROR_NOT_SUPPORTED), "NVIDIA RTX A4000", Ok(0)),
                Ok(vec![]),
                Ok(vec![]),
            )],
            ts,
            &mut names,
        )
        .unwrap();
        assert!(procs.is_empty());
        let s = &samples[0];
        assert_eq!(s.index, 1, "no minor number: enumeration order");
        assert_eq!(s.name, "NVIDIA RTX A4000");
        assert_eq!(s.ts, ts);
        assert_eq!(s.vram_total_mib, 16_384);
        assert_eq!(s.vram_used_mib, 3_965, "whole MiB, rounded down");
        assert_eq!(s.utilization_pct, 10.0);
        assert_eq!(s.mem_util_pct, Some(4.0));
        assert_eq!(s.temp_c, 51.0);
        assert!((s.power_w.unwrap() - 42.06).abs() < 1e-3);
        assert_eq!(s.power_absence, None);
        assert_eq!(s.power_limit_w, Some(140.0));
        assert_eq!(s.fan_pct, Some(41.0));
        assert_eq!(s.clocks_graphics_mhz, Some(1560));
        assert_eq!(s.clocks_mem_mhz, Some(7001));
        assert_eq!(s.driver_model, Some(DriverModel::Wddm));
        assert_eq!(s.source, TelemetrySourceKind::Nvml);
        assert!(!s.stale && !s.down);
    }

    #[test]
    fn a_minor_number_names_the_gpu() {
        let (samples, _) = assemble(
            vec![read(
                ok_gpu(0, Ok(5), "Card", Ok(1)),
                Ok(vec![]),
                Ok(vec![]),
            )],
            chrono::Utc::now(),
            &mut names,
        )
        .unwrap();
        assert_eq!(samples[0].index, 5);
        assert_eq!(samples[0].driver_model, Some(DriverModel::Tcc));
    }

    #[test]
    fn unsupported_readings_are_none_not_zero() {
        let mut gpu = ok_gpu(0, Err(3), "Tesla P100-PCIE-16GB", Err(3));
        gpu.power_mw = Err(NVML_ERROR_NOT_SUPPORTED);
        gpu.fan_pct = Err(NVML_ERROR_NOT_SUPPORTED);
        gpu.power_limit_mw = Err(NVML_ERROR_NOT_SUPPORTED);
        gpu.clock_graphics_mhz = Err(3);
        let (samples, _) = assemble(
            vec![read(gpu, Ok(vec![]), Err(NVML_ERROR_NOT_SUPPORTED))],
            chrono::Utc::now(),
            &mut names,
        )
        .unwrap();
        let s = &samples[0];
        assert_eq!(s.power_w, None);
        assert_eq!(s.power_absence, Some(PowerAbsence::DriverNotAvailable));
        assert_eq!(s.fan_pct, None);
        assert_eq!(s.power_limit_w, None);
        assert_eq!(s.clocks_graphics_mhz, None);
        assert_eq!(s.driver_model, None);
    }

    #[test]
    fn a_power_refusal_that_is_not_unsupported_is_a_missing_field() {
        let mut gpu = ok_gpu(0, Err(3), "Card", Ok(0));
        gpu.power_mw = Err(999);
        let (samples, _) = assemble(
            vec![read(gpu, Ok(vec![]), Ok(vec![]))],
            chrono::Utc::now(),
            &mut names,
        )
        .unwrap();
        assert_eq!(samples[0].power_absence, Some(PowerAbsence::FieldMissing));
    }

    #[test]
    fn a_refused_required_reading_fails_the_poll_and_names_it() {
        for (what, mutate) in [
            (
                "memory",
                Box::new(|g: &mut RawGpu| g.memory = Err(15)) as Box<dyn Fn(&mut RawGpu)>,
            ),
            (
                "utilization",
                Box::new(|g: &mut RawGpu| g.utilization = Err(15)),
            ),
            ("temperature", Box::new(|g: &mut RawGpu| g.temp_c = Err(15))),
        ] {
            let mut gpu = ok_gpu(0, Err(3), "NVIDIA RTX A4000", Ok(0));
            mutate(&mut gpu);
            let err = assemble(
                vec![read(gpu, Ok(vec![]), Ok(vec![]))],
                chrono::Utc::now(),
                &mut names,
            )
            .expect_err("a required reading must not become zero");
            assert!(matches!(err, TelemetryError::NvmlUnavailable(_)), "{err}");
            let msg = err.to_string();
            assert!(msg.contains(what), "{msg}");
            assert!(msg.contains("NVIDIA RTX A4000"), "{msg}");
        }
    }

    fn proc(pid: u32, bytes: u64) -> RawProc {
        RawProc {
            pid,
            used_bytes: bytes,
        }
    }

    #[test]
    fn process_lists_merge_by_pid_and_keep_unknown_memory_unknown() {
        let (_, procs) = assemble(
            vec![read(
                ok_gpu(0, Ok(0), "Card", Ok(0)),
                // compute: 11 measured, 12 unavailable
                Ok(vec![
                    proc(11, 2048 * MIB),
                    proc(12, NVML_VALUE_NOT_AVAILABLE),
                ]),
                // graphics: 11 again (unavailable here), 12 again (measured), 13 new
                Ok(vec![
                    proc(11, NVML_VALUE_NOT_AVAILABLE),
                    proc(12, 512 * MIB),
                    proc(13, NVML_VALUE_NOT_AVAILABLE),
                ]),
            )],
            chrono::Utc::now(),
            &mut names,
        )
        .unwrap();
        assert_eq!(procs.len(), 3, "one row per pid: {procs:?}");
        let row = |pid: u32| procs.iter().find(|p| p.pid == pid).unwrap();
        assert_eq!(row(11).vram_mib, Some(2048));
        assert_eq!(row(12).vram_mib, Some(512), "the list that knows wins");
        assert_eq!(row(13).vram_mib, None, "unavailable is unknown, not 0");
        assert_eq!(row(11).name, "C:\\bin\\p11.exe");
        assert!(procs
            .iter()
            .all(|p| p.gpu_index == 0 && p.backend_id.is_none()));
    }

    #[test]
    fn process_rows_carry_their_gpus_index() {
        let (_, procs) = assemble(
            vec![
                read(
                    ok_gpu(0, Ok(0), "A", Ok(1)),
                    Ok(vec![proc(7, MIB)]),
                    Err(NVML_ERROR_NOT_SUPPORTED),
                ),
                read(
                    ok_gpu(1, Ok(1), "B", Ok(0)),
                    Ok(vec![proc(7, 2 * MIB)]),
                    Ok(vec![]),
                ),
            ],
            chrono::Utc::now(),
            &mut names,
        )
        .unwrap();
        // One pid on two GPUs (a tensor split) is two rows, not one.
        assert_eq!(procs.len(), 2);
        assert_eq!((procs[0].gpu_index, procs[0].vram_mib), (0, Some(1)));
        assert_eq!((procs[1].gpu_index, procs[1].vram_mib), (1, Some(2)));
    }

    #[test]
    fn one_unsupported_process_list_is_not_an_error() {
        let ok = assemble(
            vec![read(
                ok_gpu(0, Ok(0), "Card", Ok(1)),
                Ok(vec![proc(5, MIB)]),
                Err(NVML_ERROR_NOT_SUPPORTED),
            )],
            chrono::Utc::now(),
            &mut names,
        );
        assert_eq!(ok.unwrap().1.len(), 1);
        let both_unsupported = assemble(
            vec![read(
                ok_gpu(0, Ok(0), "Card", Ok(1)),
                Err(NVML_ERROR_NOT_SUPPORTED),
                Err(NVML_ERROR_NOT_SUPPORTED),
            )],
            chrono::Utc::now(),
            &mut names,
        );
        assert!(both_unsupported.unwrap().1.is_empty());
    }

    #[test]
    fn both_process_lists_failing_for_real_fails_the_poll() {
        let err = assemble(
            vec![read(ok_gpu(0, Ok(0), "Card", Ok(1)), Err(999), Err(999))],
            chrono::Utc::now(),
            &mut names,
        )
        .expect_err("a broken process query must not read as an idle GPU");
        assert!(err.to_string().contains("process lists"), "{err}");
    }

    /// The reason this module exists: on a machine with an NVIDIA driver
    /// the real NVML answers, and what it says matches what nvidia-smi
    /// says about the same GPUs. Skips (loudly) where either is absent.
    #[cfg(windows)]
    #[tokio::test]
    async fn real_nvml_agrees_with_nvidia_smi() {
        let nvml = NvmlSource::new();
        let (samples, procs) = match nvml.sample_with_processes().await {
            Ok(out) => out,
            Err(e) => {
                eprintln!("skipping: NVML not usable here: {e}");
                return;
            }
        };
        let smi = crate::NvidiaSmiSource::default();
        let (smi_samples, smi_procs) = match smi.sample_with_processes().await {
            Ok(out) => out,
            Err(e) => {
                eprintln!("skipping: nvidia-smi not usable here: {e}");
                return;
            }
        };
        eprintln!("nvml: {samples:#?}\nsmi: {smi_samples:#?}");
        eprintln!("nvml procs: {procs:#?}\nsmi procs: {smi_procs:#?}");
        assert_eq!(samples.len(), smi_samples.len(), "same GPU count");
        for (n, s) in samples.iter().zip(&smi_samples) {
            assert_eq!(n.index, s.index, "{} vs {}", n.name, s.name);
            assert_eq!(n.name, s.name);
            assert_eq!(n.vram_total_mib, s.vram_total_mib);
            assert_eq!(n.driver_model, s.driver_model, "{}", n.name);
            assert_eq!(n.power_limit_w.is_some(), s.power_limit_w.is_some());
            assert_eq!(n.fan_pct.is_some(), s.fan_pct.is_some(), "{}", n.name);
            assert!(
                n.vram_used_mib.abs_diff(s.vram_used_mib) <= 512,
                "{}: nvml {} MiB used vs smi {}",
                n.name,
                n.vram_used_mib,
                s.vram_used_mib
            );
            assert!((n.temp_c - s.temp_c).abs() <= 10.0, "{}", n.name);
        }
        // Processes come and go between the two reads, so compare the
        // rows both sources saw: same GPU, same name, same memory figure.
        // nvidia-smi gives an empty name for a process it may not open;
        // NVML's side can resolve more of them (limited-information
        // access reaches elevated processes), never fewer.
        let mut compared = 0;
        for p in &procs {
            if let Some(q) = smi_procs
                .iter()
                .find(|q| q.pid == p.pid && q.gpu_index == p.gpu_index)
            {
                compared += 1;
                if !q.name.is_empty() {
                    assert_eq!(
                        p.name.to_lowercase(),
                        q.name.to_lowercase(),
                        "pid {}",
                        p.pid
                    );
                }
                assert_eq!(p.vram_mib.is_some(), q.vram_mib.is_some(), "pid {}", p.pid);
            }
        }
        eprintln!("compared {compared} process rows present in both sources");
        // The same set of (pid, gpu) rows, give or take processes that
        // started or exited between the two reads.
        let key = |p: &ProcessSample| (p.pid, p.gpu_index);
        let nvml_keys: std::collections::BTreeSet<_> = procs.iter().map(key).collect();
        let smi_keys: std::collections::BTreeSet<_> = smi_procs.iter().map(key).collect();
        let only_one_side = nvml_keys.symmetric_difference(&smi_keys).count();
        assert!(
            only_one_side <= 4,
            "process sets differ too much: nvml-only/smi-only = {:?} / {:?}",
            nvml_keys.difference(&smi_keys).collect::<Vec<_>>(),
            smi_keys.difference(&nvml_keys).collect::<Vec<_>>()
        );
    }
}
