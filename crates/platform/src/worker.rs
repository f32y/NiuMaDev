//! Cross-platform background worker pool backed by persistent per-slot state `S`.
//!
//! - On Windows and macOS, persistent states stay warm in memory and drain on demand onto the
//!   OS-managed process thread pool (`OsThreadPool::process_default()`: Windows default `TP_POOL`
//!   or macOS labeled GCD concurrent queues), leaving zero idle OS threads when no work is queued.
//! - On other platforms (e.g. Linux), each slot runs on a dedicated named OS thread parked on a
//!   [`Condvar`] until woken.
//!
//! Callers implement [`WorkerHandler`] once with zero platform conditionals.

#[cfg(any(target_os = "windows", target_os = "macos"))]
use std::ffi::c_void;
#[cfg(any(target_os = "windows", target_os = "macos"))]
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
use std::thread::{self, JoinHandle};
use std::time::Duration;
use std::{io, mem};

use parking_lot::{Condvar, Mutex};
use tokio::sync::oneshot;
#[cfg(any(target_os = "windows", target_os = "macos"))]
use tracing::error;

#[cfg(any(target_os = "windows", target_os = "macos"))]
use crate::thread_pool::{OsThreadPool, RawPoolTask, ThreadPoolPriority};

/// Configuration for a [`WorkerPool`].
#[derive(Clone, Copy, Debug)]
pub struct WorkerPoolConfig {
    /// Base thread name on platforms using dedicated OS threads (suffixed with `-0`, `-1`, ...
    /// when `slots > 1`).
    pub thread_name: &'static str,
    /// Marks Windows thread pool callbacks with `LongFunction` (`RunsLong`) for blocking I/O work.
    pub runs_long: bool,
    /// Immediately schedules one drain cycle on creation (for example to perform deferred startup
    /// initialization of `State` off the caller thread).
    pub kick_on_start: bool,
}

/// Decision returned by [`WorkerHandler::poll_work`] after inspecting the shared queue.
pub enum PollWork<T> {
    /// Execute `T` outside the queue lock with exclusive access to a persistent state `S`.
    Item(T),
    /// Queue has no work right now; yield back to the OS thread pool (Windows/macOS) or park on
    /// the condvar.
    Idle,
    /// Shutdown has completed draining; run [`WorkerHandler::on_shutdown`] and retire this slot.
    Shutdown,
}

/// Per-slot stateful background handler executed by [`WorkerPool`].
pub trait WorkerHandler: Send + Sync + 'static {
    /// Persistent per-slot state (for example a `SqliteConn` or `BufWriter<File>`).
    type State: Send + 'static;

    /// Shared queue inspected under [`WorkerPool`]'s internal mutex.
    type Queue: Send + 'static;

    /// Unit of work popped from `Queue` and executed outside the lock.
    type Work: Send + 'static;

    /// Inspects `queue` under lock and returns the next work item, `Idle`, or `Shutdown`.
    fn poll_work(&self, queue: &mut Self::Queue) -> PollWork<Self::Work>;

    /// Inspects `queue` under lock with read-only access to the worker slot's persistent `state`.
    /// Defaults to [`Self::poll_work`].
    fn poll_work_for_slot(
        &self,
        _state: &Self::State,
        queue: &mut Self::Queue,
    ) -> PollWork<Self::Work> {
        self.poll_work(queue)
    }

    /// Executes `work` outside the queue lock with exclusive access to `state`.
    fn execute(&self, state: &mut Self::State, work: Self::Work);

    /// Finalization hook invoked once per slot when shutting down, before `state` is dropped.
    ///
    /// Note: called outside the queue lock; `queue_lock` is passed so handlers can drain any
    /// final items or mark the queue closed under lock if needed.
    fn on_shutdown(&self, _state: &mut Self::State, _queue: &Mutex<Self::Queue>) {}
}

/// Tracks active worker tasks/threads so [`WorkerPool::shutdown_async`] can await full exit
/// without blocking a Tokio runtime worker.
#[derive(Default)]
struct ExitTracker {
    remaining: AtomicUsize,
    waiters: Mutex<Vec<oneshot::Sender<()>>>,
}

impl ExitTracker {
    fn acquire(self: &Arc<Self>) -> ExitGuard {
        self.remaining.fetch_add(1, Ordering::AcqRel);
        ExitGuard {
            tracker: Arc::clone(self),
        }
    }

    async fn wait_all(&self) {
        let rx = {
            let mut waiters = self.waiters.lock();

            if self.remaining.load(Ordering::Acquire) == 0 {
                return;
            }

            let (tx, rx) = oneshot::channel();
            waiters.push(tx);

            rx
        };

        let _ = rx.await;
    }
}

struct ExitGuard {
    tracker: Arc<ExitTracker>,
}

impl Drop for ExitGuard {
    fn drop(&mut self) {
        if self.tracker.remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
            let waiters = mem::take(&mut *self.tracker.waiters.lock());

            for tx in waiters {
                let _ = tx.send(());
            }
        }
    }
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
struct PoolSlots<S> {
    idle: Vec<S>,
    active: usize,
    shutting_down: bool,
}

struct WorkerPoolInner<H: WorkerHandler> {
    handler: H,
    queue: Mutex<H::Queue>,
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    slots: Mutex<PoolSlots<H::State>>,
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    runs_long: bool,
    condvar: Condvar,
    exit_tracker: Arc<ExitTracker>,
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    threads: Mutex<Vec<JoinHandle<()>>>,
}

/// Cross-platform background worker pool owning persistent per-slot states `H::State`.
pub struct WorkerPool<H: WorkerHandler> {
    inner: Arc<WorkerPoolInner<H>>,
}

impl<H: WorkerHandler> Clone for WorkerPool<H> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<H: WorkerHandler> WorkerPool<H> {
    /// Creates a new worker pool managing `states`.
    ///
    /// On Windows and macOS this does not spawn OS threads (unless `config.kick_on_start` submits
    /// one initial task to the OS-managed process thread pool). On other platforms this spawns
    /// `states.len()` named OS threads.
    pub fn new(
        handler: H,
        queue: H::Queue,
        states: Vec<H::State>,
        config: WorkerPoolConfig,
    ) -> io::Result<Self> {
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        {
            let inner = Arc::new(WorkerPoolInner {
                handler,
                queue: Mutex::new(queue),
                slots: Mutex::new(PoolSlots {
                    idle: states,
                    active: 0,
                    shutting_down: false,
                }),
                runs_long: config.runs_long,
                condvar: Condvar::new(),
                exit_tracker: Arc::new(ExitTracker::default()),
            });

            let pool = Self { inner };

            if config.kick_on_start {
                pool.wake_one();
            }

            Ok(pool)
        }

        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            let _ = config.runs_long;
            let _ = config.kick_on_start;
            let slot_count = states.len();
            let exit_tracker = Arc::new(ExitTracker::default());

            let inner = Arc::new(WorkerPoolInner {
                handler,
                queue: Mutex::new(queue),
                condvar: Condvar::new(),
                exit_tracker: Arc::clone(&exit_tracker),
                threads: Mutex::new(Vec::with_capacity(slot_count)),
            });

            let mut threads = Vec::with_capacity(slot_count);

            for (index, state) in states.into_iter().enumerate() {
                let worker_inner = Arc::clone(&inner);
                let exit_guard = exit_tracker.acquire();

                let name = if slot_count == 1 {
                    config.thread_name.to_string()
                } else {
                    format!("{}-{index}", config.thread_name)
                };

                let handle = thread::Builder::new().name(name).spawn(move || {
                    let _exit_guard = exit_guard;
                    run_dedicated_thread(state, &worker_inner);
                })?;

                threads.push(handle);
            }

            *inner.threads.lock() = threads;

            Ok(Self { inner })
        }
    }

    /// Returns a reference to the handler instance.
    pub fn handler(&self) -> &H {
        &self.inner.handler
    }

    /// Mutates the shared queue under lock and optionally wakes one worker when `wake` is `true`.
    pub fn update_queue<R>(&self, f: impl FnOnce(&mut H::Queue) -> (R, bool)) -> R {
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        {
            let (result, state_to_run) = {
                let mut queue = self.inner.queue.lock();
                let (result, wake) = f(&mut queue);

                let state_to_run = if wake {
                    let mut slots = self.inner.slots.lock();

                    if !slots.shutting_down
                        && let Some(state) = slots.idle.pop()
                    {
                        slots.active += 1;
                        Some(state)
                    } else {
                        None
                    }
                } else {
                    None
                };

                (result, state_to_run)
            };

            if let Some(state) = state_to_run {
                schedule_pool_drain(state, &self.inner);
            }

            result
        }

        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            let (result, wake) = {
                let mut queue = self.inner.queue.lock();
                f(&mut queue)
            };

            if wake {
                self.inner.condvar.notify_one();
            }

            result
        }
    }

    /// Wakes one idle worker without mutating the queue.
    pub fn wake_one(&self) {
        self.update_queue(|_| ((), true));
    }

    /// Mutates the shared queue under lock and optionally wakes every idle worker slot when
    /// `wake_all` is `true`.
    pub fn update_queue_wake_all<R>(&self, f: impl FnOnce(&mut H::Queue) -> (R, bool)) -> R {
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        {
            let (result, states_to_run) = {
                let mut queue = self.inner.queue.lock();
                let (result, wake_all) = f(&mut queue);

                let states_to_run = if wake_all {
                    let mut slots = self.inner.slots.lock();

                    if !slots.shutting_down && !slots.idle.is_empty() {
                        let states = mem::take(&mut slots.idle);
                        slots.active += states.len();
                        states
                    } else {
                        Vec::new()
                    }
                } else {
                    Vec::new()
                };

                (result, states_to_run)
            };

            for state in states_to_run {
                schedule_pool_drain(state, &self.inner);
            }

            result
        }

        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            let (result, wake_all) = {
                let mut queue = self.inner.queue.lock();
                f(&mut queue)
            };

            if wake_all {
                self.inner.condvar.notify_all();
            }

            result
        }
    }

    /// Marks the pool for shutdown, runs `mark_shutdown` on the queue under lock, wakes or
    /// schedules workers to drain and run `on_shutdown`, and awaits all workers asynchronously.
    ///
    /// When `run_on_shutdown_for_idle` is `true`, idle states on Windows/macOS are dispatched to
    /// the OS thread pool so `on_shutdown` runs off the caller's thread (e.g. SQLite WAL
    /// checkpoint); when `false`, idle states are dropped immediately.
    pub async fn shutdown_async(
        &self,
        run_on_shutdown_for_idle: bool,
        mark_shutdown: impl FnOnce(&mut H::Queue),
    ) {
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        {
            let idle_states = {
                let mut queue = self.inner.queue.lock();
                mark_shutdown(&mut queue);
                let mut slots = self.inner.slots.lock();
                slots.shutting_down = true;
                let idle = mem::take(&mut slots.idle);

                if run_on_shutdown_for_idle {
                    slots.active += idle.len();
                }

                idle
            };

            if run_on_shutdown_for_idle {
                for state in idle_states {
                    schedule_pool_drain(state, &self.inner);
                }
            } else {
                drop(idle_states);
            }

            self.inner.exit_tracker.wait_all().await;
        }

        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            let _ = run_on_shutdown_for_idle;

            {
                let mut queue = self.inner.queue.lock();
                mark_shutdown(&mut queue);
                self.inner.condvar.notify_all();
            }

            self.inner.exit_tracker.wait_all().await;
            self.inner.threads.lock().clear();
        }
    }

    /// Synchronously shuts down the pool (suitable for `Drop`), waiting up to `timeout` for
    /// active workers before draining any remaining idle states inline on the calling thread.
    pub fn shutdown_blocking(
        &self,
        run_on_shutdown_for_idle: bool,
        timeout: Option<Duration>,
        mark_shutdown: impl FnOnce(&mut H::Queue),
    ) {
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        {
            let idle_states = {
                let mut queue = self.inner.queue.lock();
                mark_shutdown(&mut queue);
                let mut slots = self.inner.slots.lock();
                slots.shutting_down = true;
                mem::take(&mut slots.idle)
            };

            {
                let mut slots = self.inner.slots.lock();

                while slots.active > 0 {
                    if let Some(limit) = timeout {
                        if self.inner.condvar.wait_for(&mut slots, limit).timed_out() {
                            break;
                        }
                    } else {
                        self.inner.condvar.wait(&mut slots);
                    }
                }
            }

            if run_on_shutdown_for_idle {
                for mut state in idle_states {
                    drain_until_shutdown_inline(&mut state, &self.inner);
                    drop(state);
                }
            } else {
                drop(idle_states);
            }
        }

        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            let _ = (run_on_shutdown_for_idle, timeout);

            {
                let mut queue = self.inner.queue.lock();
                mark_shutdown(&mut queue);
                self.inner.condvar.notify_all();
            }

            let handles = mem::take(&mut *self.inner.threads.lock());

            for handle in handles {
                let _ = handle.join();
            }
        }
    }
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
struct OsPoolDrainTask<H: WorkerHandler> {
    state: H::State,
    inner: Arc<WorkerPoolInner<H>>,
    _exit_guard: ExitGuard,
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
impl<H: WorkerHandler> RawPoolTask for OsPoolDrainTask<H> {
    fn into_raw_ptr(self) -> NonNull<c_void> {
        let raw = Box::into_raw(Box::new(self)).cast::<c_void>();
        // SAFETY: `Box::into_raw` always yields a non-null pointer.
        unsafe { NonNull::new_unchecked(raw) }
    }

    unsafe fn from_raw_ptr(ptr: NonNull<c_void>) -> Self {
        // SAFETY: `ptr` originated from `into_raw_ptr`.
        *unsafe { Box::from_raw(ptr.as_ptr().cast::<Self>()) }
    }

    fn run(self) {
        let Self {
            state,
            inner,
            _exit_guard,
        } = self;
        run_pool_drain(state, &inner);
    }
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn schedule_pool_drain<H: WorkerHandler>(state: H::State, inner: &Arc<WorkerPoolInner<H>>) {
    let task = OsPoolDrainTask {
        state,
        inner: Arc::clone(inner),
        _exit_guard: inner.exit_tracker.acquire(),
    };

    if let Err((err, task)) =
        OsThreadPool::process_default().submit_raw(ThreadPoolPriority::Low, inner.runs_long, task)
    {
        error!(%err, "failed to submit worker drain to OS default thread pool");

        let OsPoolDrainTask {
            state,
            inner,
            _exit_guard,
        } = task;

        let to_drop = {
            let mut slots = inner.slots.lock();

            let drop_state = if slots.shutting_down {
                Some(state)
            } else {
                slots.idle.push(state);
                None
            };

            slots.active = slots.active.saturating_sub(1);

            if slots.active == 0 {
                inner.condvar.notify_all();
            }

            drop_state
        };

        drop(to_drop);
    }
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn run_pool_drain<H: WorkerHandler>(state: H::State, inner: &WorkerPoolInner<H>) {
    struct SlotGuard<'a, H: WorkerHandler> {
        inner: &'a WorkerPoolInner<H>,
        state: Option<H::State>,
        completed: bool,
    }

    impl<H: WorkerHandler> Drop for SlotGuard<'_, H> {
        fn drop(&mut self) {
            if self.completed {
                return;
            }

            let state = self.state.take();

            let to_drop = {
                let mut slots = self.inner.slots.lock();

                let drop_state = if slots.shutting_down {
                    state
                } else {
                    if let Some(s) = state {
                        slots.idle.push(s);
                    }
                    None
                };

                slots.active = slots.active.saturating_sub(1);

                if slots.active == 0 {
                    self.inner.condvar.notify_all();
                }

                drop_state
            };

            drop(to_drop);
        }
    }

    let mut guard = SlotGuard {
        inner,
        state: Some(state),
        completed: false,
    };

    loop {
        // Lock ordering: always acquire `queue` before `slots` (matching `update_queue` and
        // `shutdown_*`) so checking emptiness and returning `state` to `slots.idle` is atomic.
        let next_work = {
            let mut queue = inner.queue.lock();

            let poll = match guard.state.as_ref() {
                Some(state) => inner.handler.poll_work_for_slot(state, &mut queue),
                None => PollWork::Shutdown,
            };

            match poll {
                PollWork::Item(work) => Some(work),
                PollWork::Idle => {
                    let mut slots = inner.slots.lock();
                    let returned = guard.state.take();

                    let to_drop = if slots.shutting_down {
                        returned
                    } else {
                        if let Some(s) = returned {
                            slots.idle.push(s);
                        }
                        None
                    };

                    slots.active = slots.active.saturating_sub(1);
                    guard.completed = true;

                    if slots.active == 0 {
                        inner.condvar.notify_all();
                    }

                    drop(slots);
                    drop(queue);
                    drop(to_drop);

                    return;
                }
                PollWork::Shutdown => None,
            }
        };

        let Some(work) = next_work else {
            if let Some(mut state) = guard.state.take() {
                inner.handler.on_shutdown(&mut state, &inner.queue);
                drop(state);
            }

            let mut slots = inner.slots.lock();
            slots.active = slots.active.saturating_sub(1);
            guard.completed = true;

            if slots.active == 0 {
                inner.condvar.notify_all();
            }

            return;
        };

        if let Some(state) = guard.state.as_mut() {
            inner.handler.execute(state, work);
        }
    }
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn drain_until_shutdown_inline<H: WorkerHandler>(state: &mut H::State, inner: &WorkerPoolInner<H>) {
    loop {
        let next = {
            let mut queue = inner.queue.lock();
            inner.handler.poll_work_for_slot(state, &mut queue)
        };

        match next {
            PollWork::Item(work) => inner.handler.execute(state, work),
            PollWork::Idle | PollWork::Shutdown => break,
        }
    }

    inner.handler.on_shutdown(state, &inner.queue);
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn run_dedicated_thread<H: WorkerHandler>(mut state: H::State, inner: &WorkerPoolInner<H>) {
    loop {
        let next_work = {
            let mut queue = inner.queue.lock();

            loop {
                match inner.handler.poll_work_for_slot(&state, &mut queue) {
                    PollWork::Item(work) => break Some(work),
                    PollWork::Shutdown => break None,
                    PollWork::Idle => inner.condvar.wait(&mut queue),
                }
            }
        };

        match next_work {
            Some(work) => inner.handler.execute(&mut state, work),
            None => {
                inner.handler.on_shutdown(&mut state, &inner.queue);
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use super::*;

    struct SumQueue {
        items: VecDeque<usize>,
        shutdown: bool,
    }

    struct SumHandler {
        total: Arc<AtomicUsize>,
        shutdown_called: Arc<AtomicBool>,
    }

    impl WorkerHandler for SumHandler {
        type State = usize;

        type Queue = SumQueue;

        type Work = usize;

        fn poll_work(&self, queue: &mut Self::Queue) -> PollWork<Self::Work> {
            if let Some(item) = queue.items.pop_front() {
                PollWork::Item(item)
            } else if queue.shutdown {
                PollWork::Shutdown
            } else {
                PollWork::Idle
            }
        }

        fn execute(&self, state: &mut Self::State, work: Self::Work) {
            *state += work;
            self.total.fetch_add(work, Ordering::SeqCst);
        }

        fn on_shutdown(&self, _state: &mut Self::State, _queue: &Mutex<Self::Queue>) {
            self.shutdown_called.store(true, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn worker_pool_drains_concurrent_slots_rearms_and_runs_shutdown() {
        let total = Arc::new(AtomicUsize::new(0));
        let shutdown_called = Arc::new(AtomicBool::new(false));

        let pool = WorkerPool::new(
            SumHandler {
                total: Arc::clone(&total),
                shutdown_called: Arc::clone(&shutdown_called),
            },
            SumQueue {
                items: VecDeque::new(),
                shutdown: false,
            },
            vec![0usize, 0usize],
            WorkerPoolConfig {
                thread_name: "test-worker",
                runs_long: false,
                kick_on_start: false,
            },
        )
        .expect("create worker pool");

        for i in 1..=20 {
            pool.update_queue(|q| {
                q.items.push_back(i);
                ((), true)
            });
        }

        pool.shutdown_async(true, |q| {
            q.shutdown = true;
        })
        .await;

        assert_eq!(total.load(Ordering::SeqCst), 210);
        assert!(shutdown_called.load(Ordering::SeqCst));
    }
}
