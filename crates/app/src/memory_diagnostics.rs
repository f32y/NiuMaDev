//! Per-tab memory aggregation combining backend heap estimates, GPUI view caches,
//! `libghostty-vt` native counters, and cross-platform external child process trees.

use std::collections::{HashMap, HashSet};
use std::mem::size_of_val;

use gpui::App;
use nmd_base::id::{ChatId, TerminalId, WorkspaceId};
use nmd_chat::agent_client::{OwnedProcessTree, ProcessOwnership};
use nmd_chat_ui::{highlight_cache_stats, image_cache_memory_bytes, mermaid_cache_memory_bytes};
use nmd_platform::memory::{ProcessMemoryEntry, read_pids_memory, read_process_memory};
use nmd_storage::records::TerminalPlacement;
use nmd_terminal::TerminalMemoryStats;
use nmd_terminal_ui::TerminalPaneMemoryStats;

use crate::app_runtime::AppRuntime;
use crate::app_state::AppState;
use crate::views::WorkspaceView;

/// Identifies whether a memory panel row represents a Chat tab or a standalone Terminal tab.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum TabMemoryKind {
    Chat(ChatId),
    Terminal(TerminalId),
}

impl TabMemoryKind {
    pub(crate) fn stable_key(&self) -> String {
        match self {
            Self::Chat(id) => format!("chat:{}", id.as_str()),
            Self::Terminal(id) => format!("term:{}", id.as_str()),
        }
    }
}

/// Lifecycle state shown for each tab in the memory table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TabMemoryStatus {
    Active,
    Background,
    Hibernated,
}

/// One shared agent process pool (such as Codex or DSH app-server) referenced by one or more tabs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SharedProcessPoolMemory {
    pub(crate) pool_key: String,
    pub(crate) label: String,
    pub(crate) processes: Vec<ProcessMemoryEntry>,
    pub(crate) total_bytes: u64,
    pub(crate) tab_count: usize,
}

/// Process-wide UI caches shared across all tabs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SharedUiCachesMemory {
    pub(crate) image_cache_bytes: u64,
    pub(crate) mermaid_cache_bytes: u64,
    pub(crate) highlight_cache_bytes: u64,
}

impl SharedUiCachesMemory {
    pub(crate) fn total_bytes(&self) -> u64 {
        self.image_cache_bytes
            .saturating_add(self.mermaid_cache_bytes)
            .saturating_add(self.highlight_cache_bytes)
    }
}

/// Complete memory breakdown for one workspace tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TabMemoryRow {
    pub(crate) kind: TabMemoryKind,
    pub(crate) title: String,
    pub(crate) workspace_name: String,
    pub(crate) status: TabMemoryStatus,
    pub(crate) has_drawer_terminal: bool,
    pub(crate) internal_bytes: u64,
    pub(crate) chat_ui_bytes: u64,
    pub(crate) terminal_history_bytes: u64,
    pub(crate) terminal_block_bytes: u64,
    pub(crate) terminal_block_count: usize,
    pub(crate) external_process_bytes: u64,
    pub(crate) external_processes: Vec<ProcessMemoryEntry>,
    pub(crate) shared_pool_labels: Vec<String>,
}

impl TabMemoryRow {
    pub(crate) fn in_app_bytes(&self) -> u64 {
        self.internal_bytes
            .saturating_add(self.chat_ui_bytes)
            .saturating_add(self.terminal_history_bytes)
            .saturating_add(self.terminal_block_bytes)
    }

    pub(crate) fn total_bytes(&self) -> u64 {
        self.in_app_bytes()
            .saturating_add(self.external_process_bytes)
    }
}

/// Complete point-in-time snapshot rendered by Settings -> Diagnostics -> Memory Usage.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct TabMemorySnapshot {
    pub(crate) main_process_rss_bytes: Option<u64>,
    pub(crate) tabs: Vec<TabMemoryRow>,
    pub(crate) shared_pools: Vec<SharedProcessPoolMemory>,
    pub(crate) shared_ui_caches: SharedUiCachesMemory,
    pub(crate) total_tab_in_app_bytes: u64,
    pub(crate) total_external_process_bytes: u64,
    pub(crate) total_external_process_count: usize,
}

impl TabMemorySnapshot {
    pub(crate) fn total_combined_bytes(&self) -> Option<u64> {
        self.main_process_rss_bytes
            .map(|rss| rss.saturating_add(self.total_external_process_bytes))
    }

    /// Approximate main-process RSS outside tab data and shared UI caches (GPUI, allocator, runtime).
    pub(crate) fn framework_and_other_bytes(&self) -> Option<u64> {
        let rss = self.main_process_rss_bytes?;

        let attributed = self
            .total_tab_in_app_bytes
            .saturating_add(self.shared_ui_caches.total_bytes());

        Some(rss.saturating_sub(attributed))
    }
}

/// UI-thread cache estimates captured from `WorkspaceView` before background sampling.
#[derive(Clone, Debug, Default)]
pub(crate) struct WorkspaceUiMemorySnapshot {
    pub(crate) chat_ui_bytes: HashMap<ChatId, usize>,
    pub(crate) terminal_ui_stats: HashMap<TerminalId, TerminalPaneMemoryStats>,
}

/// Catalog entry for one chat tab captured on the GPUI main thread.
#[derive(Clone, Debug)]
struct ChatTabInput {
    id: ChatId,
    workspace_id: WorkspaceId,
    title: String,
    hibernated: bool,
    is_active: bool,
    summary_bytes: usize,
    ui_bytes: usize,
}

/// Catalog entry for one terminal (either standalone tab or chat drawer) captured on the main thread.
#[derive(Clone, Debug)]
struct TerminalTabInput {
    id: TerminalId,
    workspace_id: WorkspaceId,
    placement: TerminalPlacement,
    title: String,
    hibernated: bool,
    is_active: bool,
    summary_bytes: usize,
    ui_stats: TerminalPaneMemoryStats,
}

/// Main-thread inputs handed to the background blocking worker for OS process & runtime sampling.
#[derive(Clone, Debug)]
pub(crate) struct MainThreadMemoryInput {
    workspace_names: HashMap<WorkspaceId, String>,
    chats: Vec<ChatTabInput>,
    terminals: Vec<TerminalTabInput>,
    shared_ui_caches: SharedUiCachesMemory,
}

/// Captures tab metadata and GPUI view cache sizes on the main thread in O(tabs).
pub(crate) fn capture_main_thread_inputs(
    store: &AppState,
    workspace: Option<&WorkspaceView>,
    cx: &App,
) -> MainThreadMemoryInput {
    let ui_snapshot = workspace
        .map(|view| view.collect_ui_memory_snapshot(cx))
        .unwrap_or_default();

    let workspace_names: HashMap<WorkspaceId, String> = store
        .workspaces()
        .iter()
        .map(|ws| (ws.id.clone(), ws.name.clone()))
        .collect();

    let active_chat_id = store.active_chat_id().cloned();
    let active_terminal_id = store.active_terminal().map(|term| term.id.clone());

    let chats = store
        .chats()
        .iter()
        .map(|chat| {
            let summary_bytes = size_of_val(chat)
                + chat.title.capacity()
                + chat.cwd.capacity()
                + chat.last_mode_id.as_ref().map_or(0, String::capacity)
                + chat.last_model_id.as_ref().map_or(0, String::capacity)
                + chat.last_thought_level.as_ref().map_or(0, String::capacity);

            ChatTabInput {
                id: chat.chat_id.clone(),
                workspace_id: chat.workspace_id.clone(),
                title: chat.title.clone(),
                hibernated: chat.hibernated,
                is_active: active_chat_id.as_ref() == Some(&chat.chat_id),
                summary_bytes,
                ui_bytes: ui_snapshot
                    .chat_ui_bytes
                    .get(&chat.chat_id)
                    .copied()
                    .unwrap_or(0),
            }
        })
        .collect();

    let terminals = store
        .terminals()
        .iter()
        .map(|term| {
            let display_title = term
                .custom_title
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(&term.title)
                .to_string();

            let summary_bytes = size_of_val(term)
                + term.cwd.capacity()
                + term.shell.capacity()
                + term.title.capacity()
                + term.custom_title.as_ref().map_or(0, String::capacity);

            TerminalTabInput {
                id: term.id.clone(),
                workspace_id: term.workspace_id.clone(),
                placement: term.placement.clone(),
                title: display_title,
                hibernated: term.hibernated,
                is_active: active_terminal_id.as_ref() == Some(&term.id),
                summary_bytes,
                ui_stats: ui_snapshot
                    .terminal_ui_stats
                    .get(&term.id)
                    .copied()
                    .unwrap_or_default(),
            }
        })
        .collect();

    let shared_ui_caches = SharedUiCachesMemory {
        image_cache_bytes: image_cache_memory_bytes() as u64,
        mermaid_cache_bytes: mermaid_cache_memory_bytes() as u64,
        highlight_cache_bytes: highlight_cache_stats().total_bytes as u64,
    };

    MainThreadMemoryInput {
        workspace_names,
        chats,
        terminals,
        shared_ui_caches,
    }
}

/// Runs on a background blocking thread: samples backend chat/terminal memory and OS process trees.
pub(crate) fn sample_tab_memory_blocking(
    runtime: &AppRuntime,
    input: MainThreadMemoryInput,
) -> TabMemorySnapshot {
    let main_process_rss_bytes = read_process_memory().map(|sample| sample.resident_bytes);

    let active_chats: HashMap<ChatId, (usize, Vec<OwnedProcessTree>)> = runtime
        .chat_runtime()
        .map(|chat_rt| {
            chat_rt
                .active_chats_snapshot()
                .into_iter()
                .map(|(id, active)| (id, (active.estimate_memory_bytes(), active.process_trees())))
                .collect()
        })
        .unwrap_or_default();

    let live_terminals: HashMap<TerminalId, (TerminalMemoryStats, Vec<u32>)> = runtime
        .terminal_registry()
        .map(|registry| {
            registry
                .sessions_snapshot()
                .into_iter()
                .map(|(id, session)| {
                    let stats = session.memory_stats();

                    let pids = session
                        .process_tracker()
                        .map(|tracker| tracker.pids())
                        .unwrap_or_default();

                    (id, (stats, pids))
                })
                .collect()
        })
        .unwrap_or_default();

    build_snapshot_from_samples(
        main_process_rss_bytes,
        input,
        active_chats,
        live_terminals,
        read_pids_memory,
    )
}

fn build_snapshot_from_samples(
    main_process_rss_bytes: Option<u64>,
    input: MainThreadMemoryInput,
    active_chats: HashMap<ChatId, (usize, Vec<OwnedProcessTree>)>,
    live_terminals: HashMap<TerminalId, (TerminalMemoryStats, Vec<u32>)>,
    query_pids: impl FnOnce(&[u32]) -> Vec<ProcessMemoryEntry>,
) -> TabMemorySnapshot {
    // Separate chat-attached drawer terminals so their memory rolls into their parent chat tab.
    let mut drawers_by_chat: HashMap<ChatId, Vec<TerminalTabInput>> = HashMap::new();
    let mut standalone_terminals = Vec::new();

    for term in input.terminals {
        match &term.placement {
            TerminalPlacement::ChatDrawer { chat_id, .. } => {
                drawers_by_chat
                    .entry(chat_id.clone())
                    .or_default()
                    .push(term);
            }
            TerminalPlacement::WorkspaceTab => {
                standalone_terminals.push(term);
            }
        }
    }

    // Enumerate all exclusive PIDs per tab and shared-pool PIDs once, then query the OS in one batch.
    let mut all_pids: Vec<u32> = Vec::new();
    let mut chat_exclusive_pids: HashMap<ChatId, Vec<u32>> = HashMap::new();
    let mut chat_shared_pools: HashMap<ChatId, Vec<(String, String)>> = HashMap::new();
    let mut shared_pool_pids: HashMap<String, (String, HashSet<u32>, usize)> = HashMap::new();

    for chat in &input.chats {
        let mut exclusive = Vec::new();
        let mut seen_pools_for_chat = HashSet::new();

        if let Some((_, trees)) = active_chats.get(&chat.id) {
            for tree in trees {
                let pids = tree.tracker.pids();

                match &tree.ownership {
                    ProcessOwnership::Exclusive => {
                        all_pids.extend_from_slice(&pids);
                        exclusive.extend(pids);
                    }
                    ProcessOwnership::SharedPool { pool_key, label } => {
                        all_pids.extend_from_slice(&pids);

                        let entry = shared_pool_pids
                            .entry(pool_key.clone())
                            .or_insert_with(|| (label.clone(), HashSet::new(), 0));

                        entry.1.extend(pids);

                        if seen_pools_for_chat.insert(pool_key.clone()) {
                            entry.2 = entry.2.saturating_add(1);

                            chat_shared_pools
                                .entry(chat.id.clone())
                                .or_default()
                                .push((pool_key.clone(), label.clone()));
                        }
                    }
                }
            }
        }

        if let Some(drawers) = drawers_by_chat.get(&chat.id) {
            for drawer in drawers {
                if let Some((_, pids)) = live_terminals.get(&drawer.id) {
                    all_pids.extend_from_slice(pids);
                    exclusive.extend(pids.iter().copied());
                }
            }
        }

        if !exclusive.is_empty() {
            chat_exclusive_pids.insert(chat.id.clone(), exclusive);
        }
    }

    let mut term_exclusive_pids: HashMap<TerminalId, Vec<u32>> = HashMap::new();

    for term in &standalone_terminals {
        if let Some((_, pids)) = live_terminals.get(&term.id)
            && !pids.is_empty()
        {
            all_pids.extend_from_slice(pids);
            term_exclusive_pids.insert(term.id.clone(), pids.clone());
        }
    }

    let queried_entries = query_pids(&all_pids);

    let pid_map: HashMap<u32, ProcessMemoryEntry> = queried_entries
        .iter()
        .map(|entry| (entry.pid, entry.clone()))
        .collect();

    let total_external_process_bytes: u64 = queried_entries
        .iter()
        .map(|entry| entry.resident_bytes)
        .sum();

    let total_external_process_count = queried_entries.len();

    let collect_sorted_entries = |pids: &[u32]| -> (u64, Vec<ProcessMemoryEntry>) {
        let mut seen = HashSet::new();
        let mut list = Vec::new();
        let mut sum = 0u64;

        for &pid in pids {
            if seen.insert(pid)
                && let Some(entry) = pid_map.get(&pid)
            {
                sum = sum.saturating_add(entry.resident_bytes);

                list.push(entry.clone());
            }
        }

        list.sort_by(|a, b| {
            b.resident_bytes
                .cmp(&a.resident_bytes)
                .then_with(|| a.pid.cmp(&b.pid))
        });

        (sum, list)
    };

    let mut tabs = Vec::with_capacity(input.chats.len() + standalone_terminals.len());

    for chat in input.chats {
        let workspace_name = input
            .workspace_names
            .get(&chat.workspace_id)
            .cloned()
            .unwrap_or_default();

        let backend_bytes = active_chats.get(&chat.id).map_or(0, |(bytes, _)| *bytes);

        let mut internal_bytes = (chat.summary_bytes as u64).saturating_add(backend_bytes as u64);
        let mut terminal_history_bytes = 0u64;
        let mut terminal_block_bytes = 0u64;
        let mut terminal_block_count = 0usize;
        let mut has_drawer_terminal = false;

        if let Some(drawers) = drawers_by_chat.get(&chat.id) {
            has_drawer_terminal = !drawers.is_empty();

            for drawer in drawers {
                internal_bytes = internal_bytes.saturating_add(drawer.summary_bytes as u64);

                if let Some((stats, _)) = live_terminals.get(&drawer.id) {
                    internal_bytes = internal_bytes.saturating_add(stats.internal_bytes as u64);

                    terminal_history_bytes =
                        terminal_history_bytes.saturating_add(stats.history_bytes as u64);

                    terminal_block_bytes =
                        terminal_block_bytes.saturating_add(stats.block_bytes as u64);

                    terminal_block_count = terminal_block_count.saturating_add(stats.block_count);
                }

                terminal_history_bytes =
                    terminal_history_bytes.saturating_add(drawer.ui_stats.history_ui_bytes as u64);

                terminal_block_bytes =
                    terminal_block_bytes.saturating_add(drawer.ui_stats.block_ui_bytes as u64);
            }
        }

        let (external_process_bytes, external_processes) = chat_exclusive_pids
            .get(&chat.id)
            .map(|pids| collect_sorted_entries(pids))
            .unwrap_or((0, Vec::new()));

        let shared_pool_labels = chat_shared_pools
            .remove(&chat.id)
            .map(|pools| pools.into_iter().map(|(_, label)| label).collect())
            .unwrap_or_default();

        let status = if chat.hibernated {
            TabMemoryStatus::Hibernated
        } else if chat.is_active {
            TabMemoryStatus::Active
        } else {
            TabMemoryStatus::Background
        };

        tabs.push(TabMemoryRow {
            kind: TabMemoryKind::Chat(chat.id),
            title: chat.title,
            workspace_name,
            status,
            has_drawer_terminal,
            internal_bytes,
            chat_ui_bytes: chat.ui_bytes as u64,
            terminal_history_bytes,
            terminal_block_bytes,
            terminal_block_count,
            external_process_bytes,
            external_processes,
            shared_pool_labels,
        });
    }

    for term in standalone_terminals {
        let workspace_name = input
            .workspace_names
            .get(&term.workspace_id)
            .cloned()
            .unwrap_or_default();

        let (session_internal, session_history, session_blocks, block_count) = live_terminals
            .get(&term.id)
            .map_or((0, 0, 0, 0), |(stats, _)| {
                (
                    stats.internal_bytes,
                    stats.history_bytes,
                    stats.block_bytes,
                    stats.block_count,
                )
            });

        let internal_bytes = (term.summary_bytes as u64).saturating_add(session_internal as u64);

        let terminal_history_bytes =
            (session_history as u64).saturating_add(term.ui_stats.history_ui_bytes as u64);

        let terminal_block_bytes =
            (session_blocks as u64).saturating_add(term.ui_stats.block_ui_bytes as u64);

        let (external_process_bytes, external_processes) = term_exclusive_pids
            .get(&term.id)
            .map(|pids| collect_sorted_entries(pids))
            .unwrap_or((0, Vec::new()));

        let status = if term.hibernated {
            TabMemoryStatus::Hibernated
        } else if term.is_active {
            TabMemoryStatus::Active
        } else {
            TabMemoryStatus::Background
        };

        tabs.push(TabMemoryRow {
            kind: TabMemoryKind::Terminal(term.id),
            title: term.title,
            workspace_name,
            status,
            has_drawer_terminal: false,
            internal_bytes,
            chat_ui_bytes: 0,
            terminal_history_bytes,
            terminal_block_bytes,
            terminal_block_count: block_count,
            external_process_bytes,
            external_processes,
            shared_pool_labels: Vec::new(),
        });
    }

    tabs.sort_by(|a, b| {
        b.total_bytes()
            .cmp(&a.total_bytes())
            .then_with(|| a.title.cmp(&b.title))
    });

    let mut shared_pools: Vec<SharedProcessPoolMemory> = shared_pool_pids
        .into_iter()
        .map(|(pool_key, (label, pid_set, tab_count))| {
            let pids: Vec<u32> = pid_set.into_iter().collect();
            let (total_bytes, processes) = collect_sorted_entries(&pids);

            SharedProcessPoolMemory {
                pool_key,
                label,
                processes,
                total_bytes,
                tab_count,
            }
        })
        .filter(|pool| !pool.processes.is_empty() || pool.total_bytes > 0)
        .collect();

    shared_pools.sort_by(|a, b| {
        b.total_bytes
            .cmp(&a.total_bytes)
            .then_with(|| a.label.cmp(&b.label))
    });

    let total_tab_in_app_bytes: u64 = tabs
        .iter()
        .map(TabMemoryRow::in_app_bytes)
        .fold(0u64, u64::saturating_add);

    TabMemorySnapshot {
        main_process_rss_bytes,
        tabs,
        shared_pools,
        shared_ui_caches: input.shared_ui_caches,
        total_tab_in_app_bytes,
        total_external_process_bytes,
        total_external_process_count,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};

    use nmd_base::id::{ChatId, TerminalId, WorkspaceId};
    use nmd_chat::agent_client::{OwnedProcessTree, ProcessOwnership};
    use nmd_platform::ProcessTracker;
    use nmd_platform::memory::ProcessMemoryEntry;
    use nmd_storage::records::TerminalPlacement;
    use nmd_terminal::TerminalMemoryStats;
    use nmd_terminal_ui::TerminalPaneMemoryStats;

    use super::{
        ChatTabInput, MainThreadMemoryInput, SharedUiCachesMemory, TabMemoryKind, TerminalTabInput,
        build_snapshot_from_samples,
    };

    #[test]
    fn merges_chat_drawer_terminal_and_deduplicates_shared_process_pool() {
        let ws = WorkspaceId::from("ws-1");
        let chat_a = ChatId::from("chat-a");
        let chat_b = ChatId::from("chat-b");
        let drawer_a = TerminalId::from("term-drawer-a");
        let stand_t = TerminalId::from("term-standalone");

        let input = MainThreadMemoryInput {
            workspace_names: HashMap::from([(ws.clone(), "Demo".to_string())]),
            chats: vec![
                ChatTabInput {
                    id: chat_a.clone(),
                    workspace_id: ws.clone(),
                    title: "Chat A".to_string(),
                    hibernated: false,
                    is_active: true,
                    summary_bytes: 100,
                    ui_bytes: 2_000,
                },
                ChatTabInput {
                    id: chat_b.clone(),
                    workspace_id: ws.clone(),
                    title: "Chat B".to_string(),
                    hibernated: false,
                    is_active: false,
                    summary_bytes: 100,
                    ui_bytes: 500,
                },
            ],
            terminals: vec![
                TerminalTabInput {
                    id: drawer_a.clone(),
                    workspace_id: ws.clone(),
                    placement: TerminalPlacement::ChatDrawer {
                        chat_id: chat_a.clone(),
                        open: true,
                    },
                    title: "Drawer".to_string(),
                    hibernated: false,
                    is_active: false,
                    summary_bytes: 50,
                    ui_stats: TerminalPaneMemoryStats {
                        history_ui_bytes: 300,
                        block_ui_bytes: 400,
                    },
                },
                TerminalTabInput {
                    id: stand_t.clone(),
                    workspace_id: ws,
                    placement: TerminalPlacement::WorkspaceTab,
                    title: "Shell".to_string(),
                    hibernated: false,
                    is_active: false,
                    summary_bytes: 80,
                    ui_stats: TerminalPaneMemoryStats {
                        history_ui_bytes: 1_000,
                        block_ui_bytes: 200,
                    },
                },
            ],
            shared_ui_caches: SharedUiCachesMemory {
                image_cache_bytes: 10_000,
                mermaid_cache_bytes: 5_000,
                highlight_cache_bytes: 2_000,
            },
        };

        let shared_pool_tree = OwnedProcessTree {
            tracker: ProcessTracker::from_pid_and_group(Some(900), None),
            ownership: ProcessOwnership::SharedPool {
                pool_key: "codex:pool1".to_string(),
                label: "Codex".to_string(),
            },
        };

        let active_chats = HashMap::from([
            (chat_a.clone(), (1_000, vec![shared_pool_tree.clone()])),
            (chat_b.clone(), (400, vec![shared_pool_tree])),
        ]);

        let live_terminals = HashMap::from([
            (
                drawer_a,
                (
                    TerminalMemoryStats {
                        internal_bytes: 20,
                        history_bytes: 3_000,
                        block_bytes: 4_000,
                        block_count: 3,
                    },
                    vec![101],
                ),
            ),
            (
                stand_t.clone(),
                (
                    TerminalMemoryStats {
                        internal_bytes: 30,
                        history_bytes: 5_000,
                        block_bytes: 6_000,
                        block_count: 5,
                    },
                    vec![201, 202],
                ),
            ),
        ]);

        let snapshot = build_snapshot_from_samples(
            Some(100_000),
            input,
            active_chats,
            live_terminals,
            |pids| {
                let mut seen = HashSet::new();

                pids.iter()
                    .copied()
                    .filter(|pid| seen.insert(*pid))
                    .map(|pid| ProcessMemoryEntry {
                        pid,
                        name: format!("proc-{pid}"),
                        resident_bytes: match pid {
                            900 => 50_000,
                            101 => 10_000,
                            201 => 20_000,
                            202 => 5_000,
                            _ => 0,
                        },
                    })
                    .collect()
            },
        );

        // Two standalone tabs (Chat A, Chat B) + one standalone terminal = 3 rows.
        assert_eq!(snapshot.tabs.len(), 3);

        // Shared Codex pool (pid 900) counted once in total external memory, not twice.
        assert_eq!(snapshot.total_external_process_bytes, 85_000);
        assert_eq!(snapshot.total_external_process_count, 4);
        assert_eq!(snapshot.shared_pools.len(), 1);
        assert_eq!(snapshot.shared_pools[0].tab_count, 2);
        assert_eq!(snapshot.shared_pools[0].total_bytes, 50_000);

        let row_a = snapshot
            .tabs
            .iter()
            .find(|r| r.kind == TabMemoryKind::Chat(chat_a.clone()))
            .expect("chat A row");

        assert!(row_a.has_drawer_terminal);
        assert_eq!(row_a.internal_bytes, 1_170);
        assert_eq!(row_a.chat_ui_bytes, 2_000);
        assert_eq!(row_a.terminal_history_bytes, 3_300);
        assert_eq!(row_a.terminal_block_bytes, 4_400);
        assert_eq!(row_a.terminal_block_count, 3);
        assert_eq!(row_a.external_process_bytes, 10_000);
        assert_eq!(row_a.shared_pool_labels, vec!["Codex".to_string()]);

        let row_t = snapshot
            .tabs
            .iter()
            .find(|r| r.kind == TabMemoryKind::Terminal(stand_t.clone()))
            .expect("terminal row");

        assert_eq!(row_t.chat_ui_bytes, 0);
        assert_eq!(row_t.terminal_history_bytes, 6_000);
        assert_eq!(row_t.terminal_block_bytes, 6_200);
        assert_eq!(row_t.external_process_bytes, 25_000);
    }
}
