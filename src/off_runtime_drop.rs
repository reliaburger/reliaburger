//! Values whose drop must not run on a tokio worker (#2565).
//!
//! Closing a file is a system call, and usually a cheap one. It isn't cheap
//! when it's the last close of a file someone has already unlinked: the
//! kernel then frees the inode there and then, and on ext4 that waits for
//! the journal. Under a busy disk that can take a second. A
//! `tokio::fs::File` runs its reads and writes on the blocking pool, but
//! not its close: dropped while idle, it closes on whatever thread drops
//! it, which in async code is a runtime worker. If that worker was the one
//! driving tokio's timers, every `timeout` in the process fires late, the
//! agent loop's turn deadline included. That is how 0.3.4's jobs final got
//! a 1,073 ms turn against a 500 ms deadline.
//!
//! [`DropOffRuntime`] wraps such a value and, when it's dropped inside a
//! runtime, hands it to the blocking pool to be dropped there instead,
//! the way `ScopedDir` hands off its `remove_dir_all` (#1871). The opening
//! helpers ([`open`], [`create`], [`open_with`], [`from_std`]) are what
//! async code uses instead of `tokio::fs::File::open` and friends; the
//! blocking-call rule flags those (`src/blocking_rule.rs`). A Unix socket
//! listener holds an inode the same way, so [`bind_unix_listener`] wraps
//! its listener too (#2924).

use std::io;
use std::mem::ManuallyDrop;
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncSeek, AsyncWrite, ReadBuf};

/// A value dropped on the blocking pool when it's dropped inside a tokio
/// runtime, and in place outside one, where there is no worker to stall.
/// It derefs to the value, and reads, writes and seeks through it when the
/// value does.
#[derive(Debug)]
pub struct DropOffRuntime<T: Send + 'static> {
    // `ManuallyDrop` so that `Drop` can move the value out of `&mut self`
    // and into the blocking pool's closure.
    value: ManuallyDrop<T>,
}

impl<T: Send + 'static> DropOffRuntime<T> {
    /// Wrap `value`.
    pub fn new(value: T) -> Self {
        Self {
            value: ManuallyDrop::new(value),
        }
    }

    /// Take the value back, for a caller already off the runtime (inside
    /// `spawn_blocking`, say) that drops it there itself.
    pub fn into_inner(self) -> T {
        let mut this = ManuallyDrop::new(self);
        // SAFETY: `this` is never dropped, so this is the only take.
        unsafe { ManuallyDrop::take(&mut this.value) }
    }

    /// Drop the value on the blocking pool and wait until it's gone. A plain
    /// drop is detached, so its effects (a temporary file unlinked, its
    /// space freed) land some time later; a caller that relies on those
    /// effects next waits for them here instead (#2600).
    pub async fn drop_and_wait(self) {
        // Wrapped so that `self`'s own `Drop` never runs and can't take the
        // value a second time.
        let mut this = ManuallyDrop::new(self);
        // SAFETY: `this` is never dropped, so this is the only take.
        let value = unsafe { ManuallyDrop::take(&mut this.value) };
        if tokio::runtime::Handle::try_current().is_err() {
            drop(value);
            return;
        }
        // A panicking drop is the value's own bug; the value is gone either
        // way, so the caller has nothing to do with the error.
        let _ = tokio::task::spawn_blocking(move || drop(value)).await;
    }
}

impl<T: Send + 'static> Drop for DropOffRuntime<T> {
    fn drop(&mut self) {
        // SAFETY: `drop` runs once, and nothing reads `self.value` after
        // this; it is the only place the value is taken out.
        let value = unsafe { ManuallyDrop::take(&mut self.value) };
        match tokio::runtime::Handle::try_current() {
            // The task is detached: nothing waits for a close, and a
            // runtime shutting down still runs blocking tasks it has queued.
            Ok(runtime) => {
                runtime.spawn_blocking(move || drop(value));
            }
            Err(_) => drop(value),
        }
    }
}

impl<T: Send + 'static> Deref for DropOffRuntime<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.value
    }
}

impl<T: Send + 'static> DerefMut for DropOffRuntime<T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.value
    }
}

// The I/O traits pass straight through. `T: Unpin` (a `tokio::fs::File`
// is) means pinning the wrapper pins nothing that cares, so the inner value
// can be re-pinned with `Pin::new` on each call.
impl<T: AsyncRead + Unpin + Send + 'static> AsyncRead for DropOffRuntime<T> {
    fn poll_read(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.get_mut().value).poll_read(context, buffer)
    }
}

impl<T: AsyncWrite + Unpin + Send + 'static> AsyncWrite for DropOffRuntime<T> {
    fn poll_write(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut *self.get_mut().value).poll_write(context, buffer)
    }

    fn poll_flush(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.get_mut().value).poll_flush(context)
    }

    fn poll_shutdown(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.get_mut().value).poll_shutdown(context)
    }
}

impl<T: AsyncSeek + Unpin + Send + 'static> AsyncSeek for DropOffRuntime<T> {
    fn start_seek(self: Pin<&mut Self>, position: io::SeekFrom) -> io::Result<()> {
        Pin::new(&mut *self.get_mut().value).start_seek(position)
    }

    fn poll_complete(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<u64>> {
        Pin::new(&mut *self.get_mut().value).poll_complete(context)
    }
}

/// A file opened for async I/O whose close runs on the blocking pool.
pub type OffRuntimeFile = DropOffRuntime<tokio::fs::File>;

/// `tokio::fs::File::open`, closed off the runtime.
pub async fn open(path: impl AsRef<Path>) -> io::Result<OffRuntimeFile> {
    // BLOCKING-OK: wrapped at once, so the close runs on the blocking pool
    let file = tokio::fs::File::open(path).await?;
    Ok(DropOffRuntime::new(file))
}

/// `tokio::fs::File::create`, closed off the runtime.
pub async fn create(path: impl AsRef<Path>) -> io::Result<OffRuntimeFile> {
    // BLOCKING-OK: wrapped at once, so the close runs on the blocking pool
    let file = tokio::fs::File::create(path).await?;
    Ok(DropOffRuntime::new(file))
}

/// `options.open(path)`, closed off the runtime.
pub async fn open_with(
    options: &tokio::fs::OpenOptions,
    path: impl AsRef<Path>,
) -> io::Result<OffRuntimeFile> {
    let file = options.open(path).await?;
    Ok(DropOffRuntime::new(file))
}

/// `tokio::fs::File::from_std`, closed off the runtime.
pub fn from_std(file: std::fs::File) -> OffRuntimeFile {
    // BLOCKING-OK: wrapped at once, so the close runs on the blocking pool
    DropOffRuntime::new(tokio::fs::File::from_std(file))
}

/// A Unix socket listener whose close runs on the blocking pool.
pub type OffRuntimeUnixListener = DropOffRuntime<tokio::net::UnixListener>;

/// Listen on a new Unix socket at `path`. Binding creates the socket's
/// inode, and on a journalling filesystem busy with another fsync that can
/// wait for the journal commit, so it runs on the blocking pool (#1707).
/// Closing it can wait on the journal too: a listener keeps its path's
/// inode alive, so once the path is unlinked its close frees the inode
/// (#2924). So the listener closes on the blocking pool as well.
pub async fn bind_unix_listener(path: PathBuf) -> io::Result<OffRuntimeUnixListener> {
    let listener = tokio::task::spawn_blocking(move || {
        let listener = std::os::unix::net::UnixListener::bind(&path)?;
        listener.set_nonblocking(true)?;
        Ok::<_, io::Error>(listener)
    })
    .await
    .map_err(io::Error::other)??;
    // BLOCKING-OK: wrapped at once, so the close runs on the blocking pool
    Ok(DropOffRuntime::new(tokio::net::UnixListener::from_std(
        listener,
    )?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

    /// Reports the thread that drops it, after holding that thread for
    /// `stall`, the way a close waiting on the ext4 journal does.
    struct SlowClose {
        stall: Duration,
        dropped_on: std::sync::mpsc::Sender<std::thread::ThreadId>,
    }

    impl Drop for SlowClose {
        fn drop(&mut self) {
            std::thread::sleep(self.stall);
            let _ = self.dropped_on.send(std::thread::current().id());
        }
    }

    #[test]
    fn dropped_in_async_code_it_is_dropped_off_the_worker() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .build()
            .unwrap();
        let (sender, dropped_on) = std::sync::mpsc::channel();
        let worker = runtime.block_on(async {
            tokio::spawn(async move {
                drop(DropOffRuntime::new(SlowClose {
                    stall: Duration::ZERO,
                    dropped_on: sender,
                }));
                std::thread::current().id()
            })
            .await
            .unwrap()
        });
        let thread = dropped_on.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_ne!(thread, worker);
    }

    /// The 0.3.4 slow turn in miniature: a close that waits 5 s must not
    /// hold the only runtime thread, so a 20 ms timer on it still fires
    /// while the close is under way. Dropped in place, the timer fired
    /// after the whole close.
    ///
    /// The test checks that order, not the timer's lateness: a 400 ms bound
    /// against a 600 ms close left a busy host 200 ms (#2955).
    #[tokio::test]
    async fn a_slow_close_does_not_hold_the_runtime_thread() {
        let (sender, dropped_on) = std::sync::mpsc::channel();
        let timer = tokio::spawn(async {
            tokio::time::sleep(Duration::from_millis(20)).await;
        });
        tokio::task::yield_now().await;
        drop(DropOffRuntime::new(SlowClose {
            stall: Duration::from_secs(5),
            dropped_on: sender,
        }));
        timer.await.unwrap();
        assert!(
            matches!(
                dropped_on.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ),
            "the 20 ms timer fired only after the 5 s close had finished"
        );
        let thread = tokio::task::spawn_blocking(move || dropped_on.recv().unwrap())
            .await
            .unwrap();
        assert_ne!(thread, std::thread::current().id());
    }

    /// `drop_and_wait` returns only once the value is gone, and the drop
    /// ran on the blocking pool. The drop holds its thread for 50 ms, so a
    /// detached hand-off would return long before it finished.
    #[tokio::test]
    async fn drop_and_wait_returns_after_the_value_is_dropped_off_the_worker() {
        let (sender, dropped_on) = std::sync::mpsc::channel();
        DropOffRuntime::new(SlowClose {
            stall: Duration::from_millis(50),
            dropped_on: sender,
        })
        .drop_and_wait()
        .await;
        let thread = dropped_on.try_recv().unwrap();
        assert_ne!(thread, std::thread::current().id());
    }

    /// #1707: binding a control socket creates an inode, which can wait
    /// for the journal, so it must not run on a runtime worker.
    #[test]
    fn a_unix_listener_is_bound_off_the_runtime() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("control");
        crate::off_runtime::assert_runs_on_blocking_pool(bind_unix_listener(path.clone())).unwrap();
        assert!(path.exists(), "the socket was not bound");
    }

    /// Whether `descriptor` is an open file descriptor in this process.
    fn descriptor_is_open(descriptor: std::os::fd::RawFd) -> bool {
        // SAFETY: `F_GETFD` only reads the descriptor's flags; on a closed
        // descriptor it fails with `EBADF` and touches nothing.
        unsafe { libc::fcntl(descriptor, libc::F_GETFD) != -1 }
    }

    /// #2924: a listening Unix socket keeps its path's inode alive, so
    /// closing one whose path was unlinked frees the inode, and on ext4
    /// under journal load that waited 826 ms on a runtime worker in the
    /// 0.3.6 gate. Dropped in async code, the listener must close on the
    /// blocking pool. The pool's only thread is held here, so a listener
    /// closed off the runtime is still open when the drop returns, and one
    /// closed in place is already gone.
    #[test]
    fn a_unix_listener_dropped_in_async_code_is_closed_off_the_worker() {
        use std::os::fd::AsRawFd;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("control");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let listener = bind_unix_listener(path.clone()).await.unwrap();
            std::fs::remove_file(&path).unwrap();
            let descriptor = listener.as_raw_fd();
            let (holding_tx, holding_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let occupant = tokio::task::spawn_blocking(move || {
                holding_tx.send(()).unwrap();
                // Returns when the test sends, or drops the sender on a panic.
                let _ = release_rx.recv();
            });
            holding_rx.await.unwrap();

            drop(listener);
            assert!(
                descriptor_is_open(descriptor),
                "the listener was closed on the runtime thread"
            );

            release_tx.send(()).unwrap();
            occupant.await.unwrap();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            while descriptor_is_open(descriptor) {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "the listener was never closed"
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
    }

    #[test]
    fn dropped_outside_a_runtime_it_is_dropped_in_place() {
        let (sender, dropped_on) = std::sync::mpsc::channel();
        drop(DropOffRuntime::new(SlowClose {
            stall: Duration::ZERO,
            dropped_on: sender,
        }));
        assert_eq!(dropped_on.try_recv().unwrap(), std::thread::current().id());
    }

    #[tokio::test]
    async fn a_wrapped_file_reads_writes_and_seeks_like_the_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("x");
        let mut file = create(&path).await.unwrap();
        file.write_all(b"hello, world").await.unwrap();
        file.flush().await.unwrap();
        drop(file);
        let mut file = open(&path).await.unwrap();
        file.seek(io::SeekFrom::Start(7)).await.unwrap();
        let mut text = String::new();
        file.read_to_string(&mut text).await.unwrap();
        assert_eq!(text, "world");
        assert_eq!(file.metadata().await.unwrap().len(), 12);
    }
}
