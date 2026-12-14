use std::mem;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::SystemTime;

use parking_lot::Mutex;
use rustc_hash::FxHashMap;

use crate::ghostty::{BlockHandle, BlockPlacement};
use crate::osc133::CommandStart;

/// Command metadata attached to a frozen block (latched at `;C` and `;D`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BlockMeta {
    pub command: Option<String>,
    pub cwd: Option<String>,
    pub exit_code: Option<i32>,
    pub started_at: Option<SystemTime>,
    pub ended_at: Option<SystemTime>,
}

/// One finished command block stored in the block catalog.
#[derive(Clone, Debug)]
pub struct BlockEntry {
    pub seq: u64,
    pub handle: BlockHandle,
    pub rows: usize,
    pub meta: BlockMeta,
    pub placements: Vec<BlockPlacement>,
}

/// Incremental state updates applied inside `Termio` to its private `BlockStore`.
#[derive(Clone, Debug)]
pub(crate) enum BlockEvent {
    Frozen {
        entry: BlockEntry,
    },
    Synced {
        live: Vec<(BlockHandle, usize, Vec<BlockPlacement>)>,
        total_bytes: usize,
    },
    HistoryCleared,
}

/// Immutable published snapshot of finished command block metadata.
///
/// Mirrors `PublishedFrame`: `Termio` mutates its private `BlockStore` without locking and
/// publishes fresh `Arc<BlockSnapshot>` values only when block state changes. UI `paint()`
/// loads snapshots in O(1) without blocking `Termio`.
#[derive(Clone, Debug)]
pub struct BlockSnapshot {
    entries: Arc<[BlockEntry]>,
    evicted_items: u64,
    history_epoch: u64,
    total_bytes: usize,
    active_command: Option<CommandStart>,
}

impl Default for BlockSnapshot {
    fn default() -> Self {
        Self {
            entries: Arc::from([]),
            evicted_items: 0,
            history_epoch: 0,
            total_bytes: 0,
            active_command: None,
        }
    }
}

impl BlockSnapshot {
    pub fn entries(&self) -> &[BlockEntry] {
        &self.entries
    }

    pub fn find_by_id(&self, block_id: u64) -> Option<&BlockEntry> {
        self.entries
            .iter()
            .find(|entry| entry.handle.id() == block_id)
    }

    pub fn evicted_items(&self) -> u64 {
        self.evicted_items
    }

    pub fn history_epoch(&self) -> u64 {
        self.history_epoch
    }

    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    pub fn active_command(&self) -> Option<&CommandStart> {
        self.active_command.as_ref()
    }

    /// Estimates Rust-side metadata heap bytes held for frozen block descriptors.
    pub fn metadata_heap_bytes(&self) -> usize {
        let slice_bytes = self.entries.len() * mem::size_of::<BlockEntry>();

        let entries_bytes: usize = self
            .entries
            .iter()
            .map(|entry| {
                let cmd = entry.meta.command.as_ref().map_or(0, String::capacity);
                let cwd = entry.meta.cwd.as_ref().map_or(0, String::capacity);
                let placements = entry.placements.capacity() * mem::size_of::<BlockPlacement>();

                cmd + cwd + placements
            })
            .sum();

        let active_cmd = self.active_command.as_ref().map_or(0, |cmd| {
            cmd.command.as_ref().map_or(0, String::capacity)
                + cmd.cwd.as_ref().map_or(0, |cwd| cwd.capacity())
        });

        slice_bytes + entries_bytes + active_cmd
    }
}

/// Single-slot O(1) snapshot publication channel for command block metadata (mirrors `FrameStore`).
pub(crate) struct BlockSnapshotStore {
    current: Mutex<Arc<BlockSnapshot>>,
    total_bytes: AtomicUsize,
}

impl Default for BlockSnapshotStore {
    fn default() -> Self {
        Self::new()
    }
}

impl BlockSnapshotStore {
    pub(crate) fn new() -> Self {
        Self {
            current: Mutex::new(Arc::new(BlockSnapshot::default())),
            total_bytes: AtomicUsize::new(0),
        }
    }

    pub(crate) fn load(&self) -> Arc<BlockSnapshot> {
        Arc::clone(&self.current.lock())
    }

    pub(crate) fn total_bytes(&self) -> usize {
        self.total_bytes.load(Ordering::Relaxed)
    }

    pub(crate) fn publish(&self, snapshot: Arc<BlockSnapshot>) {
        self.total_bytes
            .store(snapshot.total_bytes, Ordering::Relaxed);

        let previous = mem::replace(&mut *self.current.lock(), snapshot);

        drop(previous);
    }
}

/// Private mutable metadata catalog owned exclusively by `Termio`.
#[derive(Clone, Debug, Default)]
pub(crate) struct BlockStore {
    entries: Vec<BlockEntry>,
    evicted_items: u64,
    history_epoch: u64,
    total_bytes: usize,
    active_command: Option<CommandStart>,
}

impl BlockStore {
    pub(crate) fn snapshot(&self) -> Arc<BlockSnapshot> {
        Arc::new(BlockSnapshot {
            entries: Arc::from(self.entries.as_slice()),
            evicted_items: self.evicted_items,
            history_epoch: self.history_epoch,
            total_bytes: self.total_bytes,
            active_command: self.active_command.clone(),
        })
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(crate) fn history_epoch(&self) -> u64 {
        self.history_epoch
    }

    pub(crate) fn set_active_command(&mut self, command: Option<CommandStart>) {
        self.active_command = command;
    }

    pub(crate) fn apply(&mut self, events: impl IntoIterator<Item = BlockEvent>) {
        for event in events {
            match event {
                BlockEvent::Frozen { entry } => {
                    self.entries.push(entry);

                    self.active_command = None;
                    self.history_epoch = self.history_epoch.wrapping_add(1);
                }
                BlockEvent::Synced { live, total_bytes } => {
                    let by_id: FxHashMap<u64, (BlockHandle, usize, Vec<BlockPlacement>)> = live
                        .into_iter()
                        .map(|(handle, rows, placements)| (handle.id(), (handle, rows, placements)))
                        .collect();

                    let evicted = &mut self.evicted_items;

                    self.entries
                        .retain_mut(|entry| match by_id.get(&entry.handle.id()) {
                            Some((fresh, rows, placements)) => {
                                entry.handle = *fresh;
                                entry.rows = *rows;
                                entry.placements = placements.clone();

                                true
                            }
                            None => {
                                *evicted += 1;

                                false
                            }
                        });

                    self.total_bytes = total_bytes;
                }
                BlockEvent::HistoryCleared => {
                    self.entries.clear();

                    self.total_bytes = 0;
                    self.history_epoch = self.history_epoch.wrapping_add(1);
                }
            }
        }
    }
}
