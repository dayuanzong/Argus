//! Safe PWM control for Nuvoton Super I/O fan channels (e.g. NCT6798D).
//!
//! Only explicitly requested channels are taken over, original hardware mode and
//! duty values are snapshotted before the first write, and every taken-over
//! channel is automatically restored to BIOS control on explicit release,
//! watchdog expiration, or service shutdown.

use std::time::{Duration, Instant};

use super::{Chip, IsaGuard, ProbeStatus, config, read_port, write_port};

pub(crate) const NCT_MAX_CHANNELS: usize = 7;
pub(crate) const WATCHDOG_TIMEOUT: Duration = Duration::from_secs(6);

const FAN_CONTROL_MODE_REG: [u16; NCT_MAX_CHANNELS] =
    [0x102, 0x202, 0x302, 0x802, 0x902, 0xA02, 0xB02];
const FAN_PWM_COMMAND_REG: [u16; NCT_MAX_CHANNELS] =
    [0x109, 0x209, 0x309, 0x809, 0x909, 0xA09, 0xB09];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SavedChannel {
    mode: u8,
    command: u8,
}

trait FanRegIo {
    fn read_reg(&self, reg: u16) -> Option<u8>;
    fn write_reg(&self, reg: u16, value: u8) -> bool;
    fn channel_count(&self) -> usize;
}

struct ChipFanIo<'a>(&'a Chip);

impl<'a> FanRegIo for ChipFanIo<'a> {
    fn read_reg(&self, reg: u16) -> Option<u8> {
        self.0.byte(reg)
    }

    fn write_reg(&self, reg: u16, value: u8) -> bool {
        self.0.write_byte(reg, value)
    }

    fn channel_count(&self) -> usize {
        self.0.nuvoton_fan_channels().min(NCT_MAX_CHANNELS)
    }
}

/// Converts a 0..=100 percentage into an 8-bit PWM register duty value.
pub(crate) fn duty_percent_to_raw(percent: f32) -> u8 {
    let clamped = if percent.is_finite() {
        percent.clamp(0.0, 100.0)
    } else {
        100.0
    };
    ((clamped / 100.0) * 255.0).round() as u8
}

#[derive(Default)]
struct FanState {
    saved: [Option<SavedChannel>; NCT_MAX_CHANNELS],
    last_heartbeat: Option<Instant>,
}

impl FanState {
    fn has_active(&self) -> bool {
        self.saved.iter().any(Option::is_some)
    }

    fn apply_with_io(&mut self, io: &dyn FanRegIo, commands: &[(u8, Option<f32>)]) -> bool {
        let count = io.channel_count();
        let mut all_ok = true;
        for &(ch, target) in commands {
            let idx = usize::from(ch);
            if idx >= count {
                all_ok = false;
                continue;
            }
            match target {
                Some(percent) => {
                    if self.saved[idx].is_none() {
                        let Some(mode) = io.read_reg(FAN_CONTROL_MODE_REG[idx]) else {
                            all_ok = false;
                            continue;
                        };
                        let Some(command) = io.read_reg(FAN_PWM_COMMAND_REG[idx]) else {
                            all_ok = false;
                            continue;
                        };
                        self.saved[idx] = Some(SavedChannel { mode, command });
                    }
                    let raw = duty_percent_to_raw(percent);
                    if !io.write_reg(FAN_CONTROL_MODE_REG[idx], 0)
                        || !io.write_reg(FAN_PWM_COMMAND_REG[idx], raw)
                    {
                        all_ok = false;
                    }
                }
                None => {
                    if !self.restore_channel_with_io(io, idx) {
                        all_ok = false;
                    }
                }
            }
        }
        self.last_heartbeat = self.has_active().then(Instant::now);
        all_ok
    }

    fn restore_channel_with_io(&mut self, io: &dyn FanRegIo, idx: usize) -> bool {
        let Some(orig) = self.saved[idx] else {
            return true;
        };
        if idx >= io.channel_count() {
            return false;
        }
        // Write command back before mode so the transition back to SmartFan is clean.
        let ok = io.write_reg(FAN_PWM_COMMAND_REG[idx], orig.command)
            && io.write_reg(FAN_CONTROL_MODE_REG[idx], orig.mode);
        if ok {
            self.saved[idx] = None;
        }
        if !self.has_active() {
            self.last_heartbeat = None;
        }
        ok
    }

    fn restore_all_with_io(&mut self, io: &dyn FanRegIo) -> bool {
        let mut all_ok = true;
        for idx in 0..NCT_MAX_CHANNELS {
            if self.saved[idx].is_some() && !self.restore_channel_with_io(io, idx) {
                all_ok = false;
            }
        }
        all_ok
    }
}

/// Manages hardware access for Nuvoton Super I/O fan PWM control.
#[derive(Default)]
pub(crate) struct BoardFanController {
    chip: Option<Chip>,
    attempted: bool,
    state: FanState,
}

impl BoardFanController {
    pub(crate) fn is_expired(&self) -> bool {
        self.state.has_active()
            && self
                .state
                .last_heartbeat
                .is_some_and(|at| at.elapsed() >= WATCHDOG_TIMEOUT)
    }

    pub(crate) fn apply(&mut self, commands: &[(u8, Option<f32>)]) -> bool {
        if commands.is_empty() && !self.state.has_active() {
            return true;
        }
        if commands.iter().all(|(_, target)| target.is_none()) && !self.state.has_active() {
            return true;
        }
        let Some(_isa) = IsaGuard::acquire() else {
            return false;
        };
        if self.chip.is_none() && !self.attempted {
            self.attempted = true;
            let mut probe = ProbeStatus::default();
            if let Some(detected) = config::detect(&mut probe)
                && detected.nuvoton_fan_channels() > 0
            {
                self.chip = Some(detected);
            }
        }
        let Some(chip) = self.chip.as_ref() else {
            return false;
        };
        with_unlocked_nuvoton(chip, |io| self.state.apply_with_io(&io, commands))
            .unwrap_or(false)
    }

    pub(crate) fn restore_all(&mut self) -> bool {
        if !self.state.has_active() {
            return true;
        }
        let Some(_isa) = IsaGuard::acquire() else {
            return false;
        };
        let Some(chip) = self.chip.as_ref() else {
            return false;
        };
        with_unlocked_nuvoton(chip, |io| self.state.restore_all_with_io(&io)).unwrap_or(false)
    }
}

impl Drop for BoardFanController {
    fn drop(&mut self) {
        let _ = self.restore_all();
    }
}

fn with_unlocked_nuvoton<T>(chip: &Chip, f: impl FnOnce(ChipFanIo<'_>) -> T) -> Option<T> {
    if chip.nuvoton_fan_channels() == 0 {
        return None;
    }
    let run = || {
        if !write_port(&chip.module, chip.base + 5, 0x4e) {
            return None;
        }
        let bank = read_port(&chip.module, chip.base + 6);
        let result = bank.map(|_| f(ChipFanIo(chip)));
        if let Some(bank) = bank {
            let _ = write_port(&chip.module, chip.base + 5, 0x4e);
            let _ = write_port(&chip.module, chip.base + 6, bank);
        }
        result
    };
    if chip.uses_nuvoton_latch() {
        config::with_monitor_access(&chip.module, chip.port, || Ok(run())).ok()?
    } else {
        run()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;

    struct FakeFanIo {
        regs: RefCell<HashMap<u16, u8>>,
        channels: usize,
    }

    impl FakeFanIo {
        fn with_defaults(channels: usize) -> Self {
            let mut map = HashMap::new();
            for i in 0..channels {
                map.insert(FAN_CONTROL_MODE_REG[i], 5); // SmartFan IV
                map.insert(FAN_PWM_COMMAND_REG[i], 102); // ~40%
            }
            Self {
                regs: RefCell::new(map),
                channels,
            }
        }
    }

    impl FanRegIo for FakeFanIo {
        fn read_reg(&self, reg: u16) -> Option<u8> {
            self.regs.borrow().get(&reg).copied()
        }

        fn write_reg(&self, reg: u16, value: u8) -> bool {
            self.regs.borrow_mut().insert(reg, value);
            true
        }

        fn channel_count(&self) -> usize {
            self.channels
        }
    }

    #[test]
    fn takeover_snapshots_original_registers_and_restores_cleanly() {
        let io = FakeFanIo::with_defaults(7);
        let mut state = FanState::default();

        // Take over channel 0 at 60%, then adjust to 80%. Channel 1 stays untouched.
        assert!(state.apply_with_io(&io, &[(0, Some(60.0))]));
        assert_eq!(io.read_reg(FAN_CONTROL_MODE_REG[0]), Some(0));
        assert_eq!(io.read_reg(FAN_PWM_COMMAND_REG[0]), Some(153));
        assert_eq!(io.read_reg(FAN_CONTROL_MODE_REG[1]), Some(5));
        assert_eq!(io.read_reg(FAN_PWM_COMMAND_REG[1]), Some(102));

        assert!(state.apply_with_io(&io, &[(0, Some(80.0))]));
        assert_eq!(io.read_reg(FAN_PWM_COMMAND_REG[0]), Some(204));
        // Original snapshot must remain (5, 102), not overwritten by (0, 153).
        assert_eq!(
            state.saved[0],
            Some(SavedChannel {
                mode: 5,
                command: 102
            })
        );

        // Releasing channel 0 restores original mode and duty.
        assert!(state.apply_with_io(&io, &[(0, None)]));
        assert_eq!(io.read_reg(FAN_CONTROL_MODE_REG[0]), Some(5));
        assert_eq!(io.read_reg(FAN_PWM_COMMAND_REG[0]), Some(102));
        assert!(!state.has_active());
    }

    #[test]
    fn restore_all_recovers_multiple_active_channels_and_rejects_out_of_range() {
        let io = FakeFanIo::with_defaults(5);
        let mut state = FanState::default();
        assert!(!state.apply_with_io(&io, &[(0, Some(50.0)), (3, Some(75.0)), (6, Some(40.0))]));
        assert!(state.has_active());
        assert!(state.restore_all_with_io(&io));
        assert!(!state.has_active());
        assert_eq!(io.read_reg(FAN_CONTROL_MODE_REG[0]), Some(5));
        assert_eq!(io.read_reg(FAN_CONTROL_MODE_REG[3]), Some(5));
    }

    #[test]
    fn duty_conversion_clamps_bounds_and_non_finite() {
        assert_eq!(duty_percent_to_raw(-10.0), 0);
        assert_eq!(duty_percent_to_raw(0.0), 0);
        assert_eq!(duty_percent_to_raw(50.0), 128);
        assert_eq!(duty_percent_to_raw(100.0), 255);
        assert_eq!(duty_percent_to_raw(150.0), 255);
        assert_eq!(duty_percent_to_raw(f32::NAN), 255);
    }
}
