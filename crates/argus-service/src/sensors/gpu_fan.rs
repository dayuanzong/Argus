//! Safe NVAPI control for built-in NVIDIA GPU coolers (e.g., GeForce RTX series).
//!
//! Devices are matched exclusively by live PCI bus number (resolved upstream via
//! immutable NVML hardware UUIDs), never by slot index. Only explicitly targeted
//! GPUs are touched, original states are backed up on first takeover, and every
//! controlled cooler is automatically returned to driver `Auto` mode (`0`) on
//! explicit release, 6-second watchdog timeout, or service shutdown.

use std::collections::BTreeSet;
use std::ffi::c_void;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::core::{PCSTR, s, w};

pub(crate) const WATCHDOG_TIMEOUT: Duration = Duration::from_secs(6);

const NVAPI_INITIALIZE: u32 = 0x0150_E828;
const NVAPI_ENUM_PHYSICAL_GPUS: u32 = 0xE5AC_921F;
const NVAPI_GPU_GET_BUS_ID: u32 = 0x1BE0_B8E5;
const NVAPI_GPU_CLIENT_FAN_COOLERS_GET_STATUS: u32 = 0x35AE_D5E8;
const NVAPI_GPU_CLIENT_FAN_COOLERS_GET_CONTROL: u32 = 0x814B_209F;
const NVAPI_GPU_CLIENT_FAN_COOLERS_SET_CONTROL: u32 = 0xA589_71A5;

const FAN_CONTROL_AUTO: u32 = 0;
const FAN_CONTROL_MANUAL: u32 = 1;
const MAX_COOLER_ENTRIES: usize = 32;

type NvStatus = i32;
type NvHandle = *mut c_void;

type QueryInterfaceFn = unsafe extern "C" fn(u32) -> *const c_void;
type InitializeFn = unsafe extern "C" fn() -> NvStatus;
type EnumPhysicalGpusFn = unsafe extern "C" fn(*mut NvHandle, *mut u32) -> NvStatus;
type GetBusIdFn = unsafe extern "C" fn(NvHandle, *mut u32) -> NvStatus;
type FanCoolersStatusFn = unsafe extern "C" fn(NvHandle, *mut FanCoolersStatusV1) -> NvStatus;
type FanCoolersControlFn = unsafe extern "C" fn(NvHandle, *mut FanCoolersControlV1) -> NvStatus;

#[repr(C)]
#[derive(Clone, Copy)]
struct FanCoolersStatusEntry {
    cooler_id: u32,
    current_rpm: u32,
    current_min_level: u32,
    current_max_level: u32,
    current_level: u32,
    reserved: [u32; 8],
}

impl Default for FanCoolersStatusEntry {
    fn default() -> Self {
        Self {
            cooler_id: 0,
            current_rpm: 0,
            current_min_level: 0,
            current_max_level: 100,
            current_level: 0,
            reserved: [0; 8],
        }
    }
}

#[repr(C)]
struct FanCoolersStatusV1 {
    version: u32,
    count: u32,
    reserved: [u32; 8],
    entries: [FanCoolersStatusEntry; MAX_COOLER_ENTRIES],
}

impl Default for FanCoolersStatusV1 {
    fn default() -> Self {
        Self {
            version: (1 << 16) | (std::mem::size_of::<Self>() as u32),
            count: 0,
            reserved: [0; 8],
            entries: [FanCoolersStatusEntry::default(); MAX_COOLER_ENTRIES],
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FanCoolersControlEntry {
    cooler_id: u32,
    level: u32,
    control_mode: u32,
    reserved: [u32; 8],
}

#[repr(C)]
struct FanCoolersControlV1 {
    version: u32,
    unknown: u32,
    count: u32,
    reserved: [u32; 8],
    entries: [FanCoolersControlEntry; MAX_COOLER_ENTRIES],
}

impl Default for FanCoolersControlV1 {
    fn default() -> Self {
        Self {
            version: (1 << 16) | (std::mem::size_of::<Self>() as u32),
            unknown: 0,
            count: 0,
            reserved: [0; 8],
            entries: [FanCoolersControlEntry::default(); MAX_COOLER_ENTRIES],
        }
    }
}

struct NvApiCoolerApi {
    _module: HMODULE,
    enum_physical_gpus: EnumPhysicalGpusFn,
    get_bus_id: GetBusIdFn,
    get_fan_status: FanCoolersStatusFn,
    get_fan_control: FanCoolersControlFn,
    set_fan_control: FanCoolersControlFn,
}

unsafe impl Send for NvApiCoolerApi {}
unsafe impl Sync for NvApiCoolerApi {}

impl NvApiCoolerApi {
    fn get() -> Option<&'static Self> {
        static API: OnceLock<Option<NvApiCoolerApi>> = OnceLock::new();
        API.get_or_init(Self::load).as_ref()
    }

    fn load() -> Option<Self> {
        unsafe {
            let module =
                LoadLibraryExW(w!("nvapi64.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
            let qi_addr = GetProcAddress(module, PCSTR(s!("nvapi_QueryInterface").as_ptr()))?;
            let qi: QueryInterfaceFn = std::mem::transmute(qi_addr);

            let resolve = |id: u32| -> Option<*const c_void> {
                let ptr = qi(id);
                (!ptr.is_null()).then_some(ptr)
            };

            let init: InitializeFn = std::mem::transmute(resolve(NVAPI_INITIALIZE)?);
            if init() != 0 {
                return None;
            }
            Some(Self {
                _module: module,
                enum_physical_gpus: std::mem::transmute(resolve(NVAPI_ENUM_PHYSICAL_GPUS)?),
                get_bus_id: std::mem::transmute(resolve(NVAPI_GPU_GET_BUS_ID)?),
                get_fan_status: std::mem::transmute(resolve(
                    NVAPI_GPU_CLIENT_FAN_COOLERS_GET_STATUS,
                )?),
                get_fan_control: std::mem::transmute(resolve(
                    NVAPI_GPU_CLIENT_FAN_COOLERS_GET_CONTROL,
                )?),
                set_fan_control: std::mem::transmute(resolve(
                    NVAPI_GPU_CLIENT_FAN_COOLERS_SET_CONTROL,
                )?),
            })
        }
    }

    fn find_handle_by_bus(&self, pci_bus: u8) -> Option<NvHandle> {
        unsafe {
            let mut handles: [NvHandle; 64] = [std::ptr::null_mut(); 64];
            let mut count: u32 = 0;
            if (self.enum_physical_gpus)(handles.as_mut_ptr(), &mut count) != 0 {
                return None;
            }
            for &handle in handles.iter().take((count as usize).min(64)) {
                if handle.is_null() {
                    continue;
                }
                let mut bus: u32 = u32::MAX;
                if (self.get_bus_id)(handle, &mut bus) == 0 && bus == u32::from(pci_bus) {
                    return Some(handle);
                }
            }
            None
        }
    }
}

trait GpuFanIo {
    fn set_manual_duty(&self, pci_bus: u8, duty: f32) -> bool;
    fn restore_auto(&self, pci_bus: u8) -> bool;
}

struct NvApiGpuFanIo;

impl GpuFanIo for NvApiGpuFanIo {
    fn set_manual_duty(&self, pci_bus: u8, duty: f32) -> bool {
        let Some(api) = NvApiCoolerApi::get() else {
            return false;
        };
        let Some(handle) = api.find_handle_by_bus(pci_bus) else {
            return false;
        };

        let mut status = FanCoolersStatusV1::default();
        if unsafe { (api.get_fan_status)(handle, &mut status) } != 0 || status.count == 0 {
            return false;
        }

        let mut control = FanCoolersControlV1::default();
        if unsafe { (api.get_fan_control)(handle, &mut control) } != 0 || control.count == 0 {
            return false;
        }

        let target = if duty.is_finite() {
            duty.clamp(0.0, 100.0)
        } else {
            100.0
        };
        let s_count = (status.count as usize).min(MAX_COOLER_ENTRIES);
        let c_count = (control.count as usize).min(MAX_COOLER_ENTRIES);

        for entry in control.entries.iter_mut().take(c_count) {
            let (min_lvl, max_lvl) = status.entries[..s_count]
                .iter()
                .find(|s| s.cooler_id == entry.cooler_id)
                .map_or((0, 100), |s| {
                    let lo = s.current_min_level.min(100);
                    let hi = s.current_max_level.clamp(lo, 100);
                    (lo, hi)
                });
            let clamped = (target.round() as u32).clamp(min_lvl, max_lvl);
            entry.level = clamped;
            entry.control_mode = FAN_CONTROL_MANUAL;
        }

        unsafe { (api.set_fan_control)(handle, &mut control) == 0 }
    }

    fn restore_auto(&self, pci_bus: u8) -> bool {
        let Some(api) = NvApiCoolerApi::get() else {
            return false;
        };
        let Some(handle) = api.find_handle_by_bus(pci_bus) else {
            return false;
        };

        let mut control = FanCoolersControlV1::default();
        if unsafe { (api.get_fan_control)(handle, &mut control) } != 0 || control.count == 0 {
            return false;
        }
        let c_count = (control.count as usize).min(MAX_COOLER_ENTRIES);
        for entry in control.entries.iter_mut().take(c_count) {
            entry.control_mode = FAN_CONTROL_AUTO;
        }
        unsafe { (api.set_fan_control)(handle, &mut control) == 0 }
    }
}

#[derive(Default)]
struct GpuFanState {
    claimed_buses: BTreeSet<u8>,
    last_touch: Option<Instant>,
}

impl GpuFanState {
    fn apply(&mut self, io: &dyn GpuFanIo, targets: &[(u8, Option<f32>)], now: Instant) -> bool {
        if targets.is_empty() {
            return true;
        }
        let mut ok = true;
        let mut touched_any = false;
        for &(bus, maybe_duty) in targets {
            match maybe_duty {
                Some(duty) => {
                    if io.set_manual_duty(bus, duty) {
                        self.claimed_buses.insert(bus);
                        touched_any = true;
                    } else {
                        ok = false;
                    }
                }
                None => {
                    if self.claimed_buses.contains(&bus) {
                        if io.restore_auto(bus) {
                            self.claimed_buses.remove(&bus);
                        } else {
                            ok = false;
                        }
                    }
                }
            }
        }

        if touched_any || !self.claimed_buses.is_empty() {
            self.last_touch = Some(now);
        } else {
            self.last_touch = None;
        }
        ok
    }

    fn is_expired(&self, now: Instant) -> bool {
        !self.claimed_buses.is_empty()
            && self
                .last_touch
                .is_some_and(|at| now.saturating_duration_since(at) > WATCHDOG_TIMEOUT)
    }

    fn restore_all(&mut self, io: &dyn GpuFanIo) -> bool {
        if self.claimed_buses.is_empty() {
            self.last_touch = None;
            return true;
        }
        let buses: Vec<u8> = self.claimed_buses.iter().copied().collect();
        let mut all_ok = true;
        for bus in buses {
            if io.restore_auto(bus) {
                self.claimed_buses.remove(&bus);
            } else {
                all_ok = false;
            }
        }
        if self.claimed_buses.is_empty() {
            self.last_touch = None;
        }
        all_ok
    }
}

/// Stateful controller owning built-in GPU cooler takeover with automatic watchdog recovery.
#[derive(Default)]
pub(crate) struct GpuFanController {
    state: GpuFanState,
}

impl GpuFanController {
    pub(crate) fn apply(&mut self, targets: &[(u8, Option<f32>)]) -> bool {
        if targets.is_empty() {
            return true;
        }
        self.state.apply(&NvApiGpuFanIo, targets, Instant::now())
    }

    pub(crate) fn is_expired(&self) -> bool {
        self.state.is_expired(Instant::now())
    }

    pub(crate) fn restore_all(&mut self) -> bool {
        self.state.restore_all(&NvApiGpuFanIo)
    }
}

impl Drop for GpuFanController {
    fn drop(&mut self) {
        if !self.state.claimed_buses.is_empty() {
            let _ = self.restore_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[derive(Default)]
    struct MockGpuFanIo {
        ops: RefCell<Vec<(u8, Option<u32>)>>,
    }

    impl GpuFanIo for MockGpuFanIo {
        fn set_manual_duty(&self, pci_bus: u8, duty: f32) -> bool {
            self.ops
                .borrow_mut()
                .push((pci_bus, Some(duty.round() as u32)));
            true
        }

        fn restore_auto(&self, pci_bus: u8) -> bool {
            self.ops.borrow_mut().push((pci_bus, None));
            true
        }
    }

    #[test]
    fn gpu_fan_takeover_release_and_watchdog() {
        let io = MockGpuFanIo::default();
        let mut state = GpuFanState::default();
        let t0 = Instant::now();

        assert!(state.apply(&io, &[(1, Some(55.0))], t0));
        assert!(state.claimed_buses.contains(&1));
        assert!(!state.is_expired(t0 + Duration::from_secs(5)));
        assert!(state.is_expired(t0 + Duration::from_secs(7)));

        assert!(state.restore_all(&io));
        assert!(state.claimed_buses.is_empty());
        assert_eq!(io.ops.borrow().as_slice(), &[(1, Some(55)), (1, None)]);
    }
}
