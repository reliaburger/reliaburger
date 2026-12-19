//! Bun's tokio runtime, with its runtime workers and its blocking pool told
//! apart by name (#2726).
//!
//! Tokio names every thread it starts the same way, `tokio-rt-worker` by
//! default: the few runtime workers that poll tasks and drive timers, and
//! the dozens of blocking-pool threads that run `spawn_blocking` closures.
//! A blocking-pool thread in `fsync` is how Bun is meant to work; a runtime
//! worker in `fsync` is the bug #2565 hunted. The loop watchdog's snapshot
//! shows thread names, so with one name for both a correct `spawn_blocking`
//! looked like a blocked worker, and the 0.4.0 soak's evidence was read that
//! way.
//!
//! So Bun names its threads itself. Tokio asks the name function once per
//! thread it starts, in the thread that starts it, and it starts the runtime
//! workers first, all of them, while the runtime is being built. But a
//! name isn't a role. Tokio starts a worker by queueing its start task on
//! the blocking pool, and any idle pool thread may pick that task up: the
//! thread started for it, or one started a moment later for a
//! `spawn_blocking` closure, if that one gets to the queue first (#2771).
//!
//! So [`build`] doesn't hand the runtime over until every worker has
//! reported in. A worker parks as soon as it has nothing to do, and a
//! freshly built runtime has nothing for it, so each one's first park is
//! the sign it is running. Until then nothing else can reach the blocking
//! pool, because nobody else holds the runtime. The first [`worker_count`]
//! names are the workers', and the threads that carry them are the ones
//! that took the workers' start tasks; every later thread is a
//! blocking-pool thread's. The one exception is `block_in_place`, which
//! hands its worker's queue to a fresh thread from the pool; Bun's code
//! doesn't call it.

use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

/// The name of a runtime worker, which polls tasks and drives timers.
/// Linux keeps 15 bytes of a thread name, and this is exactly 15.
pub const WORKER_THREAD_NAME: &str = "tokio-rt-worker";

/// The name of a blocking-pool thread, which runs `spawn_blocking` work.
pub const BLOCKING_THREAD_NAME: &str = "tokio-blocking";

/// How many runtime workers tokio would start by default: the
/// `TOKIO_WORKER_THREADS` environment variable, as tokio reads it, or the
/// number of CPUs this process may use.
pub fn worker_count() -> usize {
    std::env::var("TOKIO_WORKER_THREADS")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|count| *count > 0)
        .or_else(|| std::thread::available_parallelism().ok().map(Into::into))
        .unwrap_or(1)
}

/// How long [`build`] waits for every runtime worker to start. Past this,
/// it returns the runtime anyway: a misnamed thread is cosmetic, and a
/// runtime that doesn't start is not.
const WORKER_START_TIMEOUT: Duration = Duration::from_secs(10);

thread_local! {
    /// Whether this thread has reported its first park as a runtime worker.
    /// Only runtime workers park, and each pool thread belongs to one
    /// runtime, so a thread-local flag is enough.
    static REPORTED_AS_WORKER: Cell<bool> = const { Cell::new(false) };
}

/// A multi-thread runtime with `workers` runtime workers, named
/// [`WORKER_THREAD_NAME`], and blocking-pool threads named
/// [`BLOCKING_THREAD_NAME`]. Returns once every worker is running, so a
/// thread's name matches the work it does.
pub fn build(workers: usize) -> std::io::Result<tokio::runtime::Runtime> {
    let workers = workers.max(1);
    let named = Arc::new(AtomicUsize::new(0));
    let (started, worker_starts) = mpsc::channel::<()>();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .thread_name_fn(move || {
            if named.fetch_add(1, Ordering::Relaxed) < workers {
                WORKER_THREAD_NAME.to_string()
            } else {
                BLOCKING_THREAD_NAME.to_string()
            }
        })
        .on_thread_park(move || {
            if !REPORTED_AS_WORKER.with(|reported| reported.replace(true)) {
                // The receiver is gone once `build` has returned, and then
                // there is nobody left to tell.
                let _ = started.send(());
            }
        })
        .enable_all()
        .build()?;
    let deadline = Instant::now() + WORKER_START_TIMEOUT;
    for _ in 0..workers {
        let left = deadline.saturating_duration_since(Instant::now());
        if worker_starts.recv_timeout(left).is_err() {
            eprintln!(
                "bun: not every tokio worker started within {WORKER_START_TIMEOUT:?}; \
                 thread names may not match their roles"
            );
            break;
        }
    }
    Ok(runtime)
}

/// Bun's runtime: [`build`] with the default [`worker_count`].
pub fn agent_runtime() -> std::io::Result<tokio::runtime::Runtime> {
    build(worker_count())
}

/// How long Bun's exit waits for blocking-pool work that is still running
/// once the agent has stopped (#3017).
pub const SHUTDOWN_PATIENCE: Duration = Duration::from_secs(10);

/// Shut `runtime` down, waiting at most `patience` for its blocking pool.
///
/// Dropping a runtime waits for every `spawn_blocking` closure to return,
/// however long that takes. By then Bun has taken SIGTERM, and tokio keeps
/// its handler installed, so later SIGTERMs only wake a runtime that's gone:
/// one wedged closure (a read that never ends, a stuck disk) kept Bun
/// running with nothing but SIGKILL able to stop it. Returns `true` when
/// work was still running after `patience` and was left behind.
pub fn shut_down(runtime: tokio::runtime::Runtime, patience: Duration) -> bool {
    let started = Instant::now();
    runtime.shutdown_timeout(patience);
    started.elapsed() >= patience
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shutting_down_leaves_a_wedged_blocking_task_behind() {
        let runtime = build(1).unwrap();
        let (release, wedged) = mpsc::channel::<()>();
        runtime.spawn_blocking(move || {
            let _ = wedged.recv();
        });
        let started = Instant::now();
        let left_behind = shut_down(runtime, Duration::from_millis(200));
        let took = started.elapsed();
        drop(release);
        assert!(left_behind);
        assert!(took < Duration::from_secs(5), "waited {took:?}");
    }

    #[test]
    fn shutting_down_an_idle_runtime_returns_at_once() {
        let runtime = build(1).unwrap();
        runtime.block_on(async {
            tokio::task::spawn_blocking(|| ()).await.unwrap();
        });
        assert!(!shut_down(runtime, Duration::from_secs(5)));
    }

    fn thread_name() -> String {
        std::thread::current().name().unwrap_or("").to_string()
    }

    #[test]
    fn tasks_run_on_threads_named_as_workers() {
        let runtime = build(2).unwrap();
        let names = runtime.block_on(async {
            let mut tasks = Vec::new();
            for _ in 0..32 {
                tasks.push(tokio::spawn(async {
                    tokio::task::yield_now().await;
                    thread_name()
                }));
            }
            let mut names = Vec::new();
            for task in tasks {
                names.push(task.await.unwrap());
            }
            names
        });
        assert!(
            names.iter().all(|name| name == WORKER_THREAD_NAME),
            "{names:?}"
        );
    }

    /// The fsync a soak snapshot caught in `retired-commands` ran in a
    /// `spawn_blocking` closure, on a thread named like a worker. Now its
    /// name says it's the blocking pool, even with every worker busy
    /// spawning more of them.
    #[test]
    fn blocking_work_runs_on_threads_named_as_the_blocking_pool() {
        let runtime = build(2).unwrap();
        let names = runtime.block_on(async {
            let mut tasks = Vec::new();
            for _ in 0..8 {
                tasks.push(tokio::spawn(async {
                    tokio::task::spawn_blocking(|| {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                        thread_name()
                    })
                    .await
                    .unwrap()
                }));
            }
            let mut names = Vec::new();
            for task in tasks {
                names.push(task.await.unwrap());
            }
            names
        });
        assert!(
            names.iter().all(|name| name == BLOCKING_THREAD_NAME),
            "{names:?}"
        );
    }

    /// Tokio's runtime workers and its blocking pool share one queue of
    /// threads: a worker is whichever pool thread picks up a worker's start
    /// task, not the thread started for it. So a blocking-pool thread
    /// started early could become a worker, and a thread named as a worker
    /// could be left to run `spawn_blocking` work (#2771). Building many
    /// runtimes catches that race in a fraction of a second.
    #[test]
    fn every_thread_is_named_for_the_role_it_takes() {
        for _ in 0..64 {
            let runtime = build(2).unwrap();
            let roles = runtime.block_on(async {
                let mut tasks = Vec::new();
                for _ in 0..8 {
                    tasks.push(tokio::spawn(async {
                        let worker = thread_name();
                        let blocking = tokio::task::spawn_blocking(|| {
                            std::thread::sleep(std::time::Duration::from_millis(1));
                            thread_name()
                        })
                        .await
                        .unwrap();
                        (worker, blocking)
                    }));
                }
                let mut roles = Vec::new();
                for task in tasks {
                    roles.push(task.await.unwrap());
                }
                roles
            });
            assert!(
                roles
                    .iter()
                    .all(|(worker, blocking)| worker == WORKER_THREAD_NAME
                        && blocking == BLOCKING_THREAD_NAME),
                "{roles:?}"
            );
        }
    }

    #[test]
    fn there_is_always_at_least_one_worker() {
        assert!(worker_count() >= 1);
        let runtime = build(0).unwrap();
        let name = runtime.block_on(async { tokio::spawn(async { thread_name() }).await });
        assert_eq!(name.unwrap(), WORKER_THREAD_NAME);
    }
}
