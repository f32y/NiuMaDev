use std::time::SystemTime;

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

/// One finished command block stored in `BlockStore`.
#[derive(Clone, Debug)]
pub struct BlockEntry {
    pub seq: u64,
    pub handle: BlockHandle,
    pub rows: usize,
    pub meta: BlockMeta,
    pub placements: Vec<BlockPlacement>,
}

/// Incremental state updates emitted from `Termio` to `BlockStore`.
#[derive(Clone, Debug)]
pub enum BlockEvent {
    Frozen {
        entry: BlockEntry,
    },
    Synced {
        live: Vec<(BlockHandle, usize, Vec<BlockPlacement>)>,
        total_bytes: usize,
    },
    HistoryCleared,
}

/// Metadata catalog of finished command blocks backed by `libghostty-vt`'s
/// native `BlockSet`. Actual cell storage remains inside the VT engine and is
/// read lock-free via `BlockReader`.
#[derive(Clone, Debug, Default)]
pub struct BlockStore {
    entries: Vec<BlockEntry>,
    evicted_items: u64,
    history_epoch: u64,
    total_bytes: usize,
    active_command: Option<CommandStart>,
}

impl BlockStore {
    pub fn entries(&self) -> &[BlockEntry] {
        &self.entries
    }

    pub fn find_by_id(&self, block_id: u64) -> Option<&BlockEntry> {
        self.entries
            .iter()
            .find(|entry| entry.handle.id == block_id)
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

    pub fn set_active_command(&mut self, command: Option<CommandStart>) {
        self.active_command = command;
    }

    pub fn apply(&mut self, events: impl IntoIterator<Item = BlockEvent>) {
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
                        .map(|(handle, rows, placements)| (handle.id, (handle, rows, placements)))
                        .collect();

                    let evicted = &mut self.evicted_items;

                    self.entries
                        .retain_mut(|entry| match by_id.get(&entry.handle.id) {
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
