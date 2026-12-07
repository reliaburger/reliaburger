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
//! thread it starts, and it starts the runtime workers first, all of them,
//! while the runtime is being built, before any task could reach the
//! blocking pool. The first [`worker_count`] names are the workers'; every
//! later one is a blocking-pool thread's. The one exception is
//! `block_in_place`, which hands its worker's queue to a fresh thread from
//! the pool; Bun's code doesn't call it.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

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

/// A multi-thread runtime builder with `workers` runtime workers, named
/// [`WORKER_THREAD_NAME`], and blocking-pool threads named
/// [`BLOCKING_THREAD_NAME`].
pub fn builder(workers: usize) -> tokio::runtime::Builder {
    let workers = workers.max(1);
    let started = Arc::new(AtomicUsize::new(0));
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder
        .worker_threads(workers)
        .thread_name_fn(move || {
            if started.fetch_add(1, Ordering::Relaxed) < workers {
                WORKER_THREAD_NAME.to_string()
            } else {
                BLOCKING_THREAD_NAME.to_string()
            }
        })
        .enable_all();
    builder
}

/// Bun's runtime: [`builder`] with the default [`worker_count`].
pub fn agent_runtime() -> std::io::Result<tokio::runtime::Runtime> {
    builder(worker_count()).build()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn thread_name() -> String {
        std::thread::current().name().unwrap_or("").to_string()
    }

    #[test]
    fn tasks_run_on_threads_named_as_workers() {
        let runtime = builder(2).build().unwrap();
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
        let runtime = builder(2).build().unwrap();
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

    #[test]
    fn there_is_always_at_least_one_worker() {
        assert!(worker_count() >= 1);
        let runtime = builder(0).build().unwrap();
        let name = runtime.block_on(async { tokio::spawn(async { thread_name() }).await });
        assert_eq!(name.unwrap(), WORKER_THREAD_NAME);
    }
}
