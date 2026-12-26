//! Per-tab memory breakdown panel mounted inside `SettingsDialog -> Diagnostics`.

use std::collections::HashSet;
use std::fmt::Display;
use std::future::Future;
use std::path::Path;
use std::time::Duration;

use gpui::{
    AnyElement, App, Context, Entity, FontWeight, InteractiveElement, IntoElement, ParentElement,
    Render, SharedString, StatefulInteractiveElement, Styled, Subscription, Task, WeakEntity,
    Window, div, px,
};
use nmd_app_core::{LifecycleRequest, TabCloseScope, WorkspaceTabRef};
use nmd_base::format::format_iec_bytes;
use nmd_i18n::tr;
use nmd_platform::memory::MemorySnapshot;
use nmd_ui::{
    ActiveTheme, Badge, Button, Icon, IconName, SettingGroup, SettingRow, StyledExt, UiSize,
    UiTone, h_between_gap, h_stack, h_wrap, text_el, v_flex, v_stack,
};

use super::ShellOverlayState;
use super::app_actions::{AppActions, LifecycleDispatch, TabCloseDispatch, open_target};
use super::settings_helpers::{OverlayToastExt, observe_active_theme_locale};
use super::workspace_view::WorkspaceView;
use crate::app_runtime::StorageDiagnosticsSnapshot;
use crate::app_state::AppState;
use crate::memory::{format_mib, reclaim_unused_memory};
use crate::memory_diagnostics::{
    SharedProcessPoolMemory, TabMemoryRow, TabMemorySnapshot, TabMemoryStatus, TabMemoryType,
    capture_main_thread_inputs,
};

const MEMORY_POLL_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum TabMemoryFilter {
    #[default]
    All,
    Chat,
    Terminal,
    ActiveOnly,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum TabMemorySort {
    #[default]
    Total,
    Internal,
    ChatUi,
    TerminalHistory,
    TerminalBlocks,
    ExternalProcesses,
}

impl TabMemorySort {
    fn value_for(self, row: &TabMemoryRow) -> u64 {
        match self {
            Self::Total => row.total_bytes(),
            Self::Internal => row.internal_bytes,
            Self::ChatUi => row.chat_ui_bytes,
            Self::TerminalHistory => row.terminal_history_bytes,
            Self::TerminalBlocks => row.terminal_block_bytes,
            Self::ExternalProcesses => row.external_process_bytes,
        }
    }
}

pub(crate) struct MemoryDiagnosticsPanel {
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    workspace: WeakEntity<WorkspaceView>,
    cold_start_duration: Duration,
    memory_snapshot: Option<MemorySnapshot>,
    storage_snapshot: Option<StorageDiagnosticsSnapshot>,
    snapshot: Option<TabMemorySnapshot>,
    filter: TabMemoryFilter,
    sort: TabMemorySort,
    expanded_keys: HashSet<String>,
    active: bool,
    sample_gen: u64,
    sample_task: Option<Task<()>>,
    poll_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl MemoryDiagnosticsPanel {
    pub(crate) fn new(
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        workspace: WeakEntity<WorkspaceView>,
        cold_start_duration: Duration,
        cx: &mut Context<Self>,
    ) -> Self {
        let [theme_sub, locale_sub] = observe_active_theme_locale(cx, |this| this.active);

        Self {
            store,
            overlays,
            workspace,
            cold_start_duration,
            memory_snapshot: None,
            storage_snapshot: None,
            snapshot: None,
            filter: TabMemoryFilter::All,
            sort: TabMemorySort::Total,
            expanded_keys: HashSet::new(),
            active: false,
            sample_gen: 0,
            sample_task: None,
            poll_task: None,
            _subscriptions: vec![theme_sub, locale_sub],
        }
    }

    pub(crate) fn on_activated(&mut self, cx: &mut Context<Self>) {
        self.active = true;
        self.refresh_diagnostics(cx);
        self.ensure_poll_task(cx);
    }

    pub(crate) fn on_deactivated(&mut self) {
        self.active = false;
        self.poll_task = None;
        self.sample_task = None;
    }

    pub(crate) fn refresh_diagnostics(&mut self, cx: &mut Context<Self>) {
        self.refresh(cx);
        let bridge = self.store.read(cx).runtime().clone();

        cx.spawn(async move |this, cx| {
            let snapshot = bridge
                .storage_diagnostics_snapshot(cx.background_executor())
                .await
                .ok();

            let _ = this.update(cx, |this, cx| {
                this.memory_snapshot = snapshot.as_ref().and_then(|s| s.memory);
                this.storage_snapshot = snapshot;
                cx.notify();
            });
        })
        .detach();
    }

    fn reclaim_and_refresh(&mut self, cx: &mut Context<Self>) {
        reclaim_unused_memory();
        self.refresh_diagnostics(cx);
    }

    fn spawn_maintenance<T: 'static, E: Display + 'static>(
        &mut self,
        work: impl Future<Output = Result<T, E>> + 'static,
        ok_title: impl FnOnce(T, &App) -> SharedString + 'static,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |this, cx| {
            let result = work.await;

            let _ = this.update(cx, |this, cx| match result {
                Ok(value) => {
                    this.refresh_diagnostics(cx);
                    let title = ok_title(value, cx);
                    this.overlays.toast_ok(title, None, cx);
                }
                Err(err) => {
                    this.overlays.toast_err(
                        tr!(cx, "settings.diagnostics_action_failed"),
                        Some(SharedString::from(err.to_string())),
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    fn clear_transcript_cache(&mut self, cx: &mut Context<Self>) {
        let bridge = self.store.read(cx).runtime().clone();
        self.spawn_maintenance(
            async move { bridge.clear_transcript_cache().await },
            |cleared, cx| tr!(cx, "settings.cleared_transcript_cache", count = cleared),
            cx,
        );
    }

    fn clear_deleted_tombstones(&mut self, cx: &mut Context<Self>) {
        let bridge = self.store.read(cx).runtime().clone();
        self.spawn_maintenance(
            async move { bridge.clear_deleted_tombstones().await },
            |cleared, cx| tr!(cx, "settings.cleared_tombstones", count = cleared),
            cx,
        );
    }

    fn prune_orphan_blobs(&mut self, cx: &mut Context<Self>) {
        let bridge = self.store.read(cx).runtime().clone();
        let bg = cx.background_executor().clone();

        self.spawn_maintenance(
            async move { bridge.prune_orphan_blobs_on(&bg).await },
            |result, cx| {
                let freed = format_iec_bytes(result.freed_bytes);

                tr!(
                    cx,
                    "settings.pruned_blobs",
                    count = result.pruned_count,
                    size = freed.as_str()
                )
            },
            cx,
        );
    }

    pub(crate) fn refresh(&mut self, cx: &mut Context<Self>) {
        self.sample_gen = self.sample_gen.wrapping_add(1);
        let generation = self.sample_gen;
        let workspace_entity = self.workspace.upgrade();

        let input = {
            let store = self.store.read(cx);
            let workspace_ref = workspace_entity.as_ref().map(|entity| entity.read(cx));
            capture_main_thread_inputs(store, workspace_ref, cx)
        };

        let runtime = self.store.read(cx).runtime().clone();

        self.sample_task = Some(cx.spawn(async move |this, cx| {
            let snapshot = runtime
                .sample_tab_memory(input, cx.background_executor())
                .await;

            let _ = this.update(cx, |this, cx| {
                if this.sample_gen != generation {
                    return;
                }
                this.snapshot = Some(snapshot);
                cx.notify();
            });
        }));
    }

    fn ensure_poll_task(&mut self, cx: &mut Context<Self>) {
        if self.poll_task.is_some() {
            return;
        }

        // Only poll while Settings -> Diagnostics is visible; dropped immediately on deactivation.
        self.poll_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(MEMORY_POLL_INTERVAL).await;

                let keep_going = this
                    .update(cx, |this, cx| {
                        if !this.active {
                            this.poll_task = None;
                            return false;
                        }
                        this.refresh(cx);
                        true
                    })
                    .unwrap_or(false);

                if !keep_going {
                    break;
                }
            }
        }));
    }

    fn toggle_expanded(&mut self, key: String, cx: &mut Context<Self>) {
        if !self.expanded_keys.remove(&key) {
            self.expanded_keys.insert(key);
        }
        cx.notify();
    }

    fn focus_tab(&mut self, ty: &TabMemoryType, cx: &mut Context<Self>) {
        self.store.update(cx, |store, cx| match ty {
            TabMemoryType::Chat(chat_id) => store.select_chat(chat_id, cx),
            TabMemoryType::Terminal(term_id) => store.select_terminal(term_id, cx),
        });
        self.overlays
            .update(cx, |overlays, cx| overlays.dismiss_dialogs(cx));
    }

    fn hibernate_tab(&mut self, ty: &TabMemoryType, title: String, cx: &mut Context<Self>) {
        let req = match ty {
            TabMemoryType::Chat(chat_id) => LifecycleRequest::HibernateOrResumeChat {
                chat_id: chat_id.clone(),
                title,
            },
            TabMemoryType::Terminal(terminal_id) => LifecycleRequest::HibernateOrResumeTerminal {
                terminal_id: terminal_id.clone(),
                title,
            },
        };

        let dispatch =
            AppActions::with_weak_workspace(&self.store, &self.overlays, &self.workspace)
                .request_lifecycle(req, None, cx);

        if dispatch == LifecycleDispatch::Executed {
            self.refresh(cx);
        }
    }

    fn close_tab(&mut self, ty: &TabMemoryType, title: String, cx: &mut Context<Self>) {
        let tab = match ty {
            TabMemoryType::Chat(chat_id) => WorkspaceTabRef::Chat(chat_id.clone()),
            TabMemoryType::Terminal(terminal_id) => WorkspaceTabRef::Terminal(terminal_id.clone()),
        };

        let dispatch =
            AppActions::with_weak_workspace(&self.store, &self.overlays, &self.workspace)
                .request_tab_close(TabCloseScope::Single { tab, title }, cx);

        if dispatch == TabCloseDispatch::Executed {
            self.refresh(cx);
        }
    }

    fn render_summary_bar(&self, snapshot: &TabMemorySnapshot, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let main_rss_text = snapshot
            .main_process_rss_bytes
            .map_or_else(|| "N/A".to_string(), format_mib);

        let external_text = if snapshot.total_external_process_count > 0 {
            format!(
                "{} ({})",
                format_mib(snapshot.total_external_process_bytes),
                snapshot.total_external_process_count
            )
        } else {
            format_iec_bytes(0)
        };

        let combined_text = snapshot
            .total_combined_bytes()
            .map_or_else(|| "N/A".to_string(), format_mib);

        let stat_tile = |label: SharedString, value: String, accent: bool| {
            v_stack(2.0)
                .flex_1()
                .min_w(px(120.0))
                .pad_xy(12.0, 10.0)
                .surface(8.0, theme.border_subtle, theme.bg_canvas)
                .child(text_el(11.0, theme.fg_muted, label))
                .child(
                    text_el(
                        14.0,
                        if accent {
                            theme.accent
                        } else {
                            theme.fg_primary
                        },
                        value,
                    )
                    .font_weight(FontWeight::SEMIBOLD),
                )
        };

        let mut breakdown = h_wrap(12.0)
            .text_size(px(11.5))
            .text_color(theme.fg_muted)
            .child(format!(
                "{}: {}",
                tr!(cx, "settings.memory_summary_tabs_in_app"),
                format_iec_bytes(snapshot.total_tab_in_app_bytes)
            ))
            .child(format!(
                "{}: {}",
                tr!(cx, "settings.memory_summary_shared_caches"),
                format_iec_bytes(snapshot.shared_ui_caches.total_bytes())
            ));

        if let Some(other_bytes) = snapshot.framework_and_other_bytes() {
            breakdown = breakdown.child(format!(
                "{}: {}",
                tr!(cx, "settings.memory_summary_framework"),
                format_iec_bytes(other_bytes)
            ));
        }

        v_stack(8.0)
            .pad_xy(14.0, 12.0)
            .border_b_1()
            .border_color(theme.border_subtle)
            .child(
                div()
                    .flex()
                    .items_stretch()
                    .flex_wrap()
                    .gap(px(8.0))
                    .child(stat_tile(
                        tr!(cx, "settings.memory_summary_main_rss"),
                        main_rss_text,
                        false,
                    ))
                    .child(stat_tile(
                        tr!(cx, "settings.memory_summary_external"),
                        external_text,
                        false,
                    ))
                    .child(stat_tile(
                        tr!(cx, "settings.memory_summary_total"),
                        combined_text,
                        true,
                    )),
            )
            .child(breakdown)
            .into_any_element()
    }

    fn render_toolbar(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();

        let filter_btn = |id: &'static str, filter: TabMemoryFilter, label: SharedString| {
            let active = self.filter == filter;

            let btn = Button::new(id, label).size(UiSize::Xs);

            if active { btn.primary() } else { btn.ghost() }.on_click(cx.listener(
                move |this, _event, _window, cx| {
                    if this.filter != filter {
                        this.filter = filter;
                        cx.notify();
                    }
                },
            ))
        };

        h_between_gap(8.0)
            .flex_wrap()
            .pad_xy(14.0, 8.0)
            .border_b_1()
            .border_color(theme.border_subtle)
            .child(
                h_wrap(4.0)
                    .child(filter_btn(
                        "mem-filter-all",
                        TabMemoryFilter::All,
                        tr!(cx, "settings.memory_filter_all"),
                    ))
                    .child(filter_btn(
                        "mem-filter-chat",
                        TabMemoryFilter::Chat,
                        tr!(cx, "settings.memory_filter_chat"),
                    ))
                    .child(filter_btn(
                        "mem-filter-terminal",
                        TabMemoryFilter::Terminal,
                        tr!(cx, "settings.memory_filter_terminal"),
                    ))
                    .child(filter_btn(
                        "mem-filter-active",
                        TabMemoryFilter::ActiveOnly,
                        tr!(cx, "settings.memory_filter_active"),
                    )),
            )
            .into_any_element()
    }

    fn render_table_header(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();

        let sort_col = |id: &'static str, sort: TabMemorySort, label: SharedString, width: f32| {
            let active = self.sort == sort;
            let text_color = if active { theme.accent } else { theme.fg_muted };

            div()
                .id(id)
                .w(px(width))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_end()
                .cursor_pointer()
                .text_size(px(11.0))
                .font_weight(if active {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::MEDIUM
                })
                .text_color(text_color)
                .hover(|style| style.text_color(theme.fg_primary))
                .on_click(cx.listener(move |this, _event, _window, cx| {
                    if this.sort != sort {
                        this.sort = sort;
                        cx.notify();
                    }
                }))
                .child(label)
        };

        h_stack(6.0)
            .pad_xy(14.0, 7.0)
            .bg(theme.bg_canvas)
            .border_b_1()
            .border_color(theme.border_subtle)
            .child(
                text_el(11.0, theme.fg_muted, tr!(cx, "settings.memory_col_tab"))
                    .flex_1()
                    .min_w(px(130.0))
                    .font_weight(FontWeight::MEDIUM),
            )
            .child(sort_col(
                "mem-sort-internal",
                TabMemorySort::Internal,
                tr!(cx, "settings.memory_col_internal"),
                66.0,
            ))
            .child(sort_col(
                "mem-sort-chat-ui",
                TabMemorySort::ChatUi,
                tr!(cx, "settings.memory_col_chat_ui"),
                66.0,
            ))
            .child(sort_col(
                "mem-sort-term-hist",
                TabMemorySort::TerminalHistory,
                tr!(cx, "settings.memory_col_term_history"),
                68.0,
            ))
            .child(sort_col(
                "mem-sort-term-blocks",
                TabMemorySort::TerminalBlocks,
                tr!(cx, "settings.memory_col_term_blocks"),
                68.0,
            ))
            .child(sort_col(
                "mem-sort-ext",
                TabMemorySort::ExternalProcesses,
                tr!(cx, "settings.memory_col_external"),
                74.0,
            ))
            .child(sort_col(
                "mem-sort-total",
                TabMemorySort::Total,
                tr!(cx, "settings.memory_col_total"),
                72.0,
            ))
            .into_any_element()
    }

    fn render_tab_row(
        &self,
        row: &TabMemoryRow,
        index: usize,
        is_last: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let row_key = row.ty.stable_key();
        let expanded = self.expanded_keys.contains(&row_key);
        let toggle_key = row_key.clone();

        let type_icon = match row.ty {
            TabMemoryType::Chat(_) => IconName::Bot,
            TabMemoryType::Terminal(_) => IconName::Terminal,
        };

        let chevron_icon = if expanded {
            IconName::ChevronDown
        } else {
            IconName::ChevronRight
        };

        let metric_cell = |bytes: u64, width: f32, bold: bool, sub: Option<String>| {
            let formatted = if bytes == 0 {
                "-".to_string()
            } else {
                format_iec_bytes(bytes)
            };

            let color = if bytes == 0 {
                theme.fg_muted
            } else if bold {
                theme.fg_primary
            } else {
                theme.fg_secondary
            };

            let mut col = div()
                .w(px(width))
                .flex_shrink_0()
                .flex()
                .flex_col()
                .items_end()
                .child(text_el(11.5, color, formatted).font_weight(if bold {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::NORMAL
                }));

            if let Some(sub_text) = sub {
                col = col.child(text_el(10.0, theme.fg_muted, sub_text));
            }

            col
        };

        let mut meta_line = h_wrap(4.0).text_size(px(10.5)).text_color(theme.fg_muted);

        if !row.workspace_name.is_empty() {
            meta_line = meta_line.child(row.workspace_name.clone());
        }

        match row.status {
            TabMemoryStatus::Active => {
                meta_line = meta_line.child(
                    Badge::new(tr!(cx, "settings.memory_status_active"))
                        .tone(UiTone::Accent)
                        .compact(),
                );
            }
            TabMemoryStatus::Hibernated => {
                meta_line = meta_line.child(
                    Badge::new(tr!(cx, "settings.memory_status_hibernated"))
                        .tone(UiTone::Neutral)
                        .compact(),
                );
            }
            TabMemoryStatus::Background => {}
        }

        if row.has_drawer_terminal {
            meta_line = meta_line.child(
                Badge::new(tr!(cx, "settings.memory_badge_drawer"))
                    .tone(UiTone::Neutral)
                    .compact(),
            );
        }

        for pool_label in &row.shared_pool_labels {
            meta_line = meta_line.child(
                Badge::new(tr!(
                    cx,
                    "settings.memory_badge_shared",
                    name = pool_label.as_str()
                ))
                .tone(UiTone::Warn)
                .compact(),
            );
        }

        let block_sub = (row.terminal_block_count > 0).then(|| {
            tr!(
                cx,
                "settings.memory_blocks_count",
                count = row.terminal_block_count
            )
            .to_string()
        });

        let ext_sub = (!row.external_processes.is_empty())
            .then(|| format!("{} proc", row.external_processes.len()));

        let header = h_stack(6.0)
            .id(("mem-tab-row", index))
            .pad_xy(14.0, 8.0)
            .cursor_pointer()
            .hover(|style| style.bg(theme.bg_control_hover))
            .on_click(cx.listener(move |this, _event, _window, cx| {
                this.toggle_expanded(toggle_key.clone(), cx);
            }))
            .child(
                div()
                    .flex_1()
                    .min_w(px(130.0))
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(Icon::new(chevron_icon).size(px(12.0)).color(theme.fg_muted))
                    .child(
                        Icon::new(type_icon)
                            .size(px(13.0))
                            .color(theme.fg_secondary),
                    )
                    .child(
                        v_stack(2.0)
                            .flex_min_w_0()
                            .child(
                                text_el(12.5, theme.fg_primary, row.title.clone())
                                    .font_weight(FontWeight::MEDIUM)
                                    .truncate(),
                            )
                            .child(meta_line),
                    ),
            )
            .child(metric_cell(row.internal_bytes, 66.0, false, None))
            .child(metric_cell(row.chat_ui_bytes, 66.0, false, None))
            .child(metric_cell(row.terminal_history_bytes, 68.0, false, None))
            .child(metric_cell(
                row.terminal_block_bytes,
                68.0,
                false,
                block_sub,
            ))
            .child(metric_cell(
                row.external_process_bytes,
                74.0,
                false,
                ext_sub,
            ))
            .child(metric_cell(row.total_bytes(), 72.0, true, None));

        let mut wrapper = v_flex().w_full();

        if !is_last {
            wrapper = wrapper.border_b_1().border_color(theme.border_subtle);
        }

        wrapper = wrapper.child(header);

        if expanded {
            wrapper = wrapper.child(self.render_row_detail(row, index, cx));
        }

        wrapper.into_any_element()
    }

    fn render_row_detail(
        &self,
        row: &TabMemoryRow,
        index: usize,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let kind_focus = row.ty.clone();
        let kind_hibernate = row.ty.clone();
        let kind_close = row.ty.clone();
        let title_hibernate = row.title.clone();
        let title_close = row.title.clone();

        let mut proc_section = v_stack(4.0).flex_1().min_w(px(220.0)).child(
            text_el(
                11.0,
                theme.fg_secondary,
                tr!(cx, "settings.memory_detail_processes"),
            )
            .font_weight(FontWeight::MEDIUM),
        );

        if row.external_processes.is_empty() {
            proc_section = proc_section.child(text_el(
                11.0,
                theme.fg_muted,
                tr!(cx, "settings.memory_detail_no_processes"),
            ));
        } else {
            for proc_entry in &row.external_processes {
                proc_section = proc_section.child(
                    h_between_gap(8.0)
                        .text_size(px(11.0))
                        .child(
                            div()
                                .text_color(theme.fg_primary)
                                .truncate()
                                .child(format!("{} (PID {})", proc_entry.name, proc_entry.pid)),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_color(theme.fg_secondary)
                                .child(format_iec_bytes(proc_entry.resident_bytes)),
                        ),
                );
            }
        }

        if !row.shared_pool_labels.is_empty() {
            let pools_joined = row.shared_pool_labels.join(", ");

            proc_section = proc_section.child(text_el(
                10.5,
                theme.fg_muted,
                tr!(
                    cx,
                    "settings.memory_detail_shared_note",
                    pools = pools_joined.as_str()
                ),
            ));
        }

        let mut actions = h_stack(6.0).flex_shrink_0().child(
            Button::new(
                ("mem-tab-focus", index),
                tr!(cx, "settings.memory_action_focus"),
            )
            .size(UiSize::Xs)
            .secondary()
            .icon(IconName::ExternalLink)
            .on_click(cx.listener(move |this, _event, _window, cx| {
                this.focus_tab(&kind_focus, cx);
            })),
        );

        if row.status != TabMemoryStatus::Hibernated {
            actions = actions.child(
                Button::new(
                    ("mem-tab-hibernate", index),
                    tr!(cx, "settings.memory_action_hibernate"),
                )
                .size(UiSize::Xs)
                .secondary()
                .icon(IconName::Moon)
                .on_click(cx.listener(move |this, _event, _window, cx| {
                    this.hibernate_tab(&kind_hibernate, title_hibernate.clone(), cx);
                })),
            );
        }

        actions = actions.child(
            Button::new(
                ("mem-tab-close", index),
                tr!(cx, "settings.memory_action_close"),
            )
            .size(UiSize::Xs)
            .danger()
            .icon(IconName::X)
            .on_click(cx.listener(move |this, _event, _window, cx| {
                this.close_tab(&kind_close, title_close.clone(), cx);
            })),
        );

        div()
            .flex()
            .items_start()
            .justify_between()
            .flex_wrap()
            .gap(px(12.0))
            .pad_xy(28.0, 10.0)
            .bg(theme.bg_canvas)
            .border_t_1()
            .border_color(theme.border_subtle)
            .child(proc_section)
            .child(actions)
            .into_any_element()
    }

    fn render_shared_pools(
        &self,
        pools: &[SharedProcessPoolMemory],
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();

        let mut list = v_stack(6.0)
            .pad_xy(14.0, 10.0)
            .border_t_1()
            .border_color(theme.border_subtle)
            .child(
                text_el(
                    11.5,
                    theme.fg_secondary,
                    tr!(cx, "settings.memory_shared_pools_title"),
                )
                .font_weight(FontWeight::MEDIUM),
            );

        for pool in pools {
            let procs_desc = pool
                .processes
                .iter()
                .map(|p| {
                    format!(
                        "{} (PID {}, {})",
                        p.name,
                        p.pid,
                        format_iec_bytes(p.resident_bytes)
                    )
                })
                .collect::<Vec<_>>()
                .join(" · ");

            list = list.child(
                h_between_gap(8.0)
                    .child(
                        v_stack(1.0)
                            .flex_min_w_0()
                            .child(
                                h_stack(6.0)
                                    .child(
                                        text_el(12.0, theme.fg_primary, pool.label.clone())
                                            .font_weight(FontWeight::MEDIUM),
                                    )
                                    .child(
                                        Badge::new(tr!(
                                            cx,
                                            "settings.memory_shared_pool_tabs",
                                            count = pool.tab_count
                                        ))
                                        .tone(UiTone::Neutral)
                                        .compact(),
                                    ),
                            )
                            .child(text_el(10.5, theme.fg_muted, procs_desc).truncate()),
                    )
                    .child(Badge::new(format_iec_bytes(pool.total_bytes)).tone(UiTone::Accent)),
            );
        }

        list.into_any_element()
    }

    fn render_shared_ui_caches(
        &self,
        snapshot: &TabMemorySnapshot,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let caches = snapshot.shared_ui_caches;

        h_between_gap(8.0)
            .flex_wrap()
            .pad_xy(14.0, 10.0)
            .border_t_1()
            .border_color(theme.border_subtle)
            .child(
                text_el(
                    11.5,
                    theme.fg_secondary,
                    tr!(cx, "settings.memory_shared_caches_title"),
                )
                .font_weight(FontWeight::MEDIUM),
            )
            .child(
                h_wrap(6.0)
                    .child(
                        Badge::new(format!(
                            "{}: {}",
                            tr!(cx, "settings.memory_cache_images"),
                            format_iec_bytes(caches.image_cache_bytes)
                        ))
                        .tone(UiTone::Neutral)
                        .compact(),
                    )
                    .child(
                        Badge::new(format!(
                            "{}: {}",
                            tr!(cx, "settings.memory_cache_mermaid"),
                            format_iec_bytes(caches.mermaid_cache_bytes)
                        ))
                        .tone(UiTone::Neutral)
                        .compact(),
                    )
                    .child(
                        Badge::new(format!(
                            "{}: {}",
                            tr!(cx, "settings.memory_cache_highlight"),
                            format_iec_bytes(caches.highlight_cache_bytes)
                        ))
                        .tone(UiTone::Neutral)
                        .compact(),
                    ),
            )
            .into_any_element()
    }

    fn render_runtime_and_storage(&self, cx: &mut Context<Self>) -> AnyElement {
        let store = self.store.read(cx);
        let cold_start_ms = format!("{:.1} ms", self.cold_start_duration.as_secs_f64() * 1000.0);
        let memory_text = self.memory_snapshot.map_or_else(
            || "N/A".to_string(),
            |sample| format_mib(sample.resident_bytes),
        );

        let data_dir_path = store.runtime().data_dir().map(Path::to_path_buf);
        let data_dir_text = data_dir_path.as_ref().map_or_else(
            || tr!(cx, "settings.in_memory").to_string(),
            |path| path.display().to_string(),
        );
        let mut data_dir_row =
            SettingRow::new(tr!(cx, "settings.data_dir")).description(data_dir_text);

        if let Some(path) = data_dir_path {
            let path_str = path.to_string_lossy().into_owned();

            data_dir_row = data_dir_row.control(
                Button::new("settings-open-data-dir", tr!(cx, "settings.open_data_dir"))
                    .size(UiSize::Xs)
                    .secondary()
                    .icon(IconName::FolderOpen)
                    .on_click(move |_event, _window, cx| {
                        open_target(&path_str, false, None, None, cx);
                    }),
            );
        }

        let badge_row = |label: SharedString, value: String, tone: UiTone| {
            SettingRow::new(label).control(Badge::new(value).tone(tone))
        };

        let mut storage_group = SettingGroup::new()
            .title(tr!(cx, "settings.diagnostics_storage"))
            .row(data_dir_row);

        if let Some(snapshot) = &self.storage_snapshot {
            let db_size = snapshot.db.db_size_bytes.map_or_else(
                || tr!(cx, "settings.in_memory").to_string(),
                format_iec_bytes,
            );
            let chats_summary = format!(
                "{} / {}",
                snapshot.db.open_chat_count, snapshot.db.archived_chat_count
            );

            let blobs_summary = format!(
                "{} ({})",
                snapshot.blobs.count,
                format_iec_bytes(snapshot.blobs.total_bytes)
            );

            storage_group = storage_group
                .row(badge_row(
                    tr!(cx, "settings.storage_db_size"),
                    db_size,
                    UiTone::Neutral,
                ))
                .row(
                    SettingRow::new(tr!(cx, "settings.storage_workspaces_chats")).control(
                        h_stack(6.0)
                            .child(
                                Badge::new(format!("{}", snapshot.db.workspace_count))
                                    .tone(UiTone::Neutral),
                            )
                            .child(Badge::new(chats_summary).tone(UiTone::Accent)),
                    ),
                )
                .row(badge_row(
                    tr!(cx, "settings.storage_transcript_rows"),
                    snapshot.db.transcript_item_count.to_string(),
                    UiTone::Neutral,
                ))
                .row(badge_row(
                    tr!(cx, "settings.storage_tombstones"),
                    snapshot.db.deleted_tombstone_count.to_string(),
                    UiTone::Neutral,
                ))
                .row(badge_row(
                    tr!(cx, "settings.storage_blobs"),
                    blobs_summary,
                    UiTone::Neutral,
                ));
        }

        let maintenance_bar = h_stack(8.0)
            .justify_end()
            .flex_wrap()
            .pad_xy(16.0, 10.0)
            .child(
                Button::new(
                    "settings-clear-transcript-cache",
                    tr!(cx, "settings.clear_transcript_cache"),
                )
                .size(UiSize::Xs)
                .secondary()
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.clear_transcript_cache(cx);
                })),
            )
            .child(
                Button::new(
                    "settings-clear-tombstones",
                    tr!(cx, "settings.clear_tombstones"),
                )
                .size(UiSize::Xs)
                .secondary()
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.clear_deleted_tombstones(cx);
                })),
            )
            .child(
                Button::new("settings-prune-blobs", tr!(cx, "settings.prune_blobs"))
                    .size(UiSize::Xs)
                    .secondary()
                    .on_click(cx.listener(|this, _event, _window, cx| {
                        this.prune_orphan_blobs(cx);
                    })),
            );
        storage_group = storage_group.row(maintenance_bar);

        let mut runtime_group = SettingGroup::new()
            .title(tr!(cx, "settings.diagnostics_runtime"))
            .row(badge_row(
                tr!(cx, "settings.window_bootstrap"),
                cold_start_ms,
                UiTone::Neutral,
            ))
            .row(badge_row(
                tr!(cx, "settings.live_rss"),
                memory_text,
                UiTone::Accent,
            ));

        if let Some(snapshot) = &self.storage_snapshot {
            runtime_group = runtime_group
                .row(badge_row(
                    tr!(cx, "settings.diagnostics_terminal_ptys"),
                    snapshot.active_terminal_ptys.to_string(),
                    UiTone::Neutral,
                ))
                .row(badge_row(
                    tr!(cx, "settings.diagnostics_terminal_blocks"),
                    format_iec_bytes(snapshot.terminal_blocks_bytes as u64),
                    UiTone::Neutral,
                ));
        }

        v_stack(16.0)
            .child(runtime_group)
            .child(storage_group)
            .child(
                h_stack(8.0)
                    .justify_end()
                    .child(
                        Button::new("settings-refresh-rss", tr!(cx, "settings.refresh_rss"))
                            .size(UiSize::Md)
                            .secondary()
                            .icon(IconName::RefreshCw)
                            .on_click(cx.listener(|this, _event, _window, cx| {
                                this.refresh_diagnostics(cx);
                            })),
                    )
                    .child(
                        Button::new(
                            "settings-reclaim-memory",
                            tr!(cx, "settings.reclaim_memory"),
                        )
                        .size(UiSize::Md)
                        .primary()
                        .on_click(cx.listener(
                            |this, _event, _window, cx| {
                                this.reclaim_and_refresh(cx);
                            },
                        )),
                    ),
            )
            .into_any_element()
    }

    fn render_memory_section(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();

        let header = v_stack(3.0)
            .child(
                text_el(
                    14.0,
                    theme.fg_primary,
                    tr!(cx, "settings.memory_panel_title"),
                )
                .font_weight(FontWeight::SEMIBOLD),
            )
            .child(text_el(
                12.0,
                theme.fg_muted,
                tr!(cx, "settings.memory_panel_subtitle"),
            ));

        let mut card = v_flex()
            .w_full()
            .min_w_0()
            .surface(12.0, theme.border_subtle, theme.bg_panel)
            .overflow_hidden();

        let Some(snapshot) = &self.snapshot else {
            card = card.child(
                div()
                    .pad_xy(16.0, 18.0)
                    .text_size(px(12.0))
                    .text_color(theme.fg_muted)
                    .child(tr!(cx, "settings.memory_sampling")),
            );

            return v_stack(10.0)
                .w_full()
                .min_w_0()
                .child(header)
                .child(card)
                .into_any_element();
        };

        card = card
            .child(self.render_summary_bar(snapshot, cx))
            .child(self.render_toolbar(cx))
            .child(self.render_table_header(cx));

        let mut visible_rows: Vec<&TabMemoryRow> = snapshot
            .tabs
            .iter()
            .filter(|row| match self.filter {
                TabMemoryFilter::All => true,
                TabMemoryFilter::Chat => matches!(row.ty, TabMemoryType::Chat(_)),
                TabMemoryFilter::Terminal => matches!(row.ty, TabMemoryType::Terminal(_)),
                TabMemoryFilter::ActiveOnly => row.status != TabMemoryStatus::Hibernated,
            })
            .collect();

        let sort = self.sort;

        visible_rows.sort_by(|a, b| {
            sort.value_for(b)
                .cmp(&sort.value_for(a))
                .then_with(|| b.total_bytes().cmp(&a.total_bytes()))
                .then_with(|| a.title.cmp(&b.title))
        });

        if visible_rows.is_empty() {
            card = card.child(
                div()
                    .pad_xy(16.0, 16.0)
                    .text_size(px(12.0))
                    .text_color(theme.fg_muted)
                    .child(tr!(cx, "settings.memory_no_tabs")),
            );
        } else {
            let row_count = visible_rows.len();
            for (idx, row) in visible_rows.into_iter().enumerate() {
                card = card.child(self.render_tab_row(row, idx, idx + 1 == row_count, cx));
            }
        }

        if !snapshot.shared_pools.is_empty() {
            card = card.child(self.render_shared_pools(&snapshot.shared_pools, cx));
        }

        card = card.child(self.render_shared_ui_caches(snapshot, cx));

        v_stack(10.0)
            .w_full()
            .min_w_0()
            .child(header)
            .child(card)
            .into_any_element()
    }
}

impl Render for MemoryDiagnosticsPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_stack(16.0)
            .child(self.render_memory_section(cx))
            .child(self.render_runtime_and_storage(cx))
    }
}
