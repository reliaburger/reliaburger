//! Hand the memory glibc malloc keeps back to the kernel, on a slow timer
//! (#1936).
//!
//! glibc's malloc doesn't return freed memory to the kernel as it goes. A
//! freed block goes back on the arena's free lists for the next allocation,
//! and only the free space at the very top of the main heap is ever trimmed
//! by itself. Under a day of load, Bun's free-but-kept memory grew from 28
//! to 95 MiB while the memory it actually held fell (#1417): resident memory
//! that looks like a leak in `relish nodes`, `relish top` and `top`, on the
//! small servers and 2 GB appliances where people watch it most closely.
//!
//! glibc's `malloc_trim(0)` walks every arena and gives each whole free page
//! back with `madvise`. Bun calls it every [`MALLOC_TRIM_INTERVAL`] on
//! Tokio's blocking pool, because it locks each arena while it works and
//! must not stall a runtime worker. On any other C library (macOS, musl)
//! there is nothing to call and the loop returns at once.
//!
//! `SIGUSR2` asks for a malloc point at once (#2946): glibc's
//! `malloc_stats()` report on stderr, so the journal, then a trim, then one
//! line saying how long the trim took. The soak sends it after a slow-disk
//! fault, so its leak check reads the memory Bun holds rather than the
//! free pages glibc kept from the stall.

use std::time::{Duration, Instant};

use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;

/// How often Bun trims. Kept memory builds up over hours, so ten minutes
/// keeps resident memory within a few MiB of the live heap at a cost of six
/// short calls an hour.
pub const MALLOC_TRIM_INTERVAL: Duration = Duration::from_secs(10 * 60);

/// A trim that takes at least this long is reported on stderr: every thread
/// that allocates waits for it.
pub const SLOW_TRIM: Duration = Duration::from_millis(100);

/// Whether this build's C library has `malloc_trim`: glibc on Linux only.
pub const SUPPORTED: bool = cfg!(all(target_os = "linux", target_env = "gnu"));

/// Give malloc's free pages back to the kernel now. Returns whether glibc
/// released any memory; always `false` where [`SUPPORTED`] is `false`.
pub fn trim_now() -> bool {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // SAFETY: malloc_trim takes no pointers and touches only malloc's
        // own state, under the same per-arena locks malloc and free take, so
        // it is safe to call from any thread at any time. The argument is
        // the padding to leave at the top of the heap; 0 keeps none.
        let released = unsafe { libc::malloc_trim(0) };
        released != 0
    }
    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
    {
        false
    }
}

/// The start of the line Bun writes after each malloc point, which the
/// soak waits for in the journal.
pub const POINT_LINE_PREFIX: &str = "bun: malloc point on SIGUSR2:";

/// One malloc point: glibc's `malloc_stats()` report on stderr, then
/// [`trim_now`]. Returns whether the trim released memory and how long the
/// trim alone took; `(false, _)` where [`SUPPORTED`] is `false`.
pub fn point_now() -> (bool, Duration) {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // SAFETY: malloc_stats takes no arguments and only reads malloc's
        // own state under its per-arena locks, writing the report to
        // stderr through glibc's stdio, so any thread may call it.
        unsafe { libc::malloc_stats() };
    }
    let started = Instant::now();
    let released = trim_now();
    (released, started.elapsed())
}

/// The line Bun writes after a malloc point whose trim took `took`.
pub fn point_line(took: Duration, released: bool) -> String {
    if !SUPPORTED {
        return format!("{POINT_LINE_PREFIX} no glibc malloc here, nothing to report");
    }
    let released = if released { "yes" } else { "no" };
    format!(
        "{POINT_LINE_PREFIX} malloc_stats above, malloc_trim took {} ms, released memory: {released}",
        took.as_millis()
    )
}

/// Catch `SIGUSR2` from now on, for [`run_point_loop`]. Signals that
/// arrive before the loop starts wait for it. `None`, with a line on
/// stderr, if the handler couldn't be installed.
///
/// Call it on every Unix, glibc or not, so the signal never falls through
/// to its default action, which ends the process.
#[cfg(unix)]
pub fn listen_for_points() -> Option<tokio::signal::unix::Signal> {
    use tokio::signal::unix::{SignalKind, signal};
    match signal(SignalKind::user_defined2()) {
        Ok(requests) => Some(requests),
        Err(error) => {
            crate::diag!("bun: failed to install the SIGUSR2 malloc point handler: {error}");
            None
        }
    }
}

/// Call `point` on the blocking pool for each signal `requests` receives,
/// until `shutdown`, and report each one on stderr. `point` returns
/// whether the trim released memory and how long it took.
#[cfg(unix)]
pub async fn run_point_loop<F>(
    mut requests: tokio::signal::unix::Signal,
    shutdown: CancellationToken,
    point: F,
) where
    F: Fn() -> (bool, Duration) + Clone + Send + 'static,
{
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => return,
            received = requests.recv() => {
                if received.is_none() {
                    return;
                }
            }
        }
        // A join error means the runtime is shutting down.
        let Ok((released, took)) = tokio::task::spawn_blocking(point.clone()).await else {
            return;
        };
        crate::diag!("{}", point_line(took, released));
    }
}

/// The stderr line for a trim that took `took`, or `None` if it was quick.
pub fn slow_trim_warning(took: Duration) -> Option<String> {
    (took >= SLOW_TRIM).then(|| format!("bun: malloc_trim took {} ms", took.as_millis()))
}

/// Trim every [`MALLOC_TRIM_INTERVAL`] until `shutdown`, where glibc can.
pub async fn run_malloc_trim_loop(shutdown: CancellationToken) {
    if !SUPPORTED {
        return;
    }
    run_trim_loop(MALLOC_TRIM_INTERVAL, shutdown, trim_now).await;
}

/// Call `trim` on the blocking pool every `interval` until `shutdown`.
///
/// The first call comes a full interval after the start: a node that just
/// started has freed little yet. A trim that runs late delays the next one
/// rather than bunching them up.
pub async fn run_trim_loop<F>(interval: Duration, shutdown: CancellationToken, trim: F)
where
    F: Fn() -> bool + Clone + Send + 'static,
{
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // The first tick completes at once; skip it.
    ticker.tick().await;
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = ticker.tick() => {}
        }
        let trim = trim.clone();
        // Timed on the blocking thread, so a wait for a free one in a busy
        // pool doesn't count as a slow trim (#2323).
        let timed = move || {
            let started = Instant::now();
            trim();
            started.elapsed()
        };
        // A join error means the runtime is shutting down.
        let Ok(took) = tokio::task::spawn_blocking(timed).await else {
            return;
        };
        if let Some(warning) = slow_trim_warning(took) {
            crate::diag!("{warning}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::mpsc;

    /// A fake trim that reports each call on a channel.
    fn reporting_trim() -> (
        impl Fn() -> bool + Clone + Send + 'static,
        mpsc::UnboundedReceiver<()>,
    ) {
        let (tx, rx) = mpsc::unbounded_channel();
        (move || tx.send(()).is_ok(), rx)
    }

    #[tokio::test(start_paused = true)]
    async fn trims_once_per_interval_starting_one_interval_in() {
        let interval = Duration::from_secs(600);
        let shutdown = CancellationToken::new();
        let (trim, mut calls) = reporting_trim();
        let start = tokio::time::Instant::now();
        let watcher = async {
            let mut at = Vec::new();
            for _ in 0..3 {
                calls.recv().await.unwrap();
                at.push(start.elapsed());
            }
            shutdown.cancel();
            at
        };
        let ((), at) = tokio::join!(run_trim_loop(interval, shutdown.clone(), trim), watcher);
        assert_eq!(at, vec![interval, interval * 2, interval * 3]);
    }

    #[tokio::test(start_paused = true)]
    async fn returns_without_trimming_when_already_cancelled() {
        let shutdown = CancellationToken::new();
        shutdown.cancel();
        let count = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&count);
        let trim = move || {
            counter.fetch_add(1, Ordering::SeqCst);
            true
        };
        run_trim_loop(Duration::from_secs(600), shutdown, trim).await;
        assert_eq!(count.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn stops_between_trims_when_cancelled() {
        let interval = Duration::from_secs(600);
        let shutdown = CancellationToken::new();
        let (trim, mut calls) = reporting_trim();
        let start = tokio::time::Instant::now();
        let watcher = async {
            calls.recv().await.unwrap();
            // Halfway to the second trim.
            tokio::time::sleep(interval / 2).await;
            shutdown.cancel();
        };
        tokio::join!(run_trim_loop(interval, shutdown.clone(), trim), watcher);
        // The loop returned on the cancel, not at the next tick.
        assert_eq!(start.elapsed(), interval + interval / 2);
        assert!(calls.try_recv().is_err(), "no second trim after the cancel");
    }

    #[tokio::test(start_paused = true)]
    async fn the_loop_waits_only_where_glibc_can_trim() {
        let shutdown = CancellationToken::new();
        let finished = tokio::time::timeout(
            Duration::from_secs(1),
            run_malloc_trim_loop(shutdown.clone()),
        )
        .await
        .is_ok();
        // On glibc the loop runs until shutdown; elsewhere it's a no-op.
        assert_eq!(finished, !SUPPORTED);
    }

    #[test]
    fn supported_only_on_linux_glibc() {
        assert_eq!(
            SUPPORTED,
            cfg!(target_os = "linux") && cfg!(target_env = "gnu")
        );
    }

    #[test]
    fn trim_now_is_safe_to_call_and_a_no_op_off_glibc() {
        // Free something first so glibc has pages it could hand back.
        drop(vec![0u8; 4 << 20]);
        let released = trim_now();
        if !SUPPORTED {
            assert!(!released);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_point_signal_runs_one_point_per_signal() {
        use nix::sys::signal::{Signal, raise};

        // The stream is registered before the first raise, so tokio's
        // handler, not the default action, catches it.
        let requests = listen_for_points().unwrap();
        let shutdown = CancellationToken::new();
        let (trim, mut calls) = reporting_trim();
        let point = move || (trim(), Duration::ZERO);
        let points = tokio::spawn(run_point_loop(requests, shutdown.clone(), point));
        for _ in 0..2 {
            raise(Signal::SIGUSR2).unwrap();
            tokio::time::timeout(Duration::from_secs(5), calls.recv())
                .await
                .expect("a point within 5 s of the signal")
                .unwrap();
        }
        shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(5), points)
            .await
            .expect("the loop returns on the cancel")
            .unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_signal_before_the_loop_starts_waits_for_it() {
        use nix::sys::signal::{Signal, raise};

        // Bun installs the handler at the top of run_agent and starts the
        // loop much later: a SIGUSR2 in between neither kills it nor is lost.
        let requests = listen_for_points().unwrap();
        raise(Signal::SIGUSR2).unwrap();
        let shutdown = CancellationToken::new();
        let (trim, mut calls) = reporting_trim();
        let point = move || (trim(), Duration::ZERO);
        let points = tokio::spawn(run_point_loop(requests, shutdown.clone(), point));
        tokio::time::timeout(Duration::from_secs(5), calls.recv())
            .await
            .expect("the early signal's point once the loop runs")
            .unwrap();
        shutdown.cancel();
        points.await.unwrap();
    }

    #[test]
    fn a_point_line_says_how_long_the_trim_took() {
        let line = point_line(Duration::from_millis(12), true);
        if SUPPORTED {
            assert_eq!(
                line,
                "bun: malloc point on SIGUSR2: malloc_stats above, malloc_trim took 12 ms, released memory: yes"
            );
        } else {
            assert_eq!(
                line,
                "bun: malloc point on SIGUSR2: no glibc malloc here, nothing to report"
            );
        }
        assert!(point_line(Duration::ZERO, false).starts_with(POINT_LINE_PREFIX));
    }

    #[test]
    fn point_now_is_safe_to_call_and_a_no_op_off_glibc() {
        drop(vec![0u8; 4 << 20]);
        let (released, _took) = point_now();
        if !SUPPORTED {
            assert!(!released);
        }
    }

    #[test]
    fn only_a_slow_trim_is_reported() {
        assert_eq!(slow_trim_warning(Duration::from_millis(99)), None);
        assert_eq!(
            slow_trim_warning(Duration::from_millis(250)).as_deref(),
            Some("bun: malloc_trim took 250 ms")
        );
    }
}
