//! Real CPU work: hashing until the calling thread has used a given amount
//! of CPU time.
//!
//! Measured in the thread's own CPU time, not wall time, so the cost is the
//! same on a fast machine and a slow one, and a CPU limit stretches it the
//! way it stretches real work: a container throttled to a quarter of a core
//! takes about four times as long, in wall time, to finish the same query.
//! That's what makes web's CPU limit (V2) and db's CPU near its limit (V3)
//! real bottlenecks rather than sleeps.

use std::time::Duration;

use sha2::{Digest, Sha256};

/// CPU time the calling thread has used so far.
fn thread_cpu_time() -> Duration {
    let mut spec = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `spec` is a valid, writable timespec on this stack frame, and
    // CLOCK_THREAD_CPUTIME_ID exists on both Linux and macOS. On the
    // (impossible) failure the timespec stays zero, and the loop below then
    // stops at its iteration bound instead of spinning forever.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut spec) };
    if rc != 0 {
        return Duration::ZERO;
    }
    Duration::new(spec.tv_sec as u64, spec.tv_nsec as u32)
}

/// Hash until this thread has spent `cost` of CPU time, and return the
/// digest's first byte so the work can't be optimised away.
///
/// Blocking: call it from `spawn_blocking`, never on the async runtime.
pub fn burn(cost: Duration) -> u8 {
    if cost.is_zero() {
        return 0;
    }
    let started = thread_cpu_time();
    let mut digest = [0u8; 32];
    // An upper bound on the work, so a broken clock can't hang a request:
    // a SHA-256 block takes well under a microsecond, so this is far more
    // than any cost the shop asks for.
    let limit = cost.as_micros().saturating_mul(50).max(1_000) as u64;
    for round in 0..limit {
        for _ in 0..64 {
            digest = Sha256::digest(digest).into();
        }
        if round % 4 == 0 && thread_cpu_time().saturating_sub(started) >= cost {
            break;
        }
    }
    digest[0]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn burning_uses_about_the_cpu_time_asked_for() {
        let before = thread_cpu_time();
        burn(Duration::from_millis(20));
        let used = thread_cpu_time() - before;
        assert!(used >= Duration::from_millis(20), "{used:?}");
        // Generous: a loaded CI host may preempt between the checks.
        assert!(used < Duration::from_millis(200), "{used:?}");
    }

    #[test]
    fn no_cost_is_no_work() {
        assert_eq!(burn(Duration::ZERO), 0);
    }
}
