//! Read-only NVML support for compute-only / TCC-mode NVIDIA GPUs omitted by WDDM.
//!
//! Strictly avoids any fan-write or fan-control calls so external fan controllers remain untouched.
//! Uses immutable NVML hardware UUIDs rather than slot indices or PCI bus numbers as primary
//! persistent identifiers so physical PCIe slot swaps never misattribute cards or histories.

use std::collections::HashMap;
use std::sync::atomic::Ordering;

use windows::Win32::Foundation::HMODULE;
use windows::core::s;

use super::{Device, GPU_IS_LOST, Nvml, Return, SUCCESS, export, pci_key};
use crate::diagnostics::startup_native;

const INSUFFICIENT_SIZE: Return = 7;
const NOT_FOUND: Return = 6;
const NVML_TEMPERATURE_GPU: u32 = 0;
const NVML_TEMPERATURE_THRESHOLD_SHUTDOWN: u32 = 0;
const NVML_CLOCK_GRAPHICS: u32 = 0;
const NVML_CLOCK_MEM: u32 = 2;
const NVML_DRIVER_TCC: u32 = 1;

#[repr(C)]
#[derive(Default, Clone, Copy)]
pub(super) struct NvmlMemory {
    pub total: u64,
    pub free: u64,
    pub used: u64,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
pub(super) struct NvmlProcessInfoV3 {
    pub pid: u32,
    pub used_gpu_memory: u64,
    pub gpu_instance_id: u32,
    pub compute_instance_id: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
pub(super) struct NvmlProcessUtilSample {
    pub pid: u32,
    pub time_stamp: u64,
    pub sm_util: u32,
    pub mem_util: u32,
    pub enc_util: u32,
    pub dec_util: u32,
}

type SystemVersionFn = unsafe extern "C" fn(*mut u8, u32) -> Return;
type DeviceStringFn = unsafe extern "C" fn(Device, *mut u8, u32) -> Return;
type MemoryInfoFn = unsafe extern "C" fn(Device, *mut NvmlMemory) -> Return;
type DriverModelFn = unsafe extern "C" fn(Device, *mut u32, *mut u32) -> Return;
type TempFn = unsafe extern "C" fn(Device, u32, *mut u32) -> Return;
type ClockFn = unsafe extern "C" fn(Device, u32, *mut u32) -> Return;
type EncDecUtilFn = unsafe extern "C" fn(Device, *mut u32, *mut u32) -> Return;
type ComputeProcsFn = unsafe extern "C" fn(Device, *mut u32, *mut NvmlProcessInfoV3) -> Return;
type ProcUtilFn = unsafe extern "C" fn(Device, *mut NvmlProcessUtilSample, *mut u32, u64) -> Return;

#[derive(Default)]
pub(super) struct ComputeQueries {
    driver_version: Option<SystemVersionFn>,
    name: Option<DeviceStringFn>,
    uuid: Option<DeviceStringFn>,
    memory_info: Option<MemoryInfoFn>,
    driver_model: Option<DriverModelFn>,
    temperature: Option<TempFn>,
    temp_threshold: Option<TempFn>,
    clock_info: Option<ClockFn>,
    max_clock_info: Option<ClockFn>,
    encoder_util: Option<EncDecUtilFn>,
    decoder_util: Option<EncDecUtilFn>,
    compute_procs_v3: Option<ComputeProcsFn>,
    proc_util: Option<ProcUtilFn>,
}

impl ComputeQueries {
    pub(super) unsafe fn load(module: HMODULE) -> Self {
        unsafe {
            Self {
                driver_version: export(module, s!("nvmlSystemGetDriverVersion")),
                name: export(module, s!("nvmlDeviceGetName")),
                uuid: export(module, s!("nvmlDeviceGetUUID")),
                memory_info: export(module, s!("nvmlDeviceGetMemoryInfo")),
                driver_model: export(module, s!("nvmlDeviceGetDriverModel_v2")),
                temperature: export(module, s!("nvmlDeviceGetTemperature")),
                temp_threshold: export(module, s!("nvmlDeviceGetTemperatureThreshold")),
                clock_info: export(module, s!("nvmlDeviceGetClockInfo")),
                max_clock_info: export(module, s!("nvmlDeviceGetMaxClockInfo")),
                encoder_util: export(module, s!("nvmlDeviceGetEncoderUtilization")),
                decoder_util: export(module, s!("nvmlDeviceGetDecoderUtilization")),
                compute_procs_v3: export(module, s!("nvmlDeviceGetComputeRunningProcesses_v3")),
                proc_util: export(module, s!("nvmlDeviceGetProcessUtilization")),
            }
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ComputeDeviceMeta {
    pub name: String,
    pub uuid: String,
    pub driver_version: Option<String>,
    pub total_memory: u64,
    pub temp_shutdown: Option<f32>,
    pub max_clock_mhz: Option<f32>,
    pub is_tcc: bool,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ComputeSample {
    pub memory_used: u64,
    pub temperature: Option<f32>,
    pub clock_mhz: Option<f32>,
    pub max_clock_mhz: Option<f32>,
    pub memory_clock_mhz: Option<f32>,
    pub gpu_util: Option<f32>,
    pub mem_util: Option<f32>,
    pub enc_util: Option<f32>,
    pub dec_util: Option<f32>,
}

#[derive(Clone, Debug)]
#[doc(hidden)]
pub struct NvmlProcessSample {
    pub pid: u32,
    pub used_gpu_memory: u64,
    pub sm_util: Option<f32>,
    pub enc_util: Option<f32>,
    pub dec_util: Option<f32>,
}

/// Derives a stable, collision-resistant synthetic 64-bit adapter ID from an immutable UUID.
///
/// Sets bit 63 (`0x8000_0000_0000_0000`) so it never collides with real Windows local LUIDs
/// (whose `HighPart` starts near zero). Avoids any dependency on PCIe slot or NVML index.
pub(crate) fn synthetic_id_from_uuid(uuid: &str, used: impl Fn(u64) -> bool) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in uuid.as_bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    let mut id = hash | (1u64 << 63);
    while used(id) {
        id = id.wrapping_add(1) | (1u64 << 63);
    }
    id
}

fn parse_c_string(buf: &[u8]) -> String {
    let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..len]).trim().to_owned()
}

fn read_device_string(f: Option<DeviceStringFn>, device: Device) -> Option<String> {
    let query = f?;
    let mut buf = [0u8; 128];
    let status = unsafe { query(device, buf.as_mut_ptr(), buf.len() as u32) };
    if status == SUCCESS {
        let s = parse_c_string(&buf);
        (!s.is_empty()).then_some(s)
    } else {
        None
    }
}

impl Nvml {
    pub(crate) fn all_pci_addresses(&self) -> Vec<(u32, u32, u32)> {
        self.devices.iter().map(|&(b, d, f, _)| (b, d, f)).collect()
    }

    pub(crate) fn driver_version(&self) -> Option<String> {
        let query = self.tcc.driver_version?;
        let mut buf = [0u8; 96];
        let status = unsafe { query(buf.as_mut_ptr(), buf.len() as u32) };
        if status == SUCCESS {
            let s = parse_c_string(&buf);
            (!s.is_empty()).then_some(s)
        } else {
            None
        }
    }

    pub(crate) fn compute_device_meta(
        &self,
        bus: u32,
        device: u32,
        function: u32,
    ) -> Option<ComputeDeviceMeta> {
        let &(_, _, _, handle) = self
            .devices
            .iter()
            .find(|&&(b, d, f, _)| (b, d, f) == (bus, device, function))?;
        let name = read_device_string(self.tcc.name, handle)
            .unwrap_or_else(|| format!("NVIDIA Compute GPU ({bus:02x}:{device:02x}.{function})"));
        let uuid = read_device_string(self.tcc.uuid, handle)
            .unwrap_or_else(|| format!("pci-{bus}-{device}-{function}"));

        let mut mem = NvmlMemory::default();
        let total_memory = self
            .tcc
            .memory_info
            .and_then(|q| {
                (startup_native(
                    "nvml.compute-memory-total",
                    pci_key(bus, device, function),
                    0,
                    || unsafe { q(handle, &mut mem) },
                ) == SUCCESS)
                    .then_some(mem.total)
            })
            .unwrap_or(0);

        let mut current_dm = 0u32;
        let mut pending_dm = 0u32;
        let is_tcc = self.tcc.driver_model.is_some_and(|q| {
            startup_native(
                "nvml.compute-driver-model",
                pci_key(bus, device, function),
                0,
                || unsafe { q(handle, &mut current_dm, &mut pending_dm) },
            ) == SUCCESS
                && current_dm == NVML_DRIVER_TCC
        });

        let mut shutdown = 0u32;
        let temp_shutdown = self.tcc.temp_threshold.and_then(|q| {
            (startup_native(
                "nvml.compute-temp-threshold",
                pci_key(bus, device, function),
                NVML_TEMPERATURE_THRESHOLD_SHUTDOWN,
                || unsafe { q(handle, NVML_TEMPERATURE_THRESHOLD_SHUTDOWN, &mut shutdown) },
            ) == SUCCESS
                && shutdown > 0
                && shutdown < 200)
                .then_some(shutdown as f32)
        });

        let mut max_gfx = 0u32;
        let max_clock_mhz = self.tcc.max_clock_info.and_then(|q| {
            (startup_native(
                "nvml.compute-max-clock",
                pci_key(bus, device, function),
                NVML_CLOCK_GRAPHICS,
                || unsafe { q(handle, NVML_CLOCK_GRAPHICS, &mut max_gfx) },
            ) == SUCCESS
                && max_gfx > 0)
                .then_some(max_gfx as f32)
        });

        Some(ComputeDeviceMeta {
            name,
            uuid,
            driver_version: self.driver_version(),
            total_memory,
            temp_shutdown,
            max_clock_mhz,
            is_tcc,
        })
    }

    pub(crate) fn compute_sample(
        &self,
        bus: u32,
        device: u32,
        function: u32,
    ) -> Option<ComputeSample> {
        let &(_, _, _, handle) = self
            .devices
            .iter()
            .find(|&&(b, d, f, _)| (b, d, f) == (bus, device, function))?;
        let key = pci_key(bus, device, function);
        let mut out = ComputeSample::default();

        if let Some(q) = self.tcc.memory_info {
            let mut mem = NvmlMemory::default();
            let status = startup_native("nvml.compute-memory", key, 0, || unsafe {
                q(handle, &mut mem)
            });
            if status == GPU_IS_LOST {
                self.gpu_lost.store(true, Ordering::Relaxed);
                return None;
            }
            if status == SUCCESS {
                out.memory_used = mem.used;
            }
        }

        if let Some(q) = self.tcc.temperature {
            let mut temp = 0u32;
            let status = startup_native("nvml.compute-temp", key, NVML_TEMPERATURE_GPU, || unsafe {
                q(handle, NVML_TEMPERATURE_GPU, &mut temp)
            });
            if status == GPU_IS_LOST {
                self.gpu_lost.store(true, Ordering::Relaxed);
                return None;
            }
            if status == SUCCESS && temp < 200 {
                out.temperature = Some(temp as f32);
            }
        }

        if let Some(q) = self.tcc.clock_info {
            let mut mhz = 0u32;
            if startup_native("nvml.compute-clock-gfx", key, NVML_CLOCK_GRAPHICS, || unsafe {
                q(handle, NVML_CLOCK_GRAPHICS, &mut mhz)
            }) == SUCCESS
                && mhz > 0
            {
                out.clock_mhz = Some(mhz as f32);
            }
            let mut mem_mhz = 0u32;
            if startup_native("nvml.compute-clock-mem", key, NVML_CLOCK_MEM, || unsafe {
                q(handle, NVML_CLOCK_MEM, &mut mem_mhz)
            }) == SUCCESS
                && mem_mhz > 0
            {
                out.memory_clock_mhz = Some(mem_mhz as f32);
            }
        }

        if let Some(q) = self.tcc.max_clock_info {
            let mut max_mhz = 0u32;
            if startup_native("nvml.compute-max-clock", key, NVML_CLOCK_GRAPHICS, || unsafe {
                q(handle, NVML_CLOCK_GRAPHICS, &mut max_mhz)
            }) == SUCCESS
                && max_mhz > 0
            {
                out.max_clock_mhz = Some(max_mhz as f32);
            }
        }

        if let Some(q) = self.utilization {
            let mut util = super::Utilization::default();
            let status = startup_native("nvml.compute-util", key, 0, || unsafe {
                q(handle, &mut util)
            });
            if status == GPU_IS_LOST {
                self.gpu_lost.store(true, Ordering::Relaxed);
                return None;
            }
            if status == SUCCESS {
                if util.gpu <= 100 {
                    out.gpu_util = Some(util.gpu as f32);
                }
                if util.memory <= 100 {
                    out.mem_util = Some(util.memory as f32);
                }
            }
        }

        if let Some(q) = self.tcc.encoder_util {
            let mut val = 0u32;
            let mut period = 0u32;
            if startup_native("nvml.compute-enc", key, 0, || unsafe {
                q(handle, &mut val, &mut period)
            }) == SUCCESS
                && val <= 100
            {
                out.enc_util = Some(val as f32);
            }
        }

        if let Some(q) = self.tcc.decoder_util {
            let mut val = 0u32;
            let mut period = 0u32;
            if startup_native("nvml.compute-dec", key, 0, || unsafe {
                q(handle, &mut val, &mut period)
            }) == SUCCESS
                && val <= 100
            {
                out.dec_util = Some(val as f32);
            }
        }

        Some(out)
    }

    /// Reads running compute processes and their per-process utilization on a TCC/compute GPU.
    pub(crate) fn compute_processes(
        &self,
        bus: u32,
        device: u32,
        function: u32,
        last_seen_ts: &mut u64,
    ) -> Vec<NvmlProcessSample> {
        let Some(&(_, _, _, handle)) = self
            .devices
            .iter()
            .find(|&&(b, d, f, _)| (b, d, f) == (bus, device, function))
        else {
            return Vec::new();
        };

        let key = pci_key(bus, device, function);
        let mut proc_mem: HashMap<u32, u64> = HashMap::new();

        if let Some(q) = self.tcc.compute_procs_v3 {
            let mut count: u32 = 32;
            let mut infos = vec![NvmlProcessInfoV3::default(); count as usize];
            let mut status = startup_native("nvml.compute-procs", key, 0, || unsafe {
                q(handle, &mut count, infos.as_mut_ptr())
            });
            if status == INSUFFICIENT_SIZE && count > 0 && count <= 4096 {
                infos.resize(count as usize, NvmlProcessInfoV3::default());
                status = startup_native("nvml.compute-procs-retry", key, 0, || unsafe {
                    q(handle, &mut count, infos.as_mut_ptr())
                });
            }
            if status == GPU_IS_LOST {
                self.gpu_lost.store(true, Ordering::Relaxed);
                return Vec::new();
            }
            if status == SUCCESS {
                for info in infos.into_iter().take(count as usize) {
                    if info.pid != 0 {
                        // NVML uses u64::MAX when per-process memory is unavailable.
                        let used = if info.used_gpu_memory == u64::MAX {
                            0
                        } else {
                            info.used_gpu_memory
                        };
                        let entry = proc_mem.entry(info.pid).or_default();
                        *entry = entry.saturating_add(used);
                    }
                }
            }
        }

        let mut proc_utils: HashMap<u32, (f32, f32, f32)> = HashMap::new();
        if let Some(q) = self.tcc.proc_util {
            let mut count: u32 = 64;
            let mut samples = vec![NvmlProcessUtilSample::default(); count as usize];
            let since = *last_seen_ts;
            let mut status = startup_native("nvml.compute-proc-util", key, 0, || unsafe {
                q(handle, samples.as_mut_ptr(), &mut count, since)
            });
            if status == INSUFFICIENT_SIZE && count > 0 && count <= 4096 {
                samples.resize(count as usize, NvmlProcessUtilSample::default());
                status = startup_native("nvml.compute-proc-util-retry", key, 0, || unsafe {
                    q(handle, samples.as_mut_ptr(), &mut count, since)
                });
            }
            if status == SUCCESS {
                let mut max_ts = since;
                for s in samples.into_iter().take(count as usize) {
                    if s.pid == 0 {
                        continue;
                    }
                    if s.time_stamp > max_ts {
                        max_ts = s.time_stamp;
                    }
                    let sm = (s.sm_util <= 100).then_some(s.sm_util as f32).unwrap_or(0.0);
                    let enc = (s.enc_util <= 100).then_some(s.enc_util as f32).unwrap_or(0.0);
                    let dec = (s.dec_util <= 100).then_some(s.dec_util as f32).unwrap_or(0.0);
                    proc_utils
                        .entry(s.pid)
                        .and_modify(|e| {
                            e.0 = e.0.max(sm);
                            e.1 = e.1.max(enc);
                            e.2 = e.2.max(dec);
                        })
                        .or_insert((sm, enc, dec));
                }
                *last_seen_ts = max_ts;
            } else if status != NOT_FOUND && status == GPU_IS_LOST {
                self.gpu_lost.store(true, Ordering::Relaxed);
                return Vec::new();
            }
        }

        let mut out = Vec::with_capacity(proc_mem.len().max(proc_utils.len()));
        for (pid, used_gpu_memory) in proc_mem {
            let (sm, enc, dec) = proc_utils.remove(&pid).unwrap_or((0.0, 0.0, 0.0));
            out.push(NvmlProcessSample {
                pid,
                used_gpu_memory,
                sm_util: Some(sm),
                enc_util: Some(enc),
                dec_util: Some(dec),
            });
        }
        for (pid, (sm, enc, dec)) in proc_utils {
            if sm > 0.0 || enc > 0.0 || dec > 0.0 {
                out.push(NvmlProcessSample {
                    pid,
                    used_gpu_memory: 0,
                    sm_util: Some(sm),
                    enc_util: Some(enc),
                    dec_util: Some(dec),
                });
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthetic_ids_from_uuid_are_stable_and_collision_free() {
        let a = synthetic_id_from_uuid("GPU-37bd4f34-73ed-3cb5-fbce-4cb1f1e24e01", |_| false);
        let b = synthetic_id_from_uuid("GPU-37bd4f34-73ed-3cb5-fbce-4cb1f1e24e01", |_| false);
        let c = synthetic_id_from_uuid("GPU-3807e3d5-9a82-0b6d-f38d-79bfae3cabbe", |_| false);
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_ne!(a & (1u64 << 63), 0);
        // Collision avoidance increments without dropping bit 63.
        let bumped = synthetic_id_from_uuid("GPU-37bd4f34-73ed-3cb5-fbce-4cb1f1e24e01", |id| {
            id == a
        });
        assert_ne!(bumped, a);
        assert_ne!(bumped & (1u64 << 63), 0);
    }

    #[test]
    fn parse_c_string_stops_at_nul_and_trims() {
        assert_eq!(
            parse_c_string(b"  Tesla V100-PCIE-32GB \0garbage"),
            "Tesla V100-PCIE-32GB"
        );
        assert_eq!(parse_c_string(b"\0\0"), "");
    }

    #[test]
    fn nvml_structs_match_64bit_c_abi_sizes() {
        assert_eq!(size_of::<NvmlMemory>(), 24);
        assert_eq!(size_of::<NvmlProcessInfoV3>(), 24);
        assert_eq!(size_of::<NvmlProcessUtilSample>(), 32);
    }
}
