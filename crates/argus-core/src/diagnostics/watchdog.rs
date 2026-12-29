//! Lock-light hardware and driver call watchdog for catching system hangs and slow IOCTLs.
//!
//! Tracks active driver/hardware calls in fixed slots with zero disk I/O during normal fast paths.
//! When an active call stalls beyond the hang threshold, a background monitor persists a warning
//! immediately so hard freezes leave a breadcrumb identifying the stalled device or API.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const SLOT_COUNT: usize = 16;
const HANG_THRESHOLD_MS: u64 = 1_500;
const SLOW_DONE_THRESHOLD_MS: u64 = 150;
const POLL_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Default)]
struct SlotData {
    active: bool,
    warned_hang: bool,
    phase: &'static str,
    context: u64,
    detail: u32,
    entered: Option<Instant>,
}

struct Slot {
    state: Mutex<SlotData>,
}

impl Slot {
    const fn new() -> Self {
        Self {
            state: Mutex::new(SlotData {
                active: false,
                warned_hang: false,
                phase: "",
                context: 0,
                detail: 0,
                entered: None,
            }),
        }
    }
}

static SLOTS: [Slot; SLOT_COUNT] = [
    Slot::new(),
    Slot::new(),
    Slot::new(),
    Slot::new(),
    Slot::new(),
    Slot::new(),
    Slot::new(),
    Slot::new(),
    Slot::new(),
    Slot::new(),
    Slot::new(),
    Slot::new(),
    Slot::new(),
    Slot::new(),
    Slot::new(),
    Slot::new(),
];

static MONITOR_STARTED: OnceLock<()> = OnceLock::new();
static DROPPED_OVERFLOW: AtomicU64 = AtomicU64::new(0);

#[cfg(not(test))]
fn ensure_monitor() {
    MONITOR_STARTED.get_or_init(|| {
        let _ = std::thread::Builder::new()
            .name("argus-hw-watchdog".into())
            .spawn(monitor_loop);
    });
}

#[cfg(test)]
fn ensure_monitor() {
    let _ = &MONITOR_STARTED;
}

#[cfg(not(test))]
fn monitor_loop() {
    loop {
        std::thread::sleep(POLL_INTERVAL);
        let now = Instant::now();
        for slot in &SLOTS {
            let mut report: Option<(&'static str, u64, u32, u128)> = None;
            if let Ok(mut guard) = slot.state.try_lock()
                && guard.active
                && !guard.warned_hang
                && let Some(entered) = guard.entered
            {
                let elapsed = now.saturating_duration_since(entered);
                if elapsed.as_millis() >= u128::from(HANG_THRESHOLD_MS) {
                    guard.warned_hang = true;
                    report = Some((
                        guard.phase,
                        guard.context,
                        guard.detail,
                        elapsed.as_millis(),
                    ));
                }
            }
            if let Some((phase, context, detail, elapsed_ms)) = report {
                log::warn!(
                    "flight.watchdog: stuck phase={phase}; context={context}; detail=0x{detail:x}; elapsed_ms={elapsed_ms}"
                );
            }
        }
    }
}

/// RAII guard recording an in-flight hardware or driver call.
pub struct WatchdogGuard {
    slot_index: Option<usize>,
    phase: &'static str,
    context: u64,
    detail: u32,
    entered: Instant,
}

impl WatchdogGuard {
    /// Registers the beginning of a potentially blocking hardware/driver operation.
    pub fn enter(phase: &'static str, context: u64, detail: u32) -> Self {
        ensure_monitor();
        let entered = Instant::now();
        let mut slot_index = None;
        for (idx, slot) in SLOTS.iter().enumerate() {
            if let Ok(mut guard) = slot.state.try_lock()
                && !guard.active
            {
                guard.active = true;
                guard.warned_hang = false;
                guard.phase = phase;
                guard.context = context;
                guard.detail = detail;
                guard.entered = Some(entered);
                slot_index = Some(idx);
                break;
            }
        }
        if slot_index.is_none() {
            let total = DROPPED_OVERFLOW.fetch_add(1, Ordering::Relaxed) + 1;
            if total == 1 || total.is_multiple_of(128) {
                log::warn!(
                    "flight.watchdog: slot_overflow phase={phase}; context={context}; detail=0x{detail:x}; overflows={total}"
                );
            }
        }
        Self {
            slot_index,
            phase,
            context,
            detail,
            entered,
        }
    }
}

impl Drop for WatchdogGuard {
    fn drop(&mut self) {
        let mut warned_hang = false;
        if let Some(idx) = self.slot_index {
            let mut guard = SLOTS[idx].state.lock().unwrap_or_else(|e| e.into_inner());
            warned_hang = guard.warned_hang;
            guard.active = false;
            guard.warned_hang = false;
            guard.entered = None;
        }
        let elapsed_ms = self.entered.elapsed().as_millis();
        if warned_hang || elapsed_ms >= u128::from(SLOW_DONE_THRESHOLD_MS) {
            log::warn!(
                "flight.watchdog: slow_done phase={}; context={}; detail=0x{:x}; duration_ms={}; prior_hang={}",
                self.phase,
                self.context,
                self.detail,
                elapsed_ms,
                warned_hang
            );
        }
    }
}
