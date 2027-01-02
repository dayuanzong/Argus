//! Per-GPU motherboard fan curve model, stable hardware keys, and safe evaluation.

use crate::hardware::{GpuInfo, GpuStats};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

/// Preference key in `preferences.json` storing [`GpuFanCurves`].
pub const GPU_FAN_CURVES_PREF: &str = "gpuFanCurves";

/// Maximum number of Nuvoton Super I/O fan channels (`NCT6798D #1..=#7`).
pub const MAX_BOARD_FAN_CHANNELS: u8 = 7;

/// Minimum and maximum curve temperatures (°C).
pub const CURVE_MIN_TEMP: f32 = 20.0;
pub const CURVE_MAX_TEMP: f32 = 100.0;

/// Safe fallback PWM duty (%) when an enabled profile's GPU has no valid temperature reading.
pub const SENSOR_FAILSAFE_DUTY: f32 = 75.0;

/// Default manual identification spin-test duty (%) and duration (seconds).
pub const TEST_FAN_DUTY: f32 = 60.0;
pub const TEST_FAN_SECS: u64 = 3;
/// Timeout (seconds) for manual 0% stop / 100% full-speed identification tests.
pub const TEST_IDENTIFY_SECS: u64 = 15;

/// Which temperature reading drives a GPU's fan curve.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FanCurveTempSource {
    /// GPU die / core temperature (`GpuStats::temperature`).
    #[default]
    Core,
    /// Maximum of core temperature and memory/HBM temperature (`details.memory_c`).
    CoreOrMemory,
}

impl FanCurveTempSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Core => "core",
            Self::CoreOrMemory => "coreOrMemory",
        }
    }
}

/// One control vertex on a temperature (°C) -> PWM duty (%) piecewise-linear curve.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct FanCurvePoint {
    pub temp: f32,
    pub duty: f32,
}

impl Default for FanCurvePoint {
    fn default() -> Self {
        Self {
            temp: 50.0,
            duty: 35.0,
        }
    }
}

impl FanCurvePoint {
    pub const fn new(temp: f32, duty: f32) -> Self {
        Self { temp, duty }
    }
}

/// Fan takeover profile bound to a single stable GPU identifier (`gpu_fan_key`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct GpuFanProfile {
    /// Whether Argus actively controls the bound fans for this GPU.
    pub enabled: bool,
    /// Bound Super I/O motherboard fan channel indices (`0..MAX_BOARD_FAN_CHANNELS`).
    pub channels: Vec<u8>,
    /// Bound built-in GPU cooler targets keyed by each target card's stable `gpu_fan_key`.
    pub gpu_fans: Vec<String>,
    /// Temperature source feeding the curve.
    pub temp_source: FanCurveTempSource,
    /// Sorted piecewise-linear `(temp °C, duty %)` vertices.
    pub points: Vec<FanCurvePoint>,
}

impl Default for GpuFanProfile {
    fn default() -> Self {
        default_profile()
    }
}

/// Collection of per-GPU fan profiles persisted in preferences.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct GpuFanCurves {
    pub profiles: BTreeMap<String, GpuFanProfile>,
}

impl GpuFanCurves {
    /// Looks up a profile by `key` or returns the default disabled profile.
    pub fn profile_or_default(&self, key: &str) -> GpuFanProfile {
        let mut profile = self.profiles.get(key).cloned().unwrap_or_default();
        sanitize_profile(&mut profile);
        profile
    }

    /// Inserts or updates a sanitized profile.
    pub fn set_profile(&mut self, key: String, mut profile: GpuFanProfile) {
        sanitize_profile(&mut profile);
        self.profiles.insert(key, profile);
    }

    /// Sanitizes every profile in place.
    pub fn sanitize(&mut self) {
        for profile in self.profiles.values_mut() {
            sanitize_profile(profile);
        }
    }
}

/// Target of a manual identification spin-test request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FanTestTarget {
    Board(u8),
    Gpu(String),
}

/// Active manual fan spin-test request held by the sampler.
#[derive(Debug, Clone, PartialEq)]
pub struct ActiveFanTest {
    pub target: FanTestTarget,
    pub duty: f32,
    pub until: Instant,
}

/// Dispatched hardware fan commands and updated claim state for one sampling tick.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FanControlCommands {
    pub board: Vec<(u8, Option<f32>)>,
    pub gpu: Vec<(u8, Option<f32>)>,
    pub claimed_board: BTreeSet<u8>,
    pub claimed_gpu: BTreeMap<String, u8>,
    pub test_still_active: bool,
}

/// Returns the stable hardware identifier for storing a GPU's fan curve.
///
/// Uses `GpuInfo::history_id` (NVML factory UUID / stable vendor ID) when available
/// so swapping PCIe slots or adapter LUIDs never breaks or swaps fan bindings.
pub fn gpu_fan_key(info: &GpuInfo) -> String {
    info.stable_id().to_owned()
}

/// Default V100 / discrete-GPU fan curve: silent idle -> aggressive under compute load.
pub fn default_v100_points() -> Vec<FanCurvePoint> {
    vec![
        FanCurvePoint::new(30.0, 20.0),
        FanCurvePoint::new(50.0, 35.0),
        FanCurvePoint::new(65.0, 55.0),
        FanCurvePoint::new(76.0, 80.0),
        FanCurvePoint::new(84.0, 92.0),
    ]
}

/// Returns a disabled default profile seeded with [`default_v100_points`].
pub fn default_profile() -> GpuFanProfile {
    GpuFanProfile {
        enabled: false,
        channels: Vec::new(),
        gpu_fans: Vec::new(),
        temp_source: FanCurveTempSource::Core,
        points: default_v100_points(),
    }
}

/// Normalizes curve vertices: removes non-finite points, clamps coordinates, sorts
/// by temperature ascending, deduplicates nearly-identical temperatures, and ensures
/// at least two vertices exist.
pub fn normalize_points(points: &mut Vec<FanCurvePoint>) {
    points.retain(|pt| pt.temp.is_finite() && pt.duty.is_finite());
    for pt in points.iter_mut() {
        pt.temp = pt.temp.clamp(CURVE_MIN_TEMP, CURVE_MAX_TEMP);
        pt.duty = pt.duty.clamp(0.0, 100.0);
    }
    points.sort_by(|a, b| a.temp.total_cmp(&b.temp));

    let mut deduped: Vec<FanCurvePoint> = Vec::with_capacity(points.len());
    for pt in points.drain(..) {
        if let Some(last) = deduped.last_mut()
            && (pt.temp - last.temp).abs() < 0.5
        {
            *last = pt;
            continue;
        }
        deduped.push(pt);
    }
    *points = deduped;

    if points.is_empty() {
        *points = default_v100_points();
    } else if points.len() == 1 {
        let only = points[0];
        let second_temp = if only.temp < CURVE_MAX_TEMP - 5.0 {
            (only.temp + 10.0).min(CURVE_MAX_TEMP)
        } else {
            (only.temp - 10.0).max(CURVE_MIN_TEMP)
        };
        points.push(FanCurvePoint::new(second_temp, only.duty));
        points.sort_by(|a, b| a.temp.total_cmp(&b.temp));
    }
}

/// Validates and normalizes a [`GpuFanProfile`]'s channel list and curve vertices.
pub fn sanitize_profile(profile: &mut GpuFanProfile) {
    profile.channels.retain(|&ch| ch < MAX_BOARD_FAN_CHANNELS);
    profile.channels.sort_unstable();
    profile.channels.dedup();
    profile.gpu_fans.retain(|k| !k.trim().is_empty());
    profile.gpu_fans.sort();
    profile.gpu_fans.dedup();
    normalize_points(&mut profile.points);
}

fn valid_temp(value: Option<f32>) -> Option<f32> {
    value.filter(|v| v.is_finite() && *v > -20.0 && *v < 150.0)
}

/// Extracts the effective driving temperature (°C) from a GPU sample.
pub fn gpu_effective_temp(gpu: &GpuStats, source: FanCurveTempSource) -> Option<f32> {
    let core = valid_temp(gpu.temperature);
    match source {
        FanCurveTempSource::Core => core,
        FanCurveTempSource::CoreOrMemory => {
            let mem = gpu.details.as_deref().and_then(|d| valid_temp(d.memory_c));
            match (core, mem) {
                (Some(c), Some(m)) => Some(c.max(m)),
                (Some(c), None) => Some(c),
                (None, Some(m)) => Some(m),
                (None, None) => None,
            }
        }
    }
}

/// Evaluates the piecewise-linear curve at `temp` (°C), returning duty in `0.0..=100.0`.
pub fn evaluate_curve(points: &[FanCurvePoint], temp: f32) -> f32 {
    if !temp.is_finite() {
        return SENSOR_FAILSAFE_DUTY;
    }
    if points.is_empty() {
        return evaluate_curve(&default_v100_points(), temp);
    }
    if points.len() == 1 || temp <= points[0].temp {
        return points[0].duty.clamp(0.0, 100.0);
    }
    let last = points[points.len() - 1];
    if temp >= last.temp {
        return last.duty.clamp(0.0, 100.0);
    }
    for pair in points.windows(2) {
        let a = pair[0];
        let b = pair[1];
        if temp <= b.temp {
            let span = b.temp - a.temp;
            if span <= f32::EPSILON {
                return b.duty.clamp(0.0, 100.0);
            }
            let t = ((temp - a.temp) / span).clamp(0.0, 1.0);
            return (a.duty + (b.duty - a.duty) * t).clamp(0.0, 100.0);
        }
    }
    last.duty.clamp(0.0, 100.0)
}

/// Computes both motherboard PWM and GPU built-in cooler control batches.
///
/// - When nothing is claimed and nothing was previously claimed, both command lists are empty.
/// - Built-in GPU coolers are resolved dynamically from `target_key -> gpu.info.pci_bus()`,
///   never by slot index.
pub fn compute_all_fan_commands(
    curves: &GpuFanCurves,
    gpus: &[GpuStats],
    previously_claimed_board: &BTreeSet<u8>,
    previously_claimed_gpu: &BTreeMap<String, u8>,
    test: Option<&ActiveFanTest>,
    now: Instant,
) -> FanControlCommands {
    let mut desired_board: BTreeMap<u8, f32> = BTreeMap::new();
    let mut desired_gpu: BTreeMap<String, (u8, f32)> = BTreeMap::new();

    for (key, profile) in &curves.profiles {
        if !profile.enabled || (profile.channels.is_empty() && profile.gpu_fans.is_empty()) {
            continue;
        }
        let Some(gpu) = gpus.iter().find(|g| gpu_fan_key(&g.info) == *key) else {
            continue;
        };
        let mut points = profile.points.clone();
        normalize_points(&mut points);
        let duty = gpu_effective_temp(gpu, profile.temp_source)
            .map(|t| evaluate_curve(&points, t))
            .unwrap_or(SENSOR_FAILSAFE_DUTY)
            .clamp(0.0, 100.0);

        for &ch in &profile.channels {
            if ch < MAX_BOARD_FAN_CHANNELS {
                desired_board
                    .entry(ch)
                    .and_modify(|prev| *prev = prev.max(duty))
                    .or_insert(duty);
            }
        }
        for target_key in &profile.gpu_fans {
            if let Some(target_gpu) = gpus.iter().find(|g| gpu_fan_key(&g.info) == *target_key)
                && let Some(bus) = target_gpu.info.pci_bus()
            {
                desired_gpu
                    .entry(target_key.clone())
                    .and_modify(|(prev_bus, prev_duty)| {
                        *prev_bus = bus;
                        *prev_duty = prev_duty.max(duty);
                    })
                    .or_insert((bus, duty));
            }
        }
    }

    let mut test_still_active = false;
    if let Some(active) = test
        && active.until > now
    {
        let duty = active.duty.clamp(0.0, 100.0);
        match &active.target {
            FanTestTarget::Board(ch) if *ch < MAX_BOARD_FAN_CHANNELS => {
                desired_board.insert(*ch, duty);
                test_still_active = true;
            }
            FanTestTarget::Gpu(target_key) => {
                if let Some(target_gpu) = gpus.iter().find(|g| gpu_fan_key(&g.info) == *target_key)
                    && let Some(bus) = target_gpu.info.pci_bus()
                {
                    desired_gpu.insert(target_key.clone(), (bus, duty));
                    test_still_active = true;
                }
            }
            _ => {}
        }
    }

    let claimed_board: BTreeSet<u8> = desired_board.keys().copied().collect();
    let mut board = Vec::with_capacity(claimed_board.len() + previously_claimed_board.len());
    for &ch in previously_claimed_board {
        if !claimed_board.contains(&ch) {
            board.push((ch, None));
        }
    }
    for (ch, duty) in desired_board {
        board.push((ch, Some(duty)));
    }

    let claimed_gpu: BTreeMap<String, u8> = desired_gpu
        .iter()
        .map(|(k, &(bus, _))| (k.clone(), bus))
        .collect();
    let mut gpu = Vec::with_capacity(claimed_gpu.len() + previously_claimed_gpu.len());
    for (prev_key, &prev_bus) in previously_claimed_gpu {
        if claimed_gpu.get(prev_key).copied() != Some(prev_bus) {
            gpu.push((prev_bus, None));
        }
    }
    for (_, (bus, duty)) in desired_gpu {
        gpu.push((bus, Some(duty)));
    }

    FanControlCommands {
        board,
        gpu,
        claimed_board,
        claimed_gpu,
        test_still_active,
    }
}

/// Computes the exact `(channel, Option<duty>)` batch to dispatch to `argus-service`
/// for motherboard PWM fans.
pub fn compute_board_fan_commands(
    curves: &GpuFanCurves,
    gpus: &[GpuStats],
    previously_claimed: &BTreeSet<u8>,
    test: Option<&ActiveFanTest>,
    now: Instant,
) -> (Vec<(u8, Option<f32>)>, BTreeSet<u8>, bool) {
    let out = compute_all_fan_commands(
        curves,
        gpus,
        previously_claimed,
        &BTreeMap::new(),
        test,
        now,
    );
    (out.board, out.claimed_board, out.test_still_active)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hardware::GpuDetails;
    use std::sync::Arc;
    use std::time::Duration;

    fn sample_gpu(id: &str, history_id: Option<&str>, temp: Option<f32>, mem: Option<f32>) -> GpuStats {
        GpuStats {
            info: Arc::new(GpuInfo {
                id: id.into(),
                history_id: history_id.map(str::to_owned),
                name: "Tesla V100-PCIE-32GB".into(),
                ..GpuInfo::default()
            }),
            temperature: temp,
            details: mem.map(|m| {
                Arc::new(GpuDetails {
                    memory_c: Some(m),
                    ..GpuDetails::default()
                })
            }),
            ..GpuStats::default()
        }
    }

    #[test]
    fn stable_key_prefers_factory_uuid_across_slot_changes() {
        let slot_a = sample_gpu("0x101", Some("nvml-GPU-37bd"), Some(60.0), None);
        let slot_b = sample_gpu("0x209", Some("nvml-GPU-37bd"), Some(60.0), None);
        assert_eq!(gpu_fan_key(&slot_a.info), "nvml-GPU-37bd");
        assert_eq!(gpu_fan_key(&slot_a.info), gpu_fan_key(&slot_b.info));

        let no_uuid = sample_gpu("0x999", None, Some(40.0), None);
        assert_eq!(gpu_fan_key(&no_uuid.info), "0x999");
    }

    #[test]
    fn curve_interpolation_and_clamping() {
        let pts = default_v100_points();
        assert!((evaluate_curve(&pts, 20.0) - 20.0).abs() < 0.01);
        assert!((evaluate_curve(&pts, 30.0) - 20.0).abs() < 0.01);
        assert!((evaluate_curve(&pts, 40.0) - 27.5).abs() < 0.01);
        assert!((evaluate_curve(&pts, 65.0) - 55.0).abs() < 0.01);
        assert!((evaluate_curve(&pts, 95.0) - 92.0).abs() < 0.01);
        assert_eq!(evaluate_curve(&pts, f32::NAN), SENSOR_FAILSAFE_DUTY);
    }

    #[test]
    fn inactive_profiles_produce_zero_commands() {
        let mut curves = GpuFanCurves::default();
        curves.set_profile(
            "nvml-GPU-37bd".into(),
            GpuFanProfile {
                enabled: false,
                channels: vec![0],
                ..default_profile()
            },
        );
        let gpus = vec![sample_gpu("0x1", Some("nvml-GPU-37bd"), Some(70.0), None)];
        let (cmds, claimed, _) =
            compute_board_fan_commands(&curves, &gpus, &BTreeSet::new(), None, Instant::now());
        assert!(cmds.is_empty());
        assert!(claimed.is_empty());
    }

    #[test]
    fn multi_gpu_max_and_missing_sensor_failsafe() {
        let mut curves = GpuFanCurves::default();
        curves.set_profile(
            "gpu-a".into(),
            GpuFanProfile {
                enabled: true,
                channels: vec![0, 2],
                gpu_fans: Vec::new(),
                temp_source: FanCurveTempSource::CoreOrMemory,
                points: default_v100_points(),
            },
        );
        curves.set_profile(
            "gpu-b".into(),
            GpuFanProfile {
                enabled: true,
                channels: vec![0],
                gpu_fans: Vec::new(),
                temp_source: FanCurveTempSource::Core,
                points: default_v100_points(),
            },
        );

        let gpus = vec![
            sample_gpu("0x1", Some("gpu-a"), Some(50.0), Some(76.0)),
            sample_gpu("0x2", Some("gpu-b"), Some(40.0), None),
        ];
        let (cmds, claimed, _) =
            compute_board_fan_commands(&curves, &gpus, &BTreeSet::new(), None, Instant::now());
        assert_eq!(claimed, BTreeSet::from([0, 2]));
        assert_eq!(cmds, vec![(0, Some(80.0)), (2, Some(80.0))]);

        let no_temp_gpus = vec![sample_gpu("0x1", Some("gpu-a"), None, None)];
        let (cmds, _, _) = compute_board_fan_commands(
            &curves,
            &no_temp_gpus,
            &BTreeSet::new(),
            None,
            Instant::now(),
        );
        assert_eq!(
            cmds,
            vec![(0, Some(SENSOR_FAILSAFE_DUTY)), (2, Some(SENSOR_FAILSAFE_DUTY))]
        );
    }

    #[test]
    fn test_override_and_release_behavior() {
        let now = Instant::now();
        let test = ActiveFanTest {
            target: FanTestTarget::Board(3),
            duty: 60.0,
            until: now + Duration::from_secs(3),
        };
        let (cmds, claimed, active) = compute_board_fan_commands(
            &GpuFanCurves::default(),
            &[],
            &BTreeSet::from([0]),
            Some(&test),
            now,
        );
        assert!(active);
        assert_eq!(claimed, BTreeSet::from([3]));
        assert_eq!(cmds, vec![(0, None), (3, Some(60.0))]);

        let (cmds_after, claimed_after, active_after) = compute_board_fan_commands(
            &GpuFanCurves::default(),
            &[],
            &claimed,
            Some(&test),
            now + Duration::from_secs(4),
        );
        assert!(!active_after);
        assert!(claimed_after.is_empty());
        assert_eq!(cmds_after, vec![(3, None)]);
    }

    #[test]
    fn gpu_builtin_fan_commands_follow_live_pci_bus() {
        let now = Instant::now();
        let mut gpu = sample_gpu("0x1", Some("nvml-rtx2080ti"), Some(65.0), None);
        Arc::make_mut(&mut gpu.info).pci_bus = Some(1);

        let mut curves = GpuFanCurves::default();
        curves.set_profile(
            "nvml-rtx2080ti".into(),
            GpuFanProfile {
                enabled: true,
                channels: Vec::new(),
                gpu_fans: vec!["nvml-rtx2080ti".into()],
                temp_source: FanCurveTempSource::Core,
                points: default_v100_points(),
            },
        );

        let res = compute_all_fan_commands(
            &curves,
            &[gpu],
            &BTreeSet::new(),
            &BTreeMap::new(),
            None,
            now,
        );
        assert_eq!(res.gpu, vec![(1, Some(55.0))]);
        assert_eq!(res.claimed_gpu.get("nvml-rtx2080ti"), Some(&1));

        let released = compute_all_fan_commands(
            &GpuFanCurves::default(),
            &[],
            &BTreeSet::new(),
            &res.claimed_gpu,
            None,
            now,
        );
        assert_eq!(released.gpu, vec![(1, None)]);
        assert!(released.claimed_gpu.is_empty());
    }
}
