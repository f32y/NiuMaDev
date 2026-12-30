use std::collections::{HashMap, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::time::Duration;

use nmd_base::id::{ChatId, ProviderId, TerminalId};
use nmd_base::now_ms;
use nmd_chat_core::PersistencePlan;
use nmd_platform::worker::{PollWork, WorkerHandler, WorkerPool, WorkerPoolConfig};
use parking_lot::Mutex;
use rusqlite::InterruptHandle;
use tokio::runtime::Handle as TokioHandle;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::sleep;
use tracing::{error, warn};

use crate::database::{DbRead, DbWrite, READER_CACHE_SIZE_KIB, SEARCH_CACHE_SIZE_KIB, SqliteConn};
use crate::error::{DatabaseErrorType, StorageError};
use crate::records::{
    EarlierChatFindSummary, GlobalSearchQuery, GlobalSearchResponse, TranscriptPage,
    TranscriptStorageTarget,
};

const WAL_READER_THREADS: usize = 2;
const WRITER_ORDERED_BATCH_LIMIT: usize = 64;
const IDLE_SHRINK_DELAY: Duration = Duration::from_secs(60);
const IDLE_SHRINK_SLEEP_FLOOR: Duration = Duration::from_millis(25);
const DIRTY_WRITER: u8 = 1 << 0;
const DIRTY_READERS: u8 = 1 << 1;
const DIRTY_SEARCH: u8 = 1 << 2;

/// Coalescing key for high-frequency non-critical writes.
///
/// Submitting a newer write with the same `CoalesceKey` supersedes any queued, unstarted write
/// for that key before the writer executes the batch.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum CoalesceKey {
    AppState(&'static str),
    ScopedState(&'static str, String),
    ChatDraft(ChatId),
    ChatHibernated(ChatId),
    McpApprovals,
    ProviderModelCache(ProviderId),
    TerminalMeta(TerminalId),
    TerminalHibernated(TerminalId),
}

type BoxedOrderedJob = Box<dyn FnOnce(&mut SqliteConn) + Send + 'static>;

type BoxedCoalescedJob =
    Box<dyn FnOnce(&mut DbWrite<'_>) -> Result<(), StorageError> + Send + 'static>;

type BoxedReadJob = Box<dyn FnOnce(&SqliteConn) + Send + 'static>;

enum WriterJob {
    Ordered(BoxedOrderedJob),
    Flush {
        checkpoint: bool,
        ack: oneshot::Sender<()>,
    },
}

#[derive(Default)]
struct WriterQueue {
    ordered: VecDeque<WriterJob>,
    coalesced_order: VecDeque<CoalesceKey>,
    coalesced_jobs: HashMap<CoalesceKey, BoxedCoalescedJob>,
    shrink_pending: bool,
    shutdown_requested: bool,
    closed: bool,
}

struct WriterBatch {
    ordered: Vec<WriterJob>,
    coalesced: Vec<(CoalesceKey, BoxedCoalescedJob)>,
    shrink_memory: bool,
}

struct WriterHandler;

impl WorkerHandler for WriterHandler {
    type State = SqliteConn;

    type Queue = WriterQueue;

    type Work = WriterBatch;

    fn poll_work(&self, queue: &mut Self::Queue) -> PollWork<Self::Work> {
        let mut ordered = Vec::new();
        let mut coalesced = Vec::new();

        while ordered.len() < WRITER_ORDERED_BATCH_LIMIT {
            let Some(job) = queue.ordered.pop_front() else {
                break;
            };

            let is_flush = matches!(job, WriterJob::Flush { .. });
            ordered.push(job);

            if is_flush {
                break;
            }
        }

        let needs_coalesced_drain = ordered.is_empty()
            || matches!(ordered.last(), Some(WriterJob::Flush { .. }))
            || queue.shutdown_requested;

        if needs_coalesced_drain && !queue.coalesced_order.is_empty() {
            drain_coalesced_queue(queue, &mut coalesced);
        }

        if !ordered.is_empty() || !coalesced.is_empty() {
            PollWork::Item(WriterBatch {
                ordered,
                coalesced,
                shrink_memory: false,
            })
        } else if queue.shutdown_requested {
            queue.closed = true;
            PollWork::Shutdown
        } else if queue.shrink_pending {
            queue.shrink_pending = false;
            PollWork::Item(WriterBatch {
                ordered,
                coalesced,
                shrink_memory: true,
            })
        } else {
            PollWork::Idle
        }
    }

    fn execute(&self, conn: &mut Self::State, batch: Self::Work) {
        let mut pending_flush: Option<(bool, oneshot::Sender<()>)> = None;

        for job in batch.ordered {
            match job {
                WriterJob::Ordered(run) => {
                    if catch_unwind(AssertUnwindSafe(|| run(conn))).is_err() {
                        error!("panic inside Database ordered job");
                    }
                }
                WriterJob::Flush { checkpoint, ack } => {
                    pending_flush = Some((checkpoint, ack));
                }
            }
        }

        if !batch.coalesced.is_empty() {
            execute_coalesced_batch(conn, batch.coalesced);
        }

        if let Some((checkpoint, ack)) = pending_flush {
            if checkpoint {
                conn.checkpoint_truncate();
            }
            let _ = ack.send(());
        }

        if batch.shrink_memory {
            conn.shrink_memory();
        }
    }

    fn on_shutdown(&self, conn: &mut Self::State, queue_lock: &Mutex<Self::Queue>) {
        // Drain any last coalesced jobs submitted just before shutdown_requested was set.
        let mut final_coalesced = Vec::new();

        {
            let mut queue = queue_lock.lock();
            drain_coalesced_queue(&mut queue, &mut final_coalesced);
            queue.closed = true;
        }

        if !final_coalesced.is_empty() {
            execute_coalesced_batch(conn, final_coalesced);
        }

        conn.checkpoint_truncate();
    }
}

struct ReaderSlot {
    conn: SqliteConn,
    shrink_epoch: u64,
}

enum ReaderWork {
    Job(BoxedReadJob),
    Shrink(u64),
}

#[derive(Default)]
struct ReaderQueue {
    jobs: VecDeque<BoxedReadJob>,
    target_shrink_epoch: u64,
    shutdown_requested: bool,
}

struct ReaderHandler;

impl WorkerHandler for ReaderHandler {
    type State = ReaderSlot;

    type Queue = ReaderQueue;

    type Work = ReaderWork;

    fn poll_work(&self, queue: &mut Self::Queue) -> PollWork<Self::Work> {
        if let Some(job) = queue.jobs.pop_front() {
            PollWork::Item(ReaderWork::Job(job))
        } else if queue.shutdown_requested {
            PollWork::Shutdown
        } else {
            PollWork::Idle
        }
    }

    fn poll_work_for_slot(
        &self,
        slot: &Self::State,
        queue: &mut Self::Queue,
    ) -> PollWork<Self::Work> {
        if let Some(job) = queue.jobs.pop_front() {
            PollWork::Item(ReaderWork::Job(job))
        } else if queue.shutdown_requested {
            PollWork::Shutdown
        } else if slot.shrink_epoch < queue.target_shrink_epoch {
            PollWork::Item(ReaderWork::Shrink(queue.target_shrink_epoch))
        } else {
            PollWork::Idle
        }
    }

    fn execute(&self, slot: &mut Self::State, work: Self::Work) {
        match work {
            ReaderWork::Job(job) => {
                if catch_unwind(AssertUnwindSafe(|| job(&slot.conn))).is_err() {
                    error!("panic inside Database::read closure");
                }
            }
            ReaderWork::Shrink(epoch) => {
                slot.conn.shrink_memory();
                slot.shrink_epoch = epoch;
            }
        }
    }
}

struct SearchRequest {
    query: GlobalSearchQuery,
    reply: oneshot::Sender<Result<GlobalSearchResponse, StorageError>>,
}

enum SearchWork {
    Query(SearchRequest),
    Shrink,
}

#[derive(Default)]
struct SearchSlot {
    pending: Option<SearchRequest>,
    shrink_pending: bool,
    shutdown_requested: bool,
}

struct SearchHandler {
    interrupt_handle: InterruptHandle,
    in_flight: AtomicBool,
}

impl WorkerHandler for SearchHandler {
    type State = SqliteConn;

    type Queue = SearchSlot;

    type Work = SearchWork;

    fn poll_work(&self, slot: &mut Self::Queue) -> PollWork<Self::Work> {
        if slot.shutdown_requested {
            slot.pending = None;
            slot.shrink_pending = false;
            PollWork::Shutdown
        } else if let Some(request) = slot.pending.take() {
            PollWork::Item(SearchWork::Query(request))
        } else if slot.shrink_pending {
            slot.shrink_pending = false;
            PollWork::Item(SearchWork::Shrink)
        } else {
            PollWork::Idle
        }
    }

    fn execute(&self, conn: &mut Self::State, work: Self::Work) {
        let SearchWork::Query(request) = work else {
            conn.shrink_memory();
            return;
        };

        struct InFlightGuard<'a>(&'a AtomicBool);

        impl Drop for InFlightGuard<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }

        self.in_flight.store(true, Ordering::Release);
        let _in_flight_guard = InFlightGuard(&self.in_flight);

        let outcome = match catch_unwind(AssertUnwindSafe(|| {
            let reader = DbRead { conn };
            reader.global_search(&request.query)
        })) {
            Ok(result) => result,
            Err(_) => {
                error!("panic inside global search worker");
                Err(StorageError::Closed)
            }
        };

        drop(_in_flight_guard);
        let _ = request.reply.send(outcome);
    }
}

struct DatabaseInner {
    db_path: Option<PathBuf>,
    writer: WorkerPool<WriterHandler>,
    readers: Option<WorkerPool<ReaderHandler>>,
    search: Option<WorkerPool<SearchHandler>>,
    dirty_connections: AtomicU8,
    last_activity_ms: AtomicU64,
    shrink_armed: AtomicBool,
    shrink_task: Mutex<Option<JoinHandle<()>>>,
}

impl DatabaseInner {
    fn dispatch_shrink(&self, dirty_mask: u8) {
        if dirty_mask & DIRTY_WRITER != 0 {
            self.writer.update_queue(|queue| {
                if queue.closed || queue.shutdown_requested {
                    return ((), false);
                }

                queue.shrink_pending = true;
                ((), true)
            });
        }

        if dirty_mask & DIRTY_READERS != 0
            && let Some(readers) = &self.readers
        {
            readers.update_queue_wake_all(|queue| {
                if queue.shutdown_requested {
                    return ((), false);
                }

                queue.target_shrink_epoch = queue.target_shrink_epoch.wrapping_add(1).max(1);
                ((), true)
            });
        }

        if dirty_mask & DIRTY_SEARCH != 0
            && let Some(search) = &self.search
        {
            search.update_queue(|slot| {
                if slot.shutdown_requested {
                    return ((), false);
                }

                slot.shrink_pending = true;
                ((), true)
            });
        }
    }

    fn cancel_idle_shrink(&self) {
        self.shrink_armed.store(false, Ordering::Release);

        if let Some(handle) = self.shrink_task.lock().take() {
            handle.abort();
        }
    }
}

/// Thread-safe, cheaply cloneable handle to the NiuMaDev SQLite actor system.
///
/// Maintains one exclusive writer connection, two WAL read-only connections, and one
/// interruptible global-search connection for file-backed databases, backed by
/// [`WorkerPool`]. In-memory databases run on a single writer connection and transparently
/// route reads and searches to it.
#[derive(Clone)]
pub struct Database {
    inner: Arc<DatabaseInner>,
}

impl Database {
    /// Opens a file-backed WAL database, runs declarative migrations, executes a one-shot startup
    /// initialization closure on the writer connection before starting background workers,
    /// and returns the live `Database` handle together with the initialization result.
    pub fn open_with_init<T, F>(
        db_path: impl AsRef<Path>,
        init: F,
    ) -> Result<(Self, T), StorageError>
    where
        F: FnOnce(&mut DbWrite<'_>) -> Result<T, StorageError>,
    {
        let mut conn = SqliteConn::open(db_path)?;

        let result = {
            let mut tx = DbWrite { conn: &mut conn };
            init(&mut tx)?
        };

        let db = Self::start_actors(conn)?;
        Ok((db, result))
    }

    /// Opens a file-backed WAL database without a startup initialization payload.
    pub fn open(db_path: impl AsRef<Path>) -> Result<Self, StorageError> {
        let (db, ()) = Self::open_with_init(db_path, |_| Ok(()))?;
        Ok(db)
    }

    /// Opens an in-memory database and runs a one-shot startup initialization closure.
    pub fn open_in_memory_with_init<T, F>(init: F) -> Result<(Self, T), StorageError>
    where
        F: FnOnce(&mut DbWrite<'_>) -> Result<T, StorageError>,
    {
        let mut conn = SqliteConn::open_in_memory()?;

        let result = {
            let mut tx = DbWrite { conn: &mut conn };
            init(&mut tx)?
        };

        let db = Self::start_actors(conn)?;
        Ok((db, result))
    }

    /// Opens an in-memory database without a startup initialization payload.
    pub fn open_in_memory() -> Result<Self, StorageError> {
        let (db, ()) = Self::open_in_memory_with_init(|_| Ok(()))?;
        Ok(db)
    }

    /// Returns the filesystem path for file-backed databases, or `None` for `:memory:`.
    pub fn db_path(&self) -> Option<&Path> {
        self.inner.db_path.as_deref()
    }

    /// Executes a serialized read-write closure on the writer with a caller-chosen error
    /// type convertible from [`StorageError`].
    pub async fn try_write<T, E, F>(&self, f: F) -> Result<T, E>
    where
        T: Send + 'static,
        E: From<StorageError> + Send + 'static,
        F: FnOnce(&mut DbWrite<'_>) -> Result<T, E> + Send + 'static,
    {
        let (tx, rx) = oneshot::channel();
        let job: BoxedOrderedJob = Box::new(move |conn: &mut SqliteConn| {
            let mut writer = DbWrite { conn };
            let _ = tx.send(f(&mut writer));
        });

        if !self.enqueue_ordered_job(job) {
            return Err(StorageError::Closed.into());
        }

        rx.await.map_err(|_| StorageError::Closed)?
    }

    /// Executes a serialized read-write closure on the writer.
    pub async fn write<T, F>(&self, f: F) -> Result<T, StorageError>
    where
        T: Send + 'static,
        F: FnOnce(&mut DbWrite<'_>) -> Result<T, StorageError> + Send + 'static,
    {
        self.try_write(f).await
    }

    /// Enqueues a fire-and-forget ordered write on the writer.
    ///
    /// Executes in strict FIFO submission order relative to `write()` and other
    /// `write_detached()` calls; errors are logged on the writer worker.
    pub fn write_detached<F>(&self, f: F)
    where
        F: FnOnce(&mut DbWrite<'_>) -> Result<(), StorageError> + Send + 'static,
    {
        self.write_detached_boxed(Box::new(f));
    }

    /// Enqueues a fire-and-forget write that coalesces with any unstarted write sharing `key`.
    pub fn write_coalesced<F>(&self, key: CoalesceKey, f: F)
    where
        F: FnOnce(&mut DbWrite<'_>) -> Result<(), StorageError> + Send + 'static,
    {
        self.enqueue_coalesced_job(key, Box::new(f));
    }

    /// Executes a compile-time read-only closure on the WAL reader pool (or on the writer
    /// for `:memory:` databases).
    pub async fn read<T, F>(&self, f: F) -> Result<T, StorageError>
    where
        T: Send + 'static,
        F: FnOnce(DbRead<'_>) -> Result<T, StorageError> + Send + 'static,
    {
        let (tx, rx) = oneshot::channel();
        let job: BoxedReadJob = Box::new(move |conn: &SqliteConn| {
            let _ = tx.send(f(DbRead { conn }));
        });

        if !self.enqueue_read_job(job) {
            return Err(StorageError::Closed);
        }

        rx.await.map_err(|_| StorageError::Closed)?
    }

    #[inline(never)]
    fn enqueue_ordered_job(&self, job: BoxedOrderedJob) -> bool {
        let accepted = self.inner.writer.update_queue(|queue| {
            if queue.closed || queue.shutdown_requested {
                return (false, false);
            }

            queue.ordered.push_back(WriterJob::Ordered(job));
            (true, true)
        });

        if accepted {
            self.mark_activity(DIRTY_WRITER);
        }

        accepted
    }

    #[inline(never)]
    fn write_detached_boxed(&self, f: BoxedCoalescedJob) {
        let job: BoxedOrderedJob = Box::new(move |conn: &mut SqliteConn| {
            let mut writer = DbWrite { conn };
            if let Err(err) = f(&mut writer) {
                warn!(%err, "detached database write failed");
            }
        });
        self.enqueue_ordered_job(job);
    }

    #[inline(never)]
    fn enqueue_coalesced_job(&self, key: CoalesceKey, job: BoxedCoalescedJob) {
        let accepted = self.inner.writer.update_queue(|queue| {
            if queue.closed || queue.shutdown_requested {
                return (false, false);
            }
            if queue.coalesced_jobs.insert(key.clone(), job).is_none() {
                queue.coalesced_order.push_back(key);
            }

            (true, true)
        });

        if accepted {
            self.mark_activity(DIRTY_WRITER);
        }
    }

    #[inline(never)]
    fn enqueue_read_job(&self, job: BoxedReadJob) -> bool {
        if let Some(readers) = &self.inner.readers {
            let accepted = readers.update_queue(|queue| {
                if queue.shutdown_requested {
                    return (false, false);
                }

                queue.jobs.push_back(job);
                (true, true)
            });

            if accepted {
                self.mark_activity(DIRTY_READERS);
            }

            return accepted;
        }

        self.enqueue_ordered_job(Box::new(move |conn: &mut SqliteConn| {
            job(conn);
        }))
    }

    fn mark_activity(&self, dirty_bit: u8) {
        self.inner
            .dirty_connections
            .fetch_or(dirty_bit, Ordering::SeqCst);
        self.inner
            .last_activity_ms
            .store(now_ms(), Ordering::Release);

        if self.inner.shrink_armed.load(Ordering::SeqCst) {
            return;
        }

        let Ok(rt) = TokioHandle::try_current() else {
            return;
        };

        let mut task_guard = self.inner.shrink_task.lock();

        if task_guard
            .as_ref()
            .is_some_and(|handle| !handle.is_finished())
        {
            return;
        }

        self.inner.shrink_armed.store(true, Ordering::Release);
        let weak = Arc::downgrade(&self.inner);
        let delay_ms = u64::try_from(IDLE_SHRINK_DELAY.as_millis()).unwrap_or(u64::MAX);

        let handle = rt.spawn(async move {
            loop {
                let Some(inner) = weak.upgrade() else {
                    break;
                };

                let elapsed_ms =
                    now_ms().saturating_sub(inner.last_activity_ms.load(Ordering::Acquire));

                if elapsed_ms < delay_ms {
                    drop(inner);
                    let remaining = Duration::from_millis(delay_ms.saturating_sub(elapsed_ms))
                        .max(IDLE_SHRINK_SLEEP_FLOOR);
                    sleep(remaining).await;
                    continue;
                }

                let dirty = inner.dirty_connections.swap(0, Ordering::AcqRel);

                if dirty != 0 {
                    inner.dispatch_shrink(dirty);
                }

                let mut guard = inner.shrink_task.lock();
                inner.shrink_armed.store(false, Ordering::SeqCst);

                if inner.dirty_connections.load(Ordering::SeqCst) != 0 {
                    inner.shrink_armed.store(true, Ordering::Release);
                    drop(guard);
                    continue;
                }

                *guard = None;

                break;
            }
        });

        *task_guard = Some(handle);
    }

    /// Requests asynchronous `PRAGMA shrink_memory` across all active SQLite connections.
    pub fn shrink_memory_detached(&self) {
        self.inner
            .dispatch_shrink(DIRTY_WRITER | DIRTY_READERS | DIRTY_SEARCH);
    }

    /// Executes an interruptible global FTS search. Starting a new query automatically interrupts
    /// any previous in-flight search via SQLite's native `InterruptHandle`.
    pub async fn search_global(
        &self,
        query: GlobalSearchQuery,
    ) -> Result<GlobalSearchResponse, StorageError> {
        if let Some(search) = &self.inner.search {
            let (tx, rx) = oneshot::channel();
            let handler = search.handler();

            let accepted = search.update_queue(|slot| {
                if slot.shutdown_requested {
                    return (false, false);
                }

                // Supersede any queued request and interrupt an active query only while one is
                // executing so idle searches never trigger `sqlite3_interrupt`.
                slot.pending = Some(SearchRequest { query, reply: tx });

                if handler.in_flight.load(Ordering::Acquire) {
                    handler.interrupt_handle.interrupt();
                }

                (true, true)
            });

            if !accepted {
                return Err(StorageError::Closed);
            }

            self.mark_activity(DIRTY_SEARCH);

            return match rx.await {
                Ok(result) => result,
                Err(_) => Err(StorageError::Database {
                    message: "search superseded by newer query".to_string(),
                    ty: DatabaseErrorType::Interrupted,
                }),
            };
        }

        self.read(move |db| db.global_search(&query)).await
    }

    /// Counts matches in unloaded earlier transcript rows (`seq < before_seq`) for a single chat
    /// on the WAL reader pool.
    pub async fn find_earlier_in_chat(
        &self,
        chat_id: ChatId,
        before_seq: i64,
        query: String,
        case_sensitive: bool,
    ) -> Result<EarlierChatFindSummary, StorageError> {
        self.read(move |db| db.find_earlier_in_chat(&chat_id, before_seq, &query, case_sensitive))
            .await
    }

    /// Applies a [`PersistencePlan`] to either a main chat or subagent transcript on the writer.
    pub async fn apply_persistence_plan(
        &self,
        target: TranscriptStorageTarget<'_>,
        plan: &PersistencePlan,
    ) -> Result<(), StorageError> {
        if plan.is_no_change() {
            return Ok(());
        }

        let stream = target.to_stream_key();
        let owned_plan = plan.clone();

        self.write(move |db| {
            db.apply_persistence_plan(
                TranscriptStorageTarget::from_stream_key(&stream),
                &owned_plan,
            )
        })
        .await
    }

    /// Loads a keyset-paginated transcript page for either a main chat or a subagent stream.
    pub async fn load_transcript_page(
        &self,
        target: TranscriptStorageTarget<'_>,
        before_seq: Option<i64>,
        page_size: usize,
    ) -> Result<TranscriptPage, StorageError> {
        let stream = target.to_stream_key();

        self.read(move |db| {
            db.load_transcript_page(
                TranscriptStorageTarget::from_stream_key(&stream),
                before_seq,
                page_size,
            )
        })
        .await
    }

    /// Returns the earliest `seq` in `transcript_items` belonging to `turn >= target_turn`.
    pub async fn find_first_seq_for_turn(
        &self,
        chat_id: &ChatId,
        target_turn: u32,
    ) -> Result<Option<usize>, StorageError> {
        let owned_chat_id = chat_id.clone();

        self.read(move |db| db.find_first_seq_for_turn(&owned_chat_id, target_turn))
            .await
    }

    /// Waits until all previously submitted ordered and coalesced writes have committed.
    pub async fn flush(&self) -> Result<(), StorageError> {
        let (tx, rx) = oneshot::channel();

        let accepted = self.inner.writer.update_queue(|queue| {
            if queue.closed || queue.shutdown_requested {
                return (false, false);
            }

            queue.ordered.push_back(WriterJob::Flush {
                checkpoint: false,
                ack: tx,
            });

            (true, true)
        });

        if !accepted {
            return Err(StorageError::Closed);
        }

        rx.await.map_err(|_| StorageError::Closed)
    }

    /// Drains all queued and coalesced writes, executes `PRAGMA wal_checkpoint(TRUNCATE)` on
    /// file-backed databases, and releases all SQLite connections cleanly.
    pub async fn shutdown(&self) {
        self.inner.cancel_idle_shrink();
        let (tx, rx) = oneshot::channel();

        let writer_fut = self.inner.writer.shutdown_async(true, |queue| {
            if !queue.closed && !queue.shutdown_requested {
                queue.ordered.push_back(WriterJob::Flush {
                    checkpoint: true,
                    ack: tx,
                });
                queue.shutdown_requested = true;
            } else {
                drop(tx);
            }
        });

        let readers_fut = async {
            if let Some(readers) = &self.inner.readers {
                readers
                    .shutdown_async(false, |queue| {
                        queue.shutdown_requested = true;
                    })
                    .await;
            }
        };

        let search_fut = async {
            if let Some(search) = &self.inner.search {
                let interrupt_handle = &search.handler().interrupt_handle;

                search
                    .shutdown_async(false, |slot| {
                        slot.shutdown_requested = true;
                        slot.pending = None;
                        interrupt_handle.interrupt();
                    })
                    .await;
            }
        };

        let (_, _, _, _) = tokio::join!(writer_fut, readers_fut, search_fut, rx);
    }

    fn start_actors(writer_conn: SqliteConn) -> Result<Self, StorageError> {
        let db_path = writer_conn.db_path().map(Path::to_path_buf);

        // Pre-open WAL reader and search connections on the calling thread so open errors are
        // returned synchronously instead of failing silently inside background workers.
        let (readers, search) = if let Some(path) = db_path.as_deref() {
            let mut reader_conns = Vec::with_capacity(WAL_READER_THREADS);

            for _ in 0..WAL_READER_THREADS {
                reader_conns.push(ReaderSlot {
                    conn: SqliteConn::open_readonly(path, READER_CACHE_SIZE_KIB)?,
                    shrink_epoch: 0,
                });
            }

            let search_conn = SqliteConn::open_readonly(path, SEARCH_CACHE_SIZE_KIB)?;
            let interrupt_handle = search_conn.raw().get_interrupt_handle();

            let readers = WorkerPool::new(
                ReaderHandler,
                ReaderQueue::default(),
                reader_conns,
                WorkerPoolConfig {
                    thread_name: "nmd-db-reader",
                    runs_long: true,
                    kick_on_start: false,
                },
            )
            .map_err(StorageError::Io)?;

            let search = WorkerPool::new(
                SearchHandler {
                    interrupt_handle,
                    in_flight: AtomicBool::new(false),
                },
                SearchSlot::default(),
                vec![search_conn],
                WorkerPoolConfig {
                    thread_name: "nmd-db-search",
                    runs_long: true,
                    kick_on_start: false,
                },
            )
            .map_err(StorageError::Io)?;

            (Some(readers), Some(search))
        } else {
            (None, None)
        };

        let writer = WorkerPool::new(
            WriterHandler,
            WriterQueue::default(),
            vec![writer_conn],
            WorkerPoolConfig {
                thread_name: "nmd-db-writer",
                runs_long: true,
                kick_on_start: false,
            },
        )
        .map_err(StorageError::Io)?;

        Ok(Self {
            inner: Arc::new(DatabaseInner {
                db_path,
                writer,
                readers,
                search,
                dirty_connections: AtomicU8::new(0),
                last_activity_ms: AtomicU64::new(0),
                shrink_armed: AtomicBool::new(false),
                shrink_task: Mutex::new(None),
            }),
        })
    }
}

impl Drop for DatabaseInner {
    fn drop(&mut self) {
        self.cancel_idle_shrink();

        if let Some(readers) = &self.readers {
            readers.shutdown_blocking(false, None, |queue| {
                queue.shutdown_requested = true;
            });
        }

        if let Some(search) = &self.search {
            let interrupt_handle = &search.handler().interrupt_handle;

            search.shutdown_blocking(false, None, |slot| {
                slot.shutdown_requested = true;
                slot.pending = None;
                interrupt_handle.interrupt();
            });
        }

        self.writer.shutdown_blocking(true, None, |queue| {
            queue.shutdown_requested = true;
        });
    }
}

fn drain_coalesced_queue(queue: &mut WriterQueue, out: &mut Vec<(CoalesceKey, BoxedCoalescedJob)>) {
    while let Some(key) = queue.coalesced_order.pop_front() {
        if let Some(job) = queue.coalesced_jobs.remove(&key) {
            out.push((key, job));
        }
    }
}

fn execute_coalesced_batch(conn: &mut SqliteConn, batch: Vec<(CoalesceKey, BoxedCoalescedJob)>) {
    // Wrap the entire coalesced batch in one SQLite transaction to amortize WAL fsyncs while
    // isolating each coalesced job inside its own savepoint so one error cannot poison siblings.
    if let Err(error) = conn.raw().execute_batch("BEGIN IMMEDIATE;") {
        warn!(%error, "failed to begin coalesced write transaction");
        for (key, job) in batch {
            run_single_coalesced_job(conn, &key, job);
        }
        return;
    }

    for (key, job) in batch {
        run_single_coalesced_job(conn, &key, job);
    }

    if let Err(error) = conn.raw().execute_batch("COMMIT;") {
        warn!(%error, "failed to commit coalesced write transaction");
        let _ = conn.raw().execute_batch("ROLLBACK;");
    }
}

fn run_single_coalesced_job(conn: &mut SqliteConn, key: &CoalesceKey, job: BoxedCoalescedJob) {
    let outcome = conn.savepoint(|conn| {
        let mut writer = DbWrite { conn };
        job(&mut writer)
    });

    if let Err(error) = outcome {
        warn!(?key, %error, "coalesced database write failed");
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    use nmd_base::id::{ChatId, WorkspaceId};
    use tempfile::tempdir;
    use tokio::time;

    use super::{CoalesceKey, Database};
    use crate::records::{GlobalSearchQuery, GlobalSearchScope, WorkspaceConfig};

    #[tokio::test]
    async fn wal_reads_do_not_block_behind_slow_write_transaction() {
        let dir = tempdir().expect("tempdir");
        let db_path = dir.path().join("wal_concurrency.sqlite");

        let db = Database::open(&db_path).expect("open db");

        let ws = WorkspaceConfig {
            created_at_ms: 1,
            updated_at_ms: 1,
            ..WorkspaceConfig::test("ws-1", "Alpha", "/tmp/alpha")
        };

        db.write(move |tx| tx.upsert_workspace(&ws, Some(0)))
            .await
            .expect("seed workspace");
        let db_writer = db.clone();

        let writer_task = tokio::spawn(async move {
            db_writer
                .write(|tx| {
                    tx.transaction(|tx| {
                        thread::sleep(Duration::from_millis(250));
                        tx.set_workspace_temporary(&WorkspaceId::from("ws-1"), false, 2)
                    })
                })
                .await
                .expect("slow write")
        });

        // Give the writer worker a moment to enter the slow transaction.
        time::sleep(Duration::from_millis(25)).await;
        let started = Instant::now();
        let workspaces = db
            .read(|rx| rx.list_workspaces())
            .await
            .expect("concurrent wal read");
        let elapsed = started.elapsed();
        assert_eq!(workspaces.len(), 1);
        assert!(
            elapsed < Duration::from_millis(150),
            "WAL read waited {elapsed:?} behind slow write transaction"
        );

        let _ = writer_task.await.expect("join writer");
        db.shutdown().await;
    }

    #[tokio::test]
    async fn coalesced_writes_deduplicate_and_flush_on_shutdown() {
        let dir = tempdir().expect("tempdir");
        let db_path = dir.path().join("coalesce.sqlite");
        let db = Database::open(&db_path).expect("open db");

        let executed = Arc::new(AtomicUsize::new(0));

        // Block the writer briefly so the burst of coalesced writes accumulates in the queue.
        let barrier_db = db.clone();

        let barrier = tokio::spawn(async move {
            barrier_db
                .write(|_| {
                    thread::sleep(Duration::from_millis(80));
                    Ok(())
                })
                .await
                .expect("barrier")
        });

        time::sleep(Duration::from_millis(15)).await;

        for idx in 0..100_u64 {
            let counter = Arc::clone(&executed);
            db.write_coalesced(CoalesceKey::AppState("coalesce_counter"), move |tx| {
                counter.fetch_add(1, Ordering::Relaxed);
                tx.set_app_state_json("coalesce_counter", &serde_json::json!(idx), idx)
            });
        }

        let draft_chat = ChatId::from("chat-draft-coalesce");

        for idx in 0..20_u64 {
            let key = CoalesceKey::ChatDraft(draft_chat.clone());
            db.write_coalesced(key, move |tx| {
                tx.set_app_state_json("draft_seq", &serde_json::json!(idx), idx)
            });
        }

        barrier.await.expect("join barrier");
        db.shutdown().await;

        assert!(
            executed.load(Ordering::Relaxed) <= 5,
            "expected coalescing to collapse 100 writes, executed {}",
            executed.load(Ordering::Relaxed)
        );

        // Re-open to verify the final coalesced values survived shutdown + WAL checkpoint.
        let reopened = Database::open(&db_path).expect("reopen db");
        let counter_val = reopened
            .read(|rx| rx.get_app_state_raw("coalesce_counter"))
            .await
            .expect("read counter");
        let draft_val = reopened
            .read(|rx| rx.get_app_state_raw("draft_seq"))
            .await
            .expect("read draft");
        assert_eq!(counter_val, Some(serde_json::json!(99)));
        assert_eq!(draft_val, Some(serde_json::json!(19)));
        reopened.shutdown().await;
    }

    #[tokio::test]
    async fn concurrent_reads_search_rearm_and_drop_without_shutdown_flush_cleanly() {
        let dir = tempdir().expect("tempdir");
        let db_path = dir.path().join("pool_rearm.sqlite");

        {
            let db = Database::open(&db_path).expect("open db");

            let ws = WorkspaceConfig {
                created_at_ms: 1,
                updated_at_ms: 1,
                ..WorkspaceConfig::test("ws-rearm", "Rearm", "/tmp/rearm")
            };

            db.write(move |tx| tx.upsert_workspace(&ws, Some(0)))
                .await
                .expect("seed workspace");

            // Wave 1: 32 concurrent WAL reads across the pooled connections.
            let mut handles = Vec::with_capacity(32);

            for _ in 0..32 {
                let db = db.clone();
                handles.push(tokio::spawn(async move {
                    db.read(|rx| rx.list_workspaces()).await.expect("read")
                }));
            }

            for handle in handles {
                assert_eq!(handle.await.expect("join read").len(), 1);
            }

            // Exercise global search after idle and re-arming.
            let search_res = db
                .search_global(GlobalSearchQuery {
                    raw_query: "Rearm".to_string(),
                    scope: GlobalSearchScope::All,
                    ..Default::default()
                })
                .await
                .expect("global search");
            assert_eq!(search_res.workspaces.len(), 1);
            assert!(search_res.conversations.is_empty());

            // Wave 2: another read after idle + detached write flushed solely by `Drop`.
            let list = db
                .read(|rx| rx.list_workspaces())
                .await
                .expect("second read");
            assert_eq!(list.len(), 1);

            db.write_coalesced(CoalesceKey::AppState("drop_flush_key"), |tx| {
                tx.set_app_state_json("drop_flush_key", &serde_json::json!("persisted"), 1)
            });

            // Drop `db` without calling `shutdown().await` to verify synchronous drop drain.
            drop(db);
        }

        let reopened = Database::open(&db_path).expect("reopen after drop");
        let persisted = reopened
            .read(|rx| rx.get_app_state_raw("drop_flush_key"))
            .await
            .expect("read persisted key");
        assert_eq!(persisted, Some(serde_json::json!("persisted")));
        reopened.shutdown().await;
    }

    #[tokio::test]
    async fn wal_reader_cache_size_is_bounded_and_shrink_memory_completes_cleanly() {
        let dir = tempdir().expect("tempdir");
        let db_path = dir.path().join("cache_shrink.sqlite");
        let db = Database::open(&db_path).expect("open db");

        let reader_cache: i32 = db
            .read(|rx| {
                Ok(rx
                    .raw()
                    .pragma_query_value(None, "cache_size", |r| r.get(0))?)
            })
            .await
            .expect("reader cache_size");
        assert_eq!(reader_cache, super::READER_CACHE_SIZE_KIB);

        db.shrink_memory_detached();
        db.flush().await.expect("flush after shrink");

        let ok: i32 = db
            .read(|rx| Ok(rx.raw().query_row("SELECT 1", [], |r| r.get(0))?))
            .await
            .expect("read after shrink");
        assert_eq!(ok, 1);

        db.shutdown().await;
    }
}
