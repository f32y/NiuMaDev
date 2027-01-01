//! Unified workspace history and `/resume` picker modal backed by `WorkspaceHistoryLoader`
//! with cached row indexing, lifecycle filtering, and keyboard selection.

mod index;
mod rows;

use gpui::prelude::FluentBuilder;
use gpui::{
    Context, Entity, IntoElement, ParentElement, Render, ScrollHandle, Styled, Subscription, Task,
    Window, div, px,
};
use gpui_tokio::Tokio;
use nmd_base::id::{ChatId, DeviceId, ExternalChatId, WorkspaceId};
use nmd_chat_ui::chat_lifecycle_sort_rank;
use nmd_i18n::tr;
use nmd_protocol::chat::ChatBackendMeta;
use nmd_protocol::provider::ProviderType;
use nmd_protocol::workspace::{ChatLifecycle, ChatType};
use nmd_remote_core::protocol::{RemoteChatSummary, RemoteCommand, RemoteProviderSummary};
use nmd_storage::records::ChatRecord;
use nmd_ui::{
    ActiveTheme, Button, IconName, IndexedFilterCache, SearchablePickerBody, SegmentedControl,
    TextInputEvent, TextInputView, Theme, UiSize, h_between_gap, step_selectable_index, v_stack,
};

use self::index::{HistoryFilter, HistoryFilterKey, IndexedHistoryCache, filter_history_rows};
use crate::app_runtime::now_ms;
use crate::app_state::{ActiveSurface, AppState};
use crate::views::ShellOverlayState;
use crate::views::picker_helpers::{
    WorkspaceHistoryLoader, new_search_input_with_locale, picker_empty_state, picker_modal_dialog,
    reset_and_focus_search_input, resolve_workspace_name,
};
use crate::views::shell_overlays::OverlayToastExt;
use crate::views::view_helpers::reopen_chat_and_dismiss;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HistoryDialogMode {
    ProjectHistory,
    ResumeSession,
}

pub(crate) struct WorkspaceHistoryDialog {
    mode: HistoryDialogMode,
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    search_input: Entity<TextInputView>,
    scroll_handle: ScrollHandle,
    host_id: Option<DeviceId>,
    workspace_id: Option<WorkspaceId>,
    source_chat_id: Option<ChatId>,
    query: String,
    filter: HistoryFilter,
    selected_index: usize,
    records: Vec<ChatRecord>,
    records_rev: u64,
    loader: WorkspaceHistoryLoader,
    remote_load_gen: u64,
    remote_load_task: Option<Task<()>>,
    last_remote_peer_chats: Option<Vec<RemoteChatSummary>>,
    indexed_cache: Option<IndexedHistoryCache>,
    filtered_cache: IndexedFilterCache<HistoryFilterKey>,
    was_open: bool,
    _subscriptions: Vec<Subscription>,
}

impl WorkspaceHistoryDialog {
    pub fn new(
        mode: HistoryDialogMode,
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let placeholder_key = match mode {
            HistoryDialogMode::ProjectHistory => "history.search_placeholder",
            HistoryDialogMode::ResumeSession => "resume.placeholder",
        };

        let (search_input, locale_sub) =
            new_search_input_with_locale(placeholder_key, |this: &Self| this.was_open, cx);

        let input_sub =
            cx.subscribe(
                &search_input,
                |this, _input, event: &TextInputEvent, cx| match event {
                    TextInputEvent::Changed(value) => {
                        this.query = value.to_string();
                        this.selected_index = 0;
                        cx.notify();
                    }
                    TextInputEvent::Submit(_) => {
                        this.activate_selected(cx);
                    }
                    TextInputEvent::Escape => {
                        this.overlays.update(cx, |overlays, cx| {
                            overlays.dismiss_dialogs(cx);
                        });
                    }
                },
            );

        let mut last_catalog_revs = {
            let s = store.read(cx);
            (s.chats_catalog_revision(), s.providers_revision())
        };

        let store_sub = cx.observe(&store, move |this, store, cx| {
            let revs = {
                let s = store.read(cx);
                (s.chats_catalog_revision(), s.providers_revision())
            };

            if revs == last_catalog_revs {
                return;
            }

            last_catalog_revs = revs;

            if this.was_open && this.host_id.is_none() {
                this.reload_records(cx);
                cx.notify();
            }
        });

        let remote_peers_store = store.read(cx).remote_peers_store().clone();
        let mut last_remote_rev = remote_peers_store.read(cx).revision();

        let remote_peers_sub = cx.observe(&remote_peers_store, move |this, rp, cx| {
            let rp_ref = rp.read(cx);
            let rev = rp_ref.revision();

            if rev == last_remote_rev {
                return;
            }

            last_remote_rev = rev;

            if !this.was_open {
                return;
            }

            let Some(host_id) = this.host_id.as_ref() else {
                return;
            };

            let next_chats = rp_ref.peer(host_id).map(|p| p.chats.as_slice());

            if this.last_remote_peer_chats.as_deref() == next_chats {
                return;
            }

            this.last_remote_peer_chats = next_chats.map(<[RemoteChatSummary]>::to_vec);
            this.reload_records(cx);
        });

        let overlay_sub = cx.observe(&overlays, |this, overlays, cx| {
            let (is_open, next_host, next_ws, next_source) = {
                let state = overlays.read(cx);

                match this.mode {
                    HistoryDialogMode::ProjectHistory => {
                        let (ws, host) = state
                            .project_history_target()
                            .map(|(w, h)| (Some(w.clone()), h.cloned()))
                            .unwrap_or((None, None));
                        (state.is_project_history_open(), host, ws, None)
                    }
                    HistoryDialogMode::ResumeSession => (
                        state.is_resume_session_open(),
                        None,
                        state.resume_session_workspace_id().cloned(),
                        state.resume_session_source_chat_id().cloned(),
                    ),
                }
            };

            let target_changed = match this.mode {
                HistoryDialogMode::ProjectHistory => {
                    next_ws.is_some() && (this.workspace_id != next_ws || this.host_id != next_host)
                }
                HistoryDialogMode::ResumeSession => {
                    is_open && (this.workspace_id != next_ws || this.source_chat_id != next_source)
                }
            };

            if this.was_open != is_open || target_changed {
                if target_changed || this.mode == HistoryDialogMode::ResumeSession {
                    this.host_id = next_host;
                    this.workspace_id = next_ws;
                    this.source_chat_id = next_source;
                }

                if is_open && (!this.was_open || target_changed) {
                    this.reload_records(cx);
                } else if !is_open && this.was_open {
                    this.loader.cancel();
                    this.remote_load_task = None;
                }

                this.was_open = is_open;
                cx.notify();
            }
        });

        let theme_sub = cx.observe_global::<Theme>(|this, cx| {
            if this.was_open {
                cx.notify();
            }
        });

        Self {
            mode,
            store,
            overlays,
            search_input,
            scroll_handle: ScrollHandle::new(),
            host_id: None,
            workspace_id: None,
            source_chat_id: None,
            query: String::new(),
            filter: HistoryFilter::All,
            selected_index: 0,
            records: Vec::new(),
            records_rev: 0,
            loader: WorkspaceHistoryLoader::default(),
            remote_load_gen: 0,
            remote_load_task: None,
            last_remote_peer_chats: None,
            indexed_cache: None,
            filtered_cache: IndexedFilterCache::default(),
            was_open: false,
            _subscriptions: vec![
                input_sub,
                store_sub,
                remote_peers_sub,
                overlay_sub,
                theme_sub,
                locale_sub,
            ],
        }
    }

    pub fn open_and_focus(
        &mut self,
        workspace_id: WorkspaceId,
        source_chat_id: Option<ChatId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_and_focus_target(None, workspace_id, source_chat_id, window, cx);
    }

    pub fn open_and_focus_target(
        &mut self,
        host_id: Option<DeviceId>,
        workspace_id: WorkspaceId,
        source_chat_id: Option<ChatId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let already_loaded = self.mode == HistoryDialogMode::ResumeSession
            && self.was_open
            && self.host_id == host_id
            && self.workspace_id.as_ref() == Some(&workspace_id)
            && self.source_chat_id == source_chat_id;

        self.was_open = true;
        self.host_id = host_id.clone();

        self.last_remote_peer_chats = host_id.as_ref().and_then(|h| {
            self.store
                .read(cx)
                .remote_peers_store()
                .read(cx)
                .peer(h)
                .map(|p| p.chats.clone())
        });

        self.workspace_id = Some(workspace_id);
        self.source_chat_id = source_chat_id;
        self.query.clear();
        self.filter = HistoryFilter::All;
        self.selected_index = 0;

        if !already_loaded {
            self.reload_records(cx);
        }

        reset_and_focus_search_input(&self.search_input, window, cx);
        cx.notify();
    }

    fn reload_records(&mut self, cx: &mut Context<Self>) {
        let Some(workspace_id) = self.workspace_id.clone() else {
            self.loader.cancel();
            self.remote_load_task = None;
            self.records.clear();
            self.records_rev = self.records_rev.wrapping_add(1);
            self.indexed_cache = None;
            self.filtered_cache.invalidate();

            return;
        };

        if let Some(host_id) = self.host_id.clone() {
            self.loader.cancel();
            self.remote_load_gen = self.remote_load_gen.wrapping_add(1);
            let generation = self.remote_load_gen;

            let Some(manager) = self.store.read(cx).runtime().remote_peers() else {
                return;
            };

            let remote_peers = self.store.read(cx).remote_peers_store().clone();
            let host_for_load = host_id.clone();
            let ws_for_load = workspace_id.clone();

            let load_task = Tokio::spawn(cx, async move {
                manager
                    .list_chats(host_for_load, Some(ws_for_load), true, true)
                    .await
            });

            self.remote_load_task = Some(cx.spawn(async move |this, cx| {
                let res = load_task.await;

                let _ = this.update(cx, |this, cx| {
                    if this.remote_load_gen != generation
                        || this.host_id.as_ref() != Some(&host_id)
                        || this.workspace_id.as_ref() != Some(&workspace_id)
                    {
                        return;
                    }

                    match res {
                        Ok(Ok(summaries)) => {
                            let providers = remote_peers
                                .read(cx)
                                .peer(&host_id)
                                .map(|p| p.providers.clone())
                                .unwrap_or_default();

                            this.records = summaries
                                .into_iter()
                                .map(|s| remote_summary_to_chat_record(s, &providers))
                                .collect();
                            this.records_rev = this.records_rev.wrapping_add(1);
                            this.indexed_cache = None;
                            this.filtered_cache.invalidate();

                            if this.selected_index >= this.records.len() {
                                this.selected_index = 0;
                            }

                            cx.notify();
                        }
                        Ok(Err(err)) => {
                            this.overlays.toast_err(err.to_string(), None, cx);
                        }
                        Err(err) => {
                            this.overlays.toast_err(err.to_string(), None, cx);
                        }
                    }
                });
            }));

            return;
        }

        self.remote_load_task = None;

        let store = self.store.clone();

        self.loader.reload(
            &store,
            workspace_id,
            cx,
            |this, generation, ws_id, mut records, cx| {
                if !this.loader.accept(generation) || this.workspace_id.as_ref() != Some(&ws_id) {
                    return;
                }

                if this.mode == HistoryDialogMode::ResumeSession {
                    let active_chat_id = this.store.read(cx).active_chat_id().cloned();

                    records.sort_by(|left, right| {
                        let left_active = active_chat_id.as_ref() == Some(&left.chat_id);
                        let right_active = active_chat_id.as_ref() == Some(&right.chat_id);
                        chat_lifecycle_sort_rank(left.lifecycle, left_active)
                            .cmp(&chat_lifecycle_sort_rank(right.lifecycle, right_active))
                            .then_with(|| right.updated_at_ms.cmp(&left.updated_at_ms))
                    });
                }

                this.records = records;
                this.records_rev = this.records_rev.wrapping_add(1);
                this.indexed_cache = None;
                this.filtered_cache.invalidate();

                if this.selected_index >= this.records.len() {
                    this.selected_index = 0;
                }

                cx.notify();
            },
        );
    }

    pub(crate) fn activate_selected(&mut self, cx: &mut Context<Self>) {
        let target_pos = match self.mode {
            HistoryDialogMode::ProjectHistory => 0,
            HistoryDialogMode::ResumeSession => self.selected_index,
        };

        let target = self
            .ensure_filtered_indices(cx)
            .get(target_pos)
            .copied()
            .and_then(|idx| self.records.get(idx))
            .map(|record| (record.chat_id.clone(), record.lifecycle));

        if let Some((chat_id, lifecycle)) = target {
            self.activate_chat(&chat_id, lifecycle, cx);
        }
    }

    pub(super) fn activate_chat(
        &self,
        chat_id: &ChatId,
        lifecycle: ChatLifecycle,
        cx: &mut Context<Self>,
    ) {
        if let Some(host_id) = self.host_id.clone() {
            let remote_peers = self.store.read(cx).remote_peers_store().clone();

            if lifecycle == ChatLifecycle::Open {
                remote_peers.update(cx, |rp, cx| {
                    rp.select_remote_chat(host_id, chat_id.clone(), cx);
                });
                self.store.update(cx, |store, cx| {
                    store.set_surface(ActiveSurface::Workspace, cx);
                });
                self.overlays.update(cx, |overlays, cx| {
                    overlays.dismiss_dialogs(cx);
                });

                return;
            }

            let Some(manager) = self.store.read(cx).runtime().remote_peers() else {
                return;
            };

            let host_for_rpc = host_id.clone();
            let chat_for_rpc = chat_id.clone();
            let chat_for_select = chat_id.clone();
            let store = self.store.clone();
            let overlays = self.overlays.clone();

            let task = Tokio::spawn(cx, async move {
                manager
                    .request(
                        host_for_rpc,
                        RemoteCommand::ChatUnarchive {
                            chat_id: chat_for_rpc,
                        },
                    )
                    .await
            });

            cx.spawn(async move |_, cx| match task.await {
                Ok(Ok(_)) => {
                    cx.update(|cx| {
                        remote_peers.update(cx, |rp, cx| {
                            rp.select_remote_chat(host_id, chat_for_select, cx);
                        });
                        store.update(cx, |s, cx| {
                            s.set_surface(ActiveSurface::Workspace, cx);
                        });
                        overlays.update(cx, |o, cx| o.dismiss_dialogs(cx));
                        overlays.toast_ok(tr!(cx, "history.reopened_toast"), None, cx);
                    });
                }
                Ok(Err(err)) => {
                    overlays.toast_err_async(err.to_string(), None, cx);
                }
                Err(err) => {
                    overlays.toast_err_async(err.to_string(), None, cx);
                }
            })
            .detach();

            return;
        }

        match self.mode {
            HistoryDialogMode::ProjectHistory => {
                if lifecycle == ChatLifecycle::Open {
                    self.store.update(cx, |store, cx| {
                        store.select_chat(chat_id, cx);
                    });
                    self.overlays.update(cx, |overlays, cx| {
                        overlays.dismiss_dialogs(cx);
                    });

                    return;
                }

                reopen_chat_and_dismiss(
                    &self.store,
                    &self.overlays,
                    chat_id,
                    None,
                    Some("history.reopened_toast"),
                    "resume.restore_failed",
                    cx,
                );
            }
            HistoryDialogMode::ResumeSession => {
                reopen_chat_and_dismiss(
                    &self.store,
                    &self.overlays,
                    chat_id,
                    self.source_chat_id.as_ref(),
                    None,
                    "resume.restore_failed",
                    cx,
                );
            }
        }
    }

    fn move_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let count = self.ensure_filtered_indices(cx).len();
        let next =
            step_selectable_index(count, Some(self.selected_index), delta, |_| true).unwrap_or(0);

        if next != self.selected_index {
            self.selected_index = next;
            cx.notify();
        }
    }
}

impl Render for WorkspaceHistoryDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let current_ms = now_ms();

        let workspace_name = if let Some(host_id) = &self.host_id {
            let rp = self.store.read(cx).remote_peers_store().read(cx);

            rp.peer(host_id).map(|peer| {
                let ws_name = self
                    .workspace_id
                    .as_ref()
                    .and_then(|ws_id| peer.workspaces.iter().find(|w| &w.id == ws_id))
                    .map(|w| w.name.as_str())
                    .unwrap_or("");

                format!("{} / {ws_name}", peer.host_name)
            })
        } else {
            resolve_workspace_name(self.store.read(cx), self.workspace_id.as_ref())
        };

        let filter_key = self.ensure_indexed_rows(cx);

        let indexed_rows = &self
            .indexed_cache
            .as_ref()
            .expect("indexed cache populated above")
            .rows;

        let mode = self.mode;
        let filter = self.filter;

        let (filtered_indices, ()) =
            self.filtered_cache
                .get_or_compute(filter_key, &self.query, |tokens| {
                    (
                        filter_history_rows(mode, filter, indexed_rows, tokens, cx),
                        (),
                    )
                });

        let selected_index = self
            .selected_index
            .min(filtered_indices.len().saturating_sub(1));

        let row_gap = match self.mode {
            HistoryDialogMode::ProjectHistory => 4.0,
            HistoryDialogMode::ResumeSession => 2.0,
        };

        let mut list = v_stack(row_gap).pb(px(4.0));

        if filtered_indices.is_empty() {
            list = list.child(match self.mode {
                HistoryDialogMode::ProjectHistory => div()
                    .py(px(36.0))
                    .text_center()
                    .text_size(px(13.0))
                    .text_color(theme.fg_muted)
                    .child(tr!(cx, "history.empty"))
                    .into_any_element(),
                HistoryDialogMode::ResumeSession => picker_empty_state(
                    tr!(cx, "resume.empty"),
                    px(160.0),
                    Some("resume-session-empty"),
                    theme,
                ),
            });
        } else {
            for (index, &record_idx) in filtered_indices.iter().enumerate() {
                let record = &self.records[record_idx];
                let indexed = &indexed_rows[record_idx];

                let row = match self.mode {
                    HistoryDialogMode::ProjectHistory => Self::render_project_history_row(
                        &self.overlays,
                        self.host_id.as_ref(),
                        record,
                        indexed,
                        current_ms,
                        cx,
                    ),
                    HistoryDialogMode::ResumeSession => Self::render_resume_session_row(
                        index,
                        index == selected_index,
                        record,
                        indexed,
                        current_ms,
                        cx,
                    ),
                };

                list = list.child(row);
            }
        }

        let overlays_escape = self.overlays.clone();
        let overlays_close = self.overlays.clone();

        match self.mode {
            HistoryDialogMode::ProjectHistory => {
                let is_open = self.overlays.read(cx).is_project_history_open();
                let entity = cx.entity().downgrade();

                let filter_bar = SegmentedControl::for_value(
                    "project-history-filter",
                    &[
                        (HistoryFilter::All, tr!(cx, "history.filter_all")),
                        (HistoryFilter::Open, tr!(cx, "history.filter_open")),
                        (HistoryFilter::Closed, tr!(cx, "history.filter_closed")),
                        (HistoryFilter::Archived, tr!(cx, "history.filter_archived")),
                    ],
                    self.filter,
                    move |next, _window, cx| {
                        let _ = entity.update(cx, |this, cx| {
                            if this.filter != next {
                                this.filter = next;
                                cx.notify();
                            }
                        });
                    },
                );

                let import_ws_id = self.workspace_id.clone();
                let overlays_import = self.overlays.clone();
                let is_remote = self.host_id.is_some();

                let filter_row =
                    h_between_gap(8.0)
                        .w_full()
                        .child(filter_bar)
                        .when(!is_remote, |el| {
                            el.child(
                                Button::new(
                                    "project-history-import-external",
                                    tr!(cx, "external_sessions.import_from_history"),
                                )
                                .debug_selector(|| {
                                    "project-history-import-external-btn".to_string()
                                })
                                .size(UiSize::Xs)
                                .outline()
                                .icon(IconName::History)
                                .on_click(
                                    move |_ev, _window, cx| {
                                        overlays_import.update(cx, |overlays, cx| {
                                            overlays.open_external_sessions_settings(
                                                import_ws_id.clone(),
                                                cx,
                                            );
                                        });
                                    },
                                ),
                            )
                        });

                let body = SearchablePickerBody::new(
                    self.search_input.clone(),
                    "project-history-scroll",
                    self.scroll_handle.clone(),
                    px(340.0),
                    list,
                )
                .toolbar(filter_row)
                .on_escape(move |_window, cx| {
                    overlays_escape.update(cx, |overlays, cx| {
                        overlays.dismiss_dialogs(cx);
                    });
                });

                let ws_label = workspace_name.unwrap_or_default();

                picker_modal_dialog(
                    "project-history-modal",
                    px(600.0),
                    is_open,
                    tr!(cx, "history.title"),
                    Some(tr!(
                        cx,
                        "history.subtitle",
                        workspace = ws_label.as_str(),
                        count = self.records.len()
                    )),
                    body,
                    overlays_close,
                )
            }
            HistoryDialogMode::ResumeSession => {
                let is_open = self.overlays.read(cx).is_resume_session_open();
                let entity_move = cx.entity().downgrade();

                let title = match workspace_name {
                    Some(name) if !name.trim().is_empty() => {
                        tr!(cx, "resume.title_workspace", workspace = name)
                    }
                    _ => tr!(cx, "resume.title"),
                };

                let body = SearchablePickerBody::new(
                    self.search_input.clone(),
                    "resume-session-scroll",
                    self.scroll_handle.clone(),
                    px(300.0),
                    list,
                )
                .gap(px(12.0))
                .debug_selector("resume-session-modal")
                .on_move_selection(move |delta, _window, cx| {
                    let _ = entity_move.update(cx, |this, cx| {
                        this.move_selection(delta, cx);
                    });
                })
                .on_escape(move |_window, cx| {
                    overlays_escape.update(cx, |overlays, cx| {
                        overlays.dismiss_dialogs(cx);
                    });
                });

                picker_modal_dialog(
                    "resume-session-modal",
                    px(540.0),
                    is_open,
                    title,
                    None,
                    body,
                    overlays_close,
                )
            }
        }
    }
}

fn remote_summary_to_chat_record(
    summary: RemoteChatSummary,
    providers: &[RemoteProviderSummary],
) -> ChatRecord {
    let provider_type = providers
        .iter()
        .find(|p| p.id == summary.provider_id)
        .map(|p| p.provider_type)
        .unwrap_or(ProviderType::Claude);

    ChatRecord {
        chat_id: summary.chat_id.clone(),
        workspace_id: summary.workspace_id,
        provider_id: Some(summary.provider_id),
        provider_type,
        external_chat_id: ExternalChatId::from(summary.chat_id.as_str()),
        cwd: String::new(),
        title: summary.title,
        custom_title: summary.custom_title,
        lifecycle: summary.lifecycle,
        hibernated: summary.is_hibernated,
        pinned: summary.pinned,
        chat_type: ChatType::Main,
        parent_chat_id: summary.parent_chat_id,
        forked_from_turn: None,
        forked_from_item_id: None,
        pending_handoff_text: None,
        tab_order: 0,
        last_mode_id: None,
        last_model_id: None,
        last_thought_level: None,
        usage: None,
        plan: Vec::new(),
        backend_meta: ChatBackendMeta::default(),
        created_at_ms: summary.created_at_ms,
        updated_at_ms: summary.updated_at_ms,
        last_activity_at_ms: summary.last_activity_at_ms,
        archived_at_ms: (summary.lifecycle == ChatLifecycle::Archived)
            .then_some(summary.updated_at_ms),
    }
}
