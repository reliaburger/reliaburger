//! How late the host runs a thread that asked to wake up.
//!
//! A wall-clock bound in a test can't tell a host too busy to run anything
//! on time from the code holding a runtime worker: both make tokio's timers
//! fire late. A plain OS thread can. [`HostLateness`] sleeps 10 ms at a time
//! on a thread of its own, outside tokio, and keeps the worst overrun. A
//! worker held by the code under test doesn't make that thread late; a
//! starved host makes every thread late, that one included. So a bound plus
//! [`HostLateness::worst`] stays tight on a quiet host and stretches only as
//! far as a busy one does (#2801, #2955).
//!
//! Included with `#[path = "support/host_lateness.rs"] mod host_lateness;`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// The worst wake-up lateness of a plain OS thread sleeping 10 ms at a time,
/// while it runs: how long the host kept a runnable thread off a CPU.
pub struct HostLateness {
    worst_nanos: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
}

impl HostLateness {
    const STEP: Duration = Duration::from_millis(10);

    /// Start the probe's thread. It stops when the probe is dropped.
    pub fn start() -> Self {
        let worst_nanos = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (worst, stopping) = (Arc::clone(&worst_nanos), Arc::clone(&stop));
        std::thread::spawn(move || {
            while !stopping.load(Ordering::Relaxed) {
                let asked = Instant::now();
                std::thread::sleep(Self::STEP);
                let late = asked.elapsed().saturating_sub(Self::STEP);
                let nanos = u64::try_from(late.as_nanos()).unwrap_or(u64::MAX);
                worst.fetch_max(nanos, Ordering::Relaxed);
            }
        });
        Self { worst_nanos, stop }
    }

    /// The worst lateness the thread has seen so far.
    pub fn worst(&self) -> Duration {
        Duration::from_nanos(self.worst_nanos.load(Ordering::Relaxed))
    }
}

impl Drop for HostLateness {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}
