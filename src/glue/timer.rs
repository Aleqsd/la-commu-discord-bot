//! `core::io::Timer` over `Date.now()` and `setTimeout` (`worker::Delay`). Sleeping costs no CPU.

use std::time::Duration;

use la_commu_core::io::Timer;
use worker::{Date, Delay};

/// `setTimeout` takes a 32-bit millisecond count; longer waits are clamped (about 24.8 days).
const MAX_DELAY_MS: u64 = i32::MAX as u64;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WorkerTimer;

impl Timer for WorkerTimer {
    fn now_ms(&self) -> u64 {
        Date::now().as_millis()
    }

    async fn sleep(&self, ms: u64) {
        if ms == 0 {
            return;
        }
        Delay::from(Duration::from_millis(ms.min(MAX_DELAY_MS))).await;
    }
}
