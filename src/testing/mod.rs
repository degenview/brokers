//! Test support shared with the application: a loopback mock exchange and doubles for the network
//! port. Compiled only for this
//! crate's tests and under the `testing` feature.

pub mod conformance;
pub(crate) mod loopback;
pub mod margin_conformance;
pub mod mock;
pub mod network;

use std::sync::atomic::{AtomicI64, Ordering};

use crate::adapter::{Clock, SystemClock};

/// A clock that runs in real time but can be pushed forward by hand: a test makes the machine
/// "sleep" by calling [`ManualClock::advance`], without waiting.
#[derive(Default)]
pub struct ManualClock {
    offset_ms: AtomicI64,
    set_ahead_ms: AtomicI64,
}

impl ManualClock {
    /// `_start_ms` is ignored: the clock starts at the system's time. Date a test's records from
    /// the system clock, not from a fixed instant.
    pub fn new(_start_ms: i64) -> Self {
        Self::default()
    }

    /// Lets `ms` pass at once.
    pub fn advance(&self, ms: i64) {
        self.offset_ms.fetch_add(ms, Ordering::SeqCst);
    }

    /// Sets the computer's clock `ms` ahead of where it is (back, when negative). No time passes.
    pub fn set_ahead(&self, ms: i64) {
        self.set_ahead_ms.fetch_add(ms, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now_ms(&self) -> i64 {
        SystemClock.now_ms()
            + self.offset_ms.load(Ordering::SeqCst)
            + self.set_ahead_ms.load(Ordering::SeqCst)
    }

    fn uptime_ms(&self) -> i64 {
        SystemClock.uptime_ms() + self.offset_ms.load(Ordering::SeqCst)
    }
}

/// A clock that always shows the same time.
pub struct FixedClock(pub i64);

impl Clock for FixedClock {
    fn now_ms(&self) -> i64 {
        self.0
    }
}
