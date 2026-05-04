//! Tracks Embassy executor idle time using `embassy-executor`'s trace callbacks.
//!
//! With the `trace` feature enabled, Embassy calls `_embassy_trace_poll_start`
//! when the executor leaves idle to poll ready work, and
//! `_embassy_trace_executor_idle` when it has no more work ready. We timestamp
//! those transitions with the HAL monotonic clock and attribute each elapsed span
//! to the previous executor state.
//!
//! `sample()` folds in the open span up to the sample point, returns the idle
//! percentage for the interval since the previous sample, and resets the
//! interval counters. The callbacks run from executor internals, so they avoid
//! allocation, logging, async primitives, and other runtime-dependent work.
//!
//! Call `init()` once after `esp_hal::init()`. Before then, trace callbacks are
//! ignored so they do not read the HAL clock before it is reliable.
#![allow(dead_code)]

use core::cell::RefCell;
use critical_section::Mutex;
use esp_hal::time::Instant;

pub fn init() {
    let now = Instant::now().duration_since_epoch().as_micros();
    critical_section::with(|cs| METER.borrow_ref_mut(cs).init(now));
}

pub fn sample() -> Option<CpuUsageSample> {
    critical_section::with(|cs| {
        METER
            .borrow_ref_mut(cs)
            .sample(Instant::now().duration_since_epoch().as_micros())
    })
}

#[derive(Clone, Copy, Debug)]
pub struct CpuUsageSample {
    /// Idle percentage for the sampled interval.
    pub idle_percent: u8,
    /// Number of executor state transitions observed in the sampled interval.
    pub transitions: u32,
}

//
// Internals.

static METER: Mutex<RefCell<CpuUsageMeter>> = Mutex::new(RefCell::new(CpuUsageMeter::new()));

#[derive(Clone, Copy, PartialEq)]
enum ExecutorState {
    Active,
    Idle,
}

struct CpuUsageMeter {
    // Whether measurement has been enabled.
    initialized: bool,
    // Executor state for the open span that started at `last_micros`.
    state: ExecutorState,
    // Microsecond timestamp of the most recent trace event or sample.
    last_micros: u64,

    // Microseconds spent idle in the current sample interval.
    idle_micros: u64,
    // All microseconds observed in the current sample interval.
    total_micros: u64,

    // Number of trace-driven executor state transitions in the current sample interval.
    transitions: u32,
}

impl CpuUsageMeter {
    const fn new() -> Self {
        Self {
            initialized: false,
            state: ExecutorState::Active,
            last_micros: 0,
            idle_micros: 0,
            total_micros: 0,
            transitions: 0,
        }
    }

    fn init(&mut self, now: u64) {
        self.initialized = true;
        self.state = ExecutorState::Active;
        self.last_micros = now;
        self.idle_micros = 0;
        self.total_micros = 0;
        self.transitions = 0;
    }

    fn sample(&mut self, now: u64) -> Option<CpuUsageSample> {
        if !self.initialized {
            return None;
        }

        // Include the open interval up to the caller's sample point.
        let delta = now - self.last_micros;
        self.total_micros = self.total_micros + delta;
        if self.state == ExecutorState::Idle {
            self.idle_micros = self.idle_micros + delta;
        }
        self.last_micros = now;

        if self.total_micros == 0 {
            return None;
        }

        let idle_micros = self.idle_micros.min(self.total_micros);
        let idle_percent = (idle_micros * 100 / self.total_micros) as u8;

        let sample = CpuUsageSample {
            idle_percent,
            transitions: self.transitions,
        };

        self.idle_micros = 0;
        self.total_micros = 0;
        self.transitions = 0;

        Some(sample)
    }
}

//
// embassy-executor 'trace' callbacks.

// Embassy requires every trace callback symbol to exist when the `trace`
// feature is enabled. The task lifecycle callbacks are provided as no-ops
// because this module only measures aggregate executor idle time.

#[unsafe(no_mangle)]
fn _embassy_trace_poll_start(_executor_id: u32) {
    critical_section::with(|cs| {
        let mut meter = METER.borrow_ref_mut(cs);
        if meter.initialized {
            meter.transitions += 1;

            let now = Instant::now().duration_since_epoch().as_micros();
            let delta = now - meter.last_micros;
            meter.total_micros = meter.total_micros + delta;
            // Note: assumes we came out of executor_idle. This means we're
            // folding task_ready_begin bookkeeping time into idle time.
            meter.idle_micros = meter.idle_micros + delta;

            meter.state = ExecutorState::Active;
            meter.last_micros = now;
        }
    });
}

#[unsafe(no_mangle)]
fn _embassy_trace_executor_idle(_executor_id: u32) {
    critical_section::with(|cs| {
        let mut meter = METER.borrow_ref_mut(cs);
        if meter.initialized {
            meter.transitions += 1;

            let now = Instant::now().duration_since_epoch().as_micros();
            let delta = now - meter.last_micros;
            meter.total_micros = meter.total_micros + delta;

            meter.state = ExecutorState::Idle;
            meter.last_micros = now;
        }
    });
}

#[unsafe(no_mangle)]
fn _embassy_trace_task_new(_executor_id: u32, _task_id: u32) {}

#[unsafe(no_mangle)]
fn _embassy_trace_task_end(_executor_id: u32, _task_id: u32) {}

#[unsafe(no_mangle)]
fn _embassy_trace_task_ready_begin(_executor_id: u32, _task_id: u32) {}

#[unsafe(no_mangle)]
fn _embassy_trace_task_exec_begin(_executor_id: u32, _task_id: u32) {}

#[unsafe(no_mangle)]
fn _embassy_trace_task_exec_end(_executor_id: u32, _task_id: u32) {}
