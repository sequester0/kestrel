//! Bridge between GPUI's executors and the application's Tokio runtime.
//!
//! All network and filesystem work runs on a Tokio runtime owned by [`TokioRuntime`]. The UI
//! receives results through GPUI [`Task`]s, so it never blocks the main thread and never touches
//! a Tokio `JoinHandle` directly.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::{App, Global, Task};
use kestrel_core::{CoreError, CoreResult};
use tokio::runtime::{Builder, Handle, Runtime};

/// Application-wide multi-threaded Tokio runtime.
pub struct TokioRuntime {
    rt: Arc<Runtime>,
}

impl Global for TokioRuntime {}

impl TokioRuntime {
    /// Creates a multi-threaded runtime with at most four worker threads.
    pub fn new() -> std::io::Result<Self> {
        let worker_threads = std::thread::available_parallelism()
            .map(|parallelism| parallelism.get())
            .unwrap_or(1)
            .clamp(1, 4);

        let rt = Builder::new_multi_thread()
            .worker_threads(worker_threads)
            .thread_name("kestrel-io")
            .enable_all()
            .build()?;

        Ok(Self { rt: Arc::new(rt) })
    }

    /// A handle that can spawn work onto the runtime.
    pub fn handle(&self) -> Handle {
        self.rt.handle().clone()
    }

    /// The global runtime installed by the application entry point.
    pub fn global(cx: &App) -> &Self {
        cx.global::<Self>()
    }

    /// Shuts the runtime down without dropping it on the UI (or any async) thread.
    ///
    /// Dropping a Tokio runtime waits for its worker threads, so it happens on a short-lived
    /// helper thread. When other handles still reference the runtime it is simply released.
    pub fn shutdown(self) {
        let Self { rt } = self;
        let Ok(runtime) = Arc::try_unwrap(rt) else {
            return;
        };

        let _ = std::thread::spawn(move || {
            runtime.shutdown_timeout(Duration::from_secs(1));
        })
        .join();
    }
}

fn detached_error() -> CoreError {
    CoreError::Internal("I/O worker stopped before returning a result".to_string())
}

/// Runs an async I/O future on the Tokio runtime and resolves it on GPUI's background executor.
///
/// When the runtime is already gone (for example after the app began quitting), the returned task
/// resolves with [`CoreError::Cancelled`] instead of panicking.
pub fn spawn_io<T, F>(cx: &App, future: F) -> Task<CoreResult<T>>
where
    T: Send + 'static,
    F: Future<Output = CoreResult<T>> + Send + 'static,
{
    let Some(runtime) = cx.try_global::<TokioRuntime>() else {
        return Task::ready(Err(CoreError::Cancelled));
    };
    let handle = runtime.handle();
    let (sender, receiver) = tokio::sync::oneshot::channel();

    // The join handle is intentionally dropped: the oneshot below is the only completion
    // signal the UI needs, and a panicking task turns into a localized error.
    handle.spawn(async move {
        let _ = sender.send(future.await);
    });

    cx.background_executor()
        .spawn(async move { receiver.await.unwrap_or_else(|_| Err(detached_error())) })
}

/// Cancel a read when its owning panel drops the task. Writes and disconnects
/// use spawn_io so they finish even when the caller drops the completion signal.
pub fn spawn_read<T, F>(cx: &App, future: F) -> Task<CoreResult<T>>
where
    T: Send + 'static,
    F: Future<Output = CoreResult<T>> + Send + 'static,
{
    let Some(runtime) = cx.try_global::<TokioRuntime>() else {
        return Task::ready(Err(CoreError::Cancelled));
    };
    let task = runtime.handle().spawn(future);
    let abort = AbortOnDrop(task.abort_handle());
    cx.background_executor().spawn(async move {
        let _abort = abort;
        task.await.unwrap_or_else(|_| Err(detached_error()))
    })
}

struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Runs a blocking operation on Tokio's blocking pool and resolves it on GPUI's background
/// executor.
///
/// When the runtime is already gone, the returned task resolves with [`CoreError::Cancelled`]
/// instead of panicking.
pub fn spawn_blocking_io<T, F>(cx: &App, operation: F) -> Task<CoreResult<T>>
where
    T: Send + 'static,
    F: FnOnce() -> CoreResult<T> + Send + 'static,
{
    let Some(runtime) = cx.try_global::<TokioRuntime>() else {
        return Task::ready(Err(CoreError::Cancelled));
    };
    let handle = runtime.handle();
    let (sender, receiver) = tokio::sync::oneshot::channel();

    // Dropping the join handle does not cancel a blocking task, so the operation always runs to
    // completion and reports through the channel.
    handle.spawn_blocking(move || {
        let _ = sender.send(operation());
    });

    cx.background_executor()
        .spawn(async move { receiver.await.unwrap_or_else(|_| Err(detached_error())) })
}
