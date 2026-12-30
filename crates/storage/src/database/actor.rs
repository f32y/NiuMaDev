use std::collections::{HashMap, VecDeque};
#[cfg(target_os = "windows")]
use std::ffi::c_void;
use std::mem;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
#[cfg(target_os = "windows")]
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
#[cfg(not(target_os = "windows"))]
use std::thread::{self, JoinHandle};

use nmd_base::id::{ChatId, ProviderId, TerminalId};
use nmd_chat_core::PersistencePlan;
#[cfg(target_os = "windows")]
use nmd_platform::thread_pool::{RawPoolTask, ThreadPoolPriority, WindowsThreadPool};
use parking_lot::{Condvar, Mutex};
use rusqlite::InterruptHandle;
use tokio::sync::oneshot;
use tracing::{error, warn};

use crate::database::{DbRead, DbWrite, SqliteConn};
use crate::error::{DatabaseErrorType, StorageError};
use crate::records::{
    EarlierChatFindSummary, GlobalSearchQuery, GlobalSearchResponse, TranscriptPage,
    TranscriptStorageTarget,
};

const WAL_READER_THREADS: usize = 2;
const WRITER_ORDERED_BATCH_LIMIT: usize = 64;

/// Coalescing key for high-frequency non-critical writes.
///
/// Submitting a newer write with the same `CoalesceKey` supersedes any queued, unstarted write
/// for that key before the writer thread executes the batch.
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
    shutdown_requested: bool,
    closed: bool,
    #[cfg(target_os = "windows")]
    draining: bool,
}

struct WriterChannel {
    queue: Mutex<WriterQueue>,
    condvar: Condvar,
    #[cfg(target_os = "windows")]
    conn: Mutex<Option<SqliteConn>>,
}

#[cfg(not(target_os = "windows"))]
#[derive(Default)]
struct ReaderQueue {
    jobs: VecDeque<BoxedReadJob>,
    shutdown_requested: bool,
}

#[cfg(target_os = "windows")]
#[derive(Default)]
struct ReaderQueue {
    jobs: VecDeque<BoxedReadJob>,
    idle_conns: Vec<SqliteConn>,
    active_workers: usize,
    shutdown_requested: bool,
}

struct ReaderChannel {
    queue: Mutex<ReaderQueue>,
    condvar: Condvar,
}

struct SearchRequest {
    query: GlobalSearchQuery,
    reply: oneshot::Sender<Result<GlobalSearchResponse, StorageError>>,
}

#[derive(Default)]
struct SearchSlot {
    pending: Option<SearchRequest>,
    shutdown_requested: bool,
    #[cfg(target_os = "windows")]
    conn: Option<SqliteConn>,
    #[cfg(target_os = "windows")]
    draining: bool,
}

struct SearchChannel {
    slot: Mutex<SearchSlot>,
    condvar: Condvar,
    interrupt_handle: InterruptHandle,
    in_flight: AtomicBool,
}

/// Tracks live SQLite actor threads so `Database::shutdown().await` can wait asynchronously
/// without spawning an extra helper thread or requiring a Tokio reactor.
#[derive(Default)]
struct WorkerExitTracker {
    remaining: AtomicUsize,
    waiters: Mutex<Vec<oneshot::Sender<()>>>,
}

impl WorkerExitTracker {
    fn acquire_guard(self: &Arc<Self>) -> WorkerExitGuard {
        self.remaining.fetch_add(1, Ordering::AcqRel);
        WorkerExitGuard {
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

struct WorkerExitGuard {
    tracker: Arc<WorkerExitTracker>,
}

impl Drop for WorkerExitGuard {
    fn drop(&mut self) {
        if self.tracker.remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
            let waiters = mem::take(&mut *self.tracker.waiters.lock());
            for tx in waiters {
                let _ = tx.send(());
            }
        }
    }
}

struct DatabaseInner {
    db_path: Option<PathBuf>,
    writer: Arc<WriterChannel>,
    readers: Option<Arc<ReaderChannel>>,
    search: Option<Arc<SearchChannel>>,
    exit_tracker: Arc<WorkerExitTracker>,
    #[cfg(not(target_os = "windows"))]
    threads: Mutex<Vec<JoinHandle<()>>>,
}

/// Thread-safe, cheaply cloneable handle to the NiuMaDev SQLite actor system.
///
/// Maintains one exclusive writer connection, two WAL read-only connections, and one
/// interruptible global-search connection for file-backed databases. On Windows these persistent
/// connections are drained on demand on the Windows process default thread pool (zero idle OS
/// threads); on other platforms they run on dedicated named OS threads (`nmd-db-writer`,
/// `nmd-db-reader-0/1`, `nmd-db-search`). In-memory databases run on a single writer connection
/// and transparently route reads and searches to it.
#[derive(Clone)]
pub struct Database {
    inner: Arc<DatabaseInner>,
}

impl Database {
    /// Opens a file-backed WAL database, runs declarative migrations, executes a one-shot startup
    /// initialization closure on the writer connection before spawning background worker threads,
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

    /// Executes a serialized read-write closure on `nmd-db-writer` with a caller-chosen error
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

    /// Executes a serialized read-write closure on `nmd-db-writer`.
    pub async fn write<T, F>(&self, f: F) -> Result<T, StorageError>
    where
        T: Send + 'static,
        F: FnOnce(&mut DbWrite<'_>) -> Result<T, StorageError> + Send + 'static,
    {
        self.try_write(f).await
    }

    /// Enqueues a fire-and-forget ordered write on `nmd-db-writer`.
    ///
    /// Executes in strict FIFO submission order relative to `write()` and other
    /// `write_detached()` calls; errors are logged on the writer thread.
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

    /// Executes a compile-time read-only closure on the WAL reader pool (or on the writer thread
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
        #[cfg(target_os = "windows")]
        let should_schedule = {
            let mut queue = self.inner.writer.queue.lock();

            if queue.closed || queue.shutdown_requested {
                return false;
            }

            queue.ordered.push_back(WriterJob::Ordered(job));

            if queue.draining {
                false
            } else {
                queue.draining = true;
                true
            }
        };

        #[cfg(target_os = "windows")]
        if should_schedule {
            schedule_writer_drain(&self.inner.writer, &self.inner.exit_tracker);
        }

        #[cfg(not(target_os = "windows"))]
        {
            let mut queue = self.inner.writer.queue.lock();

            if queue.closed || queue.shutdown_requested {
                return false;
            }

            queue.ordered.push_back(WriterJob::Ordered(job));
            self.inner.writer.condvar.notify_one();
        }

        true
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
        #[cfg(target_os = "windows")]
        let should_schedule = {
            let mut queue = self.inner.writer.queue.lock();

            if queue.closed || queue.shutdown_requested {
                return;
            }
            if queue.coalesced_jobs.insert(key.clone(), job).is_none() {
                queue.coalesced_order.push_back(key);
            }

            if queue.draining {
                false
            } else {
                queue.draining = true;
                true
            }
        };

        #[cfg(target_os = "windows")]
        if should_schedule {
            schedule_writer_drain(&self.inner.writer, &self.inner.exit_tracker);
        }

        #[cfg(not(target_os = "windows"))]
        {
            let mut queue = self.inner.writer.queue.lock();

            if queue.closed || queue.shutdown_requested {
                return;
            }
            if queue.coalesced_jobs.insert(key.clone(), job).is_none() {
                queue.coalesced_order.push_back(key);
            }

            self.inner.writer.condvar.notify_one();
        }
    }

    #[inline(never)]
    fn enqueue_read_job(&self, job: BoxedReadJob) -> bool {
        if let Some(readers) = &self.inner.readers {
            #[cfg(target_os = "windows")]
            {
                let conn_to_run = {
                    let mut queue = readers.queue.lock();

                    if queue.shutdown_requested {
                        return false;
                    }

                    queue.jobs.push_back(job);

                    if let Some(conn) = queue.idle_conns.pop() {
                        queue.active_workers += 1;
                        Some(conn)
                    } else {
                        None
                    }
                };

                if let Some(conn) = conn_to_run {
                    schedule_reader_drain(conn, readers, &self.inner.exit_tracker);
                }

                return true;
            }

            #[cfg(not(target_os = "windows"))]
            {
                let mut queue = readers.queue.lock();

                if queue.shutdown_requested {
                    return false;
                }

                queue.jobs.push_back(job);
                readers.condvar.notify_one();

                return true;
            }
        }

        self.enqueue_ordered_job(Box::new(move |conn: &mut SqliteConn| {
            job(conn);
        }))
    }

    /// Executes an interruptible global FTS search. Starting a new query automatically interrupts
    /// any previous in-flight search via SQLite's native `InterruptHandle`.
    pub async fn search_global(
        &self,
        query: GlobalSearchQuery,
    ) -> Result<GlobalSearchResponse, StorageError> {
        if let Some(search) = &self.inner.search {
            let (tx, rx) = oneshot::channel();

            #[cfg(target_os = "windows")]
            let conn_to_run = {
                let mut slot = search.slot.lock();

                if slot.shutdown_requested {
                    return Err(StorageError::Closed);
                }

                // Supersede any queued request and interrupt an active query only while one is
                // executing so idle searches never trigger `sqlite3_interrupt`.
                slot.pending = Some(SearchRequest { query, reply: tx });

                if search.in_flight.load(Ordering::Acquire) {
                    search.interrupt_handle.interrupt();
                }

                if slot.draining {
                    None
                } else if let Some(conn) = slot.conn.take() {
                    slot.draining = true;
                    Some(conn)
                } else {
                    None
                }
            };

            #[cfg(target_os = "windows")]
            if let Some(conn) = conn_to_run {
                schedule_search_drain(conn, search, &self.inner.exit_tracker);
            }

            #[cfg(not(target_os = "windows"))]
            {
                let mut slot = search.slot.lock();

                if slot.shutdown_requested {
                    return Err(StorageError::Closed);
                }

                // Supersede any queued request and interrupt an active query only while one is
                // executing on `nmd-db-search` so idle searches never trigger `sqlite3_interrupt`.
                slot.pending = Some(SearchRequest { query, reply: tx });

                if search.in_flight.load(Ordering::Acquire) {
                    search.interrupt_handle.interrupt();
                }

                search.condvar.notify_one();
            }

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

    /// Applies a [`PersistencePlan`] to either a main chat or subagent transcript on the writer
    /// thread.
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

        #[cfg(target_os = "windows")]
        let should_schedule = {
            let mut queue = self.inner.writer.queue.lock();

            if queue.closed || queue.shutdown_requested {
                return Err(StorageError::Closed);
            }

            queue.ordered.push_back(WriterJob::Flush {
                checkpoint: false,
                ack: tx,
            });

            if queue.draining {
                false
            } else {
                queue.draining = true;
                true
            }
        };

        #[cfg(target_os = "windows")]
        if should_schedule {
            schedule_writer_drain(&self.inner.writer, &self.inner.exit_tracker);
        }

        #[cfg(not(target_os = "windows"))]
        {
            let mut queue = self.inner.writer.queue.lock();

            if queue.closed || queue.shutdown_requested {
                return Err(StorageError::Closed);
            }

            queue.ordered.push_back(WriterJob::Flush {
                checkpoint: false,
                ack: tx,
            });
            self.inner.writer.condvar.notify_one();
        }

        rx.await.map_err(|_| StorageError::Closed)
    }

    /// Drains all queued and coalesced writes, executes `PRAGMA wal_checkpoint(TRUNCATE)` on
    /// file-backed databases, and releases all SQLite connections cleanly.
    pub async fn shutdown(&self) {
        let (tx, rx) = oneshot::channel();

        #[cfg(target_os = "windows")]
        let should_schedule_writer = {
            let mut queue = self.inner.writer.queue.lock();

            if !queue.closed && !queue.shutdown_requested {
                queue.ordered.push_back(WriterJob::Flush {
                    checkpoint: true,
                    ack: tx,
                });
                queue.shutdown_requested = true;

                if queue.draining {
                    false
                } else {
                    queue.draining = true;
                    true
                }
            } else {
                drop(tx);
                false
            }
        };

        #[cfg(target_os = "windows")]
        if should_schedule_writer {
            schedule_writer_drain(&self.inner.writer, &self.inner.exit_tracker);
        }

        #[cfg(not(target_os = "windows"))]
        {
            let mut queue = self.inner.writer.queue.lock();

            if !queue.closed && !queue.shutdown_requested {
                queue.ordered.push_back(WriterJob::Flush {
                    checkpoint: true,
                    ack: tx,
                });
                queue.shutdown_requested = true;
                self.inner.writer.condvar.notify_one();
            } else {
                drop(tx);
            }
        }

        if let Some(readers) = &self.inner.readers {
            #[cfg(target_os = "windows")]
            let idle_conns = {
                let mut queue = readers.queue.lock();
                queue.shutdown_requested = true;
                mem::take(&mut queue.idle_conns)
            };

            #[cfg(target_os = "windows")]
            drop(idle_conns);

            #[cfg(not(target_os = "windows"))]
            {
                let mut queue = readers.queue.lock();
                queue.shutdown_requested = true;
                readers.condvar.notify_all();
            }
        }

        if let Some(search) = &self.inner.search {
            #[cfg(target_os = "windows")]
            let idle_conn = {
                let mut slot = search.slot.lock();
                slot.shutdown_requested = true;
                slot.pending = None;
                let conn = slot.conn.take();
                search.interrupt_handle.interrupt();
                conn
            };

            #[cfg(target_os = "windows")]
            drop(idle_conn);

            #[cfg(not(target_os = "windows"))]
            {
                let mut slot = search.slot.lock();
                slot.shutdown_requested = true;
                slot.pending = None;
                search.interrupt_handle.interrupt();
                search.condvar.notify_all();
            }
        }

        let _ = rx.await;
        self.inner.exit_tracker.wait_all().await;

        #[cfg(not(target_os = "windows"))]
        {
            // Every SQLite worker has already dropped its connection and exited its loop, so
            // clearing the join handles prevents `DatabaseInner::drop` from blocking on `join()`.
            self.inner.threads.lock().clear();
        }
    }

    fn start_actors(writer_conn: SqliteConn) -> Result<Self, StorageError> {
        let db_path = writer_conn.db_path().map(Path::to_path_buf);

        #[cfg(target_os = "windows")]
        {
            let writer = Arc::new(WriterChannel {
                queue: Mutex::new(WriterQueue::default()),
                condvar: Condvar::new(),
                conn: Mutex::new(Some(writer_conn)),
            });

            // Pre-open WAL reader and search connections on the calling thread so open errors are
            // returned synchronously; they stay warm in memory and drain on demand via the Windows
            // process default thread pool with zero idle OS threads.
            let (readers, search) = if let Some(path) = db_path.as_deref() {
                let mut reader_conns = Vec::with_capacity(WAL_READER_THREADS);

                for _ in 0..WAL_READER_THREADS {
                    reader_conns.push(SqliteConn::open_readonly(path)?);
                }

                let search_conn = SqliteConn::open_readonly(path)?;
                let interrupt_handle = search_conn.raw().get_interrupt_handle();

                let readers = Arc::new(ReaderChannel {
                    queue: Mutex::new(ReaderQueue {
                        jobs: VecDeque::new(),
                        idle_conns: reader_conns,
                        active_workers: 0,
                        shutdown_requested: false,
                    }),
                    condvar: Condvar::new(),
                });

                let search = Arc::new(SearchChannel {
                    slot: Mutex::new(SearchSlot {
                        pending: None,
                        shutdown_requested: false,
                        conn: Some(search_conn),
                        draining: false,
                    }),
                    condvar: Condvar::new(),
                    interrupt_handle,
                    in_flight: AtomicBool::new(false),
                });

                (Some(readers), Some(search))
            } else {
                (None, None)
            };

            let exit_tracker = Arc::new(WorkerExitTracker::default());

            Ok(Self {
                inner: Arc::new(DatabaseInner {
                    db_path,
                    writer,
                    readers,
                    search,
                    exit_tracker,
                }),
            })
        }

        #[cfg(not(target_os = "windows"))]
        {
            let writer = Arc::new(WriterChannel {
                queue: Mutex::new(WriterQueue::default()),
                condvar: Condvar::new(),
            });
            let mut threads = Vec::new();

            // Pre-open WAL reader and search connections on the calling thread so open errors are
            // returned synchronously instead of failing silently inside spawned threads.
            let (readers, reader_conns, search, search_conn) =
                if let Some(path) = db_path.as_deref() {
                    let mut reader_conns = Vec::with_capacity(WAL_READER_THREADS);

                    for _ in 0..WAL_READER_THREADS {
                        reader_conns.push(SqliteConn::open_readonly(path)?);
                    }

                    let search_conn = SqliteConn::open_readonly(path)?;
                    let interrupt_handle = search_conn.raw().get_interrupt_handle();
                    let readers = Arc::new(ReaderChannel {
                        queue: Mutex::new(ReaderQueue::default()),
                        condvar: Condvar::new(),
                    });

                    let search = Arc::new(SearchChannel {
                        slot: Mutex::new(SearchSlot::default()),
                        condvar: Condvar::new(),
                        interrupt_handle,
                        in_flight: AtomicBool::new(false),
                    });

                    (Some(readers), reader_conns, Some(search), Some(search_conn))
                } else {
                    (None, Vec::new(), None, None)
                };

            let exit_tracker = Arc::new(WorkerExitTracker::default());
            let writer_channel = Arc::clone(&writer);
            let writer_exit = exit_tracker.acquire_guard();

            threads.push(
                thread::Builder::new()
                    .name("nmd-db-writer".to_string())
                    .spawn(move || {
                        let _exit_guard = writer_exit;
                        run_writer_loop(writer_conn, writer_channel);
                    })
                    .map_err(StorageError::Io)?,
            );

            if let Some(reader_channel) = &readers {
                for (index, reader_conn) in reader_conns.into_iter().enumerate() {
                    let channel = Arc::clone(reader_channel);
                    let reader_exit = exit_tracker.acquire_guard();

                    threads.push(
                        thread::Builder::new()
                            .name(format!("nmd-db-reader-{index}"))
                            .spawn(move || {
                                let _exit_guard = reader_exit;
                                run_reader_loop(reader_conn, channel);
                            })
                            .map_err(StorageError::Io)?,
                    );
                }
            }

            if let (Some(search_channel), Some(search_conn)) = (&search, search_conn) {
                let channel = Arc::clone(search_channel);
                let search_exit = exit_tracker.acquire_guard();

                threads.push(
                    thread::Builder::new()
                        .name("nmd-db-search".to_string())
                        .spawn(move || {
                            let _exit_guard = search_exit;
                            run_search_loop(search_conn, channel);
                        })
                        .map_err(StorageError::Io)?,
                );
            }

            Ok(Self {
                inner: Arc::new(DatabaseInner {
                    db_path,
                    writer,
                    readers,
                    search,
                    exit_tracker,
                    threads: Mutex::new(threads),
                }),
            })
        }
    }
}

impl Drop for DatabaseInner {
    fn drop(&mut self) {
        #[cfg(target_os = "windows")]
        {
            if let Some(readers) = &self.readers {
                let idle_conns = {
                    let mut queue = readers.queue.lock();
                    queue.shutdown_requested = true;
                    mem::take(&mut queue.idle_conns)
                };

                drop(idle_conns);

                let mut queue = readers.queue.lock();

                while queue.active_workers > 0 {
                    readers.condvar.wait(&mut queue);
                }
            }

            if let Some(search) = &self.search {
                let idle_conn = {
                    let mut slot = search.slot.lock();
                    slot.shutdown_requested = true;
                    slot.pending = None;
                    let conn = slot.conn.take();
                    search.interrupt_handle.interrupt();
                    conn
                };

                drop(idle_conn);

                let mut slot = search.slot.lock();

                while slot.draining {
                    search.condvar.wait(&mut slot);
                }
            }

            let needs_inline_drain = {
                let mut queue = self.writer.queue.lock();
                queue.shutdown_requested = true;

                while queue.draining {
                    self.writer.condvar.wait(&mut queue);
                }

                if queue.closed {
                    false
                } else {
                    queue.draining = true;
                    true
                }
            };

            if needs_inline_drain {
                run_writer_pool_drain(&self.writer);
            }
        }

        #[cfg(not(target_os = "windows"))]
        {
            {
                let mut queue = self.writer.queue.lock();
                queue.shutdown_requested = true;
                self.writer.condvar.notify_all();
            }

            if let Some(readers) = &self.readers {
                let mut queue = readers.queue.lock();
                queue.shutdown_requested = true;
                readers.condvar.notify_all();
            }

            if let Some(search) = &self.search {
                let mut slot = search.slot.lock();
                slot.shutdown_requested = true;
                slot.pending = None;
                search.interrupt_handle.interrupt();
                search.condvar.notify_all();
            }

            let handles = mem::take(&mut *self.threads.lock());

            for handle in handles {
                let _ = handle.join();
            }
        }
    }
}

#[cfg(target_os = "windows")]
fn schedule_writer_drain(channel: &Arc<WriterChannel>, exit_tracker: &Arc<WorkerExitTracker>) {
    let task_channel = Arc::clone(channel);
    let exit_guard = exit_tracker.acquire_guard();

    if let Err(err) =
        WindowsThreadPool::process_default().submit(ThreadPoolPriority::Low, true, move || {
            let _exit_guard = exit_guard;
            run_writer_pool_drain(&task_channel);
        })
    {
        error!(%err, "failed to submit database writer drain to Windows thread pool");
        let mut queue = channel.queue.lock();
        queue.draining = false;
        channel.condvar.notify_all();
    }
}

#[cfg(target_os = "windows")]
fn run_writer_pool_drain(channel: &WriterChannel) {
    struct WriterDrainGuard<'a> {
        channel: &'a WriterChannel,
        completed: bool,
    }

    impl Drop for WriterDrainGuard<'_> {
        fn drop(&mut self) {
            if !self.completed {
                let mut queue = self.channel.queue.lock();
                queue.draining = false;
                self.channel.condvar.notify_all();
            }
        }
    }

    let mut drain_guard = WriterDrainGuard {
        channel,
        completed: false,
    };
    let mut conn_guard = channel.conn.lock();

    loop {
        let mut ordered_batch = Vec::new();
        let mut coalesced_batch = Vec::new();
        let mut should_finalize = false;
        let mut should_yield = false;

        {
            let mut queue = channel.queue.lock();

            while ordered_batch.len() < WRITER_ORDERED_BATCH_LIMIT {
                let Some(job) = queue.ordered.pop_front() else {
                    break;
                };

                let is_flush = matches!(job, WriterJob::Flush { .. });
                ordered_batch.push(job);

                if is_flush {
                    break;
                }
            }

            let needs_coalesced_drain = ordered_batch.is_empty()
                || matches!(ordered_batch.last(), Some(WriterJob::Flush { .. }))
                || queue.shutdown_requested;

            if needs_coalesced_drain && !queue.coalesced_order.is_empty() {
                drain_coalesced_queue(&mut queue, &mut coalesced_batch);
            }

            if ordered_batch.is_empty() && coalesced_batch.is_empty() {
                if queue.shutdown_requested {
                    queue.closed = true;
                    should_finalize = true;
                } else {
                    queue.draining = false;
                    drain_guard.completed = true;
                    channel.condvar.notify_all();
                    should_yield = true;
                }
            }
        }

        if should_yield {
            break;
        }

        if let Some(conn) = conn_guard.as_mut() {
            execute_writer_batch(conn, ordered_batch, coalesced_batch);
        }

        if should_finalize {
            let mut final_coalesced = Vec::new();

            {
                let mut queue = channel.queue.lock();
                drain_coalesced_queue(&mut queue, &mut final_coalesced);
                queue.closed = true;
            }

            if let Some(mut conn) = conn_guard.take() {
                if !final_coalesced.is_empty() {
                    execute_coalesced_batch(&mut conn, final_coalesced);
                }
                conn.checkpoint_truncate();
                drop(conn);
            }

            drop(conn_guard);

            let mut queue = channel.queue.lock();
            queue.draining = false;
            drain_guard.completed = true;
            channel.condvar.notify_all();

            break;
        }
    }
}

#[cfg(target_os = "windows")]
struct ReaderDrainTask {
    conn: SqliteConn,
    channel: Arc<ReaderChannel>,
    _exit_guard: WorkerExitGuard,
}

#[cfg(target_os = "windows")]
impl RawPoolTask for ReaderDrainTask {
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
            conn,
            channel,
            _exit_guard,
        } = self;
        run_reader_pool_drain(conn, &channel);
    }
}

#[cfg(target_os = "windows")]
fn schedule_reader_drain(
    conn: SqliteConn,
    channel: &Arc<ReaderChannel>,
    exit_tracker: &Arc<WorkerExitTracker>,
) {
    let task = ReaderDrainTask {
        conn,
        channel: Arc::clone(channel),
        _exit_guard: exit_tracker.acquire_guard(),
    };

    if let Err((err, task)) =
        WindowsThreadPool::process_default().submit_raw(ThreadPoolPriority::Low, true, task)
    {
        error!(%err, "failed to submit database reader drain to Windows thread pool");

        let ReaderDrainTask {
            conn,
            channel,
            _exit_guard,
        } = task;

        let conn_to_drop = {
            let mut queue = channel.queue.lock();

            let to_drop = if queue.shutdown_requested {
                Some(conn)
            } else {
                queue.idle_conns.push(conn);
                None
            };

            queue.active_workers = queue.active_workers.saturating_sub(1);

            if queue.active_workers == 0 {
                channel.condvar.notify_all();
            }

            to_drop
        };

        drop(conn_to_drop);
    }
}

#[cfg(target_os = "windows")]
fn run_reader_pool_drain(conn: SqliteConn, channel: &ReaderChannel) {
    struct ReaderDrainGuard<'a> {
        channel: &'a ReaderChannel,
        conn: Option<SqliteConn>,
        completed: bool,
    }

    impl Drop for ReaderDrainGuard<'_> {
        fn drop(&mut self) {
            if self.completed {
                return;
            }

            let conn = self.conn.take();

            let conn_to_drop = {
                let mut queue = self.channel.queue.lock();

                let to_drop = if queue.shutdown_requested {
                    conn
                } else {
                    if let Some(conn) = conn {
                        queue.idle_conns.push(conn);
                    }
                    None
                };

                queue.active_workers = queue.active_workers.saturating_sub(1);

                if queue.active_workers == 0 {
                    self.channel.condvar.notify_all();
                }

                to_drop
            };

            drop(conn_to_drop);
        }
    }

    let mut guard = ReaderDrainGuard {
        channel,
        conn: Some(conn),
        completed: false,
    };

    loop {
        let job = {
            let mut queue = channel.queue.lock();

            if let Some(job) = queue.jobs.pop_front() {
                job
            } else {
                // Return or drop `conn` and decrement `active_workers` under the same lock
                // acquisition that observed `jobs.is_empty()` so no newly queued read can strand.
                let conn = guard.conn.take();

                let conn_to_drop = if queue.shutdown_requested {
                    conn
                } else {
                    if let Some(conn) = conn {
                        queue.idle_conns.push(conn);
                    }
                    None
                };

                queue.active_workers = queue.active_workers.saturating_sub(1);
                guard.completed = true;

                if queue.active_workers == 0 {
                    channel.condvar.notify_all();
                }

                drop(queue);
                drop(conn_to_drop);

                return;
            }
        };

        if let Some(conn) = guard.conn.as_ref()
            && catch_unwind(AssertUnwindSafe(|| job(conn))).is_err()
        {
            error!("panic inside Database::read closure");
        }
    }
}

#[cfg(target_os = "windows")]
struct SearchDrainTask {
    conn: SqliteConn,
    channel: Arc<SearchChannel>,
    _exit_guard: WorkerExitGuard,
}

#[cfg(target_os = "windows")]
impl RawPoolTask for SearchDrainTask {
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
            conn,
            channel,
            _exit_guard,
        } = self;
        run_search_pool_drain(conn, &channel);
    }
}

#[cfg(target_os = "windows")]
fn schedule_search_drain(
    conn: SqliteConn,
    channel: &Arc<SearchChannel>,
    exit_tracker: &Arc<WorkerExitTracker>,
) {
    let task = SearchDrainTask {
        conn,
        channel: Arc::clone(channel),
        _exit_guard: exit_tracker.acquire_guard(),
    };

    if let Err((err, task)) =
        WindowsThreadPool::process_default().submit_raw(ThreadPoolPriority::Low, true, task)
    {
        error!(%err, "failed to submit database search drain to Windows thread pool");

        let SearchDrainTask {
            conn,
            channel,
            _exit_guard,
        } = task;

        let conn_to_drop = {
            let mut slot = channel.slot.lock();

            let to_drop = if slot.shutdown_requested {
                Some(conn)
            } else {
                slot.conn = Some(conn);
                None
            };

            slot.draining = false;
            channel.condvar.notify_all();

            to_drop
        };

        drop(conn_to_drop);
    }
}

#[cfg(target_os = "windows")]
fn run_search_pool_drain(conn: SqliteConn, channel: &SearchChannel) {
    struct SearchDrainGuard<'a> {
        channel: &'a SearchChannel,
        conn: Option<SqliteConn>,
        completed: bool,
    }

    impl Drop for SearchDrainGuard<'_> {
        fn drop(&mut self) {
            if self.completed {
                return;
            }

            let conn = self.conn.take();

            let conn_to_drop = {
                let mut slot = self.channel.slot.lock();

                let to_drop = if slot.shutdown_requested {
                    conn
                } else {
                    slot.conn = conn;
                    None
                };

                slot.draining = false;
                self.channel.condvar.notify_all();

                to_drop
            };

            drop(conn_to_drop);
        }
    }

    let mut guard = SearchDrainGuard {
        channel,
        conn: Some(conn),
        completed: false,
    };

    loop {
        let request = {
            let mut slot = channel.slot.lock();

            if slot.shutdown_requested {
                slot.pending = None;
                let conn_to_drop = guard.conn.take();
                slot.draining = false;
                guard.completed = true;
                channel.condvar.notify_all();
                drop(slot);
                drop(conn_to_drop);

                return;
            }

            if let Some(request) = slot.pending.take() {
                request
            } else {
                // Return `conn` and clear `draining` under the same lock acquisition that
                // observed `slot.pending.is_none()` so no search request can strand.
                slot.conn = guard.conn.take();
                slot.draining = false;
                guard.completed = true;
                channel.condvar.notify_all();
                return;
            }
        };

        if let Some(conn) = guard.conn.as_ref() {
            execute_search_request(conn, channel, request);
        }
    }
}

fn execute_writer_batch(
    conn: &mut SqliteConn,
    ordered_batch: Vec<WriterJob>,
    coalesced_batch: Vec<(CoalesceKey, BoxedCoalescedJob)>,
) {
    let mut pending_flush: Option<(bool, oneshot::Sender<()>)> = None;

    for job in ordered_batch {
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

    if !coalesced_batch.is_empty() {
        execute_coalesced_batch(conn, coalesced_batch);
    }

    if let Some((checkpoint, ack)) = pending_flush {
        if checkpoint {
            conn.checkpoint_truncate();
        }
        let _ = ack.send(());
    }
}

fn execute_search_request(conn: &SqliteConn, channel: &SearchChannel, request: SearchRequest) {
    struct InFlightGuard<'a>(&'a AtomicBool);

    impl Drop for InFlightGuard<'_> {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Release);
        }
    }

    channel.in_flight.store(true, Ordering::Release);
    let _in_flight_guard = InFlightGuard(&channel.in_flight);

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

#[cfg(not(target_os = "windows"))]
fn run_writer_loop(mut conn: SqliteConn, channel: Arc<WriterChannel>) {
    loop {
        let mut ordered_batch = Vec::new();
        let mut coalesced_batch = Vec::new();
        let mut should_exit = false;

        {
            let mut queue = channel.queue.lock();

            while queue.ordered.is_empty()
                && queue.coalesced_order.is_empty()
                && !queue.shutdown_requested
            {
                channel.condvar.wait(&mut queue);
            }

            while ordered_batch.len() < WRITER_ORDERED_BATCH_LIMIT {
                let Some(job) = queue.ordered.pop_front() else {
                    break;
                };

                let is_flush = matches!(job, WriterJob::Flush { .. });
                ordered_batch.push(job);

                if is_flush {
                    break;
                }
            }

            let needs_coalesced_drain = ordered_batch.is_empty()
                || matches!(ordered_batch.last(), Some(WriterJob::Flush { .. }))
                || queue.shutdown_requested;

            if needs_coalesced_drain && !queue.coalesced_order.is_empty() {
                drain_coalesced_queue(&mut queue, &mut coalesced_batch);
            }

            if queue.shutdown_requested
                && queue.ordered.is_empty()
                && queue.coalesced_order.is_empty()
            {
                should_exit = true;
            }
        }

        execute_writer_batch(&mut conn, ordered_batch, coalesced_batch);

        if should_exit {
            // Drain any last coalesced jobs submitted just before shutdown_requested was set.
            let mut final_coalesced = Vec::new();

            {
                let mut queue = channel.queue.lock();
                drain_coalesced_queue(&mut queue, &mut final_coalesced);
                queue.closed = true;
            }

            if !final_coalesced.is_empty() {
                execute_coalesced_batch(&mut conn, final_coalesced);
            }

            conn.checkpoint_truncate();

            break;
        }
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

#[cfg(not(target_os = "windows"))]
fn run_reader_loop(conn: SqliteConn, channel: Arc<ReaderChannel>) {
    loop {
        let job = {
            let mut queue = channel.queue.lock();

            while queue.jobs.is_empty() && !queue.shutdown_requested {
                channel.condvar.wait(&mut queue);
            }

            if let Some(job) = queue.jobs.pop_front() {
                job
            } else if queue.shutdown_requested {
                break;
            } else {
                continue;
            }
        };

        if catch_unwind(AssertUnwindSafe(|| job(&conn))).is_err() {
            error!("panic inside Database::read closure");
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn run_search_loop(conn: SqliteConn, channel: Arc<SearchChannel>) {
    loop {
        let request = {
            let mut slot = channel.slot.lock();

            while slot.pending.is_none() && !slot.shutdown_requested {
                channel.condvar.wait(&mut slot);
            }

            if slot.shutdown_requested {
                break;
            }

            slot.pending.take()
        };

        let Some(request) = request else {
            continue;
        };

        execute_search_request(&conn, &channel, request);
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

        // Give the writer thread a moment to enter the slow transaction.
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
}
