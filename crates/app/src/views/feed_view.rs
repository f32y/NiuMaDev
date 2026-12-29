//! Multi-workspace Task Feed surface (`ActiveSurface::Feed`) rendering full-width tiled
//! Onyx `FeedTaskCard`s in two tiers:
//! 1. `Needs you`: rich expanded cards (`1-2` columns) for blocking approvals & plan reviews.
//! 2. `Tasks`: unified compact multi-column grid (`<= 1/3` width on desktop, scaling 3->4->5 cols)
//!    pinning `Working` agents at the head with flicker-free frozen slot ordering, followed by
//!    `Unread` and `Done` items.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, App, Context, Entity, FontWeight, InteractiveElement, IntoElement, ParentElement,
    Render, ScrollHandle, SharedString, Styled, Subscription, Task, Window, div, px,
};
use nmd_app_core::{ArtifactProceedPlan, InteractionSurface, plan_artifact_proceed};
use nmd_base::id::{ChatId, ProviderId, WorkspaceId};
use nmd_chat_ui::{
    FEED_CARD_COMPLETE_UNDO_MS, FeedBlockerPreview, FeedCardAction, FeedCardData, FeedCardLayout,
    FeedCardStatus, FeedPlanPreview, FeedTaskCard, FeedWorkingProgress,
};
use nmd_i18n::tr;
use nmd_protocol::chat::{ChatFeedBucket, PermissionDecision};
use nmd_ui::{
    ActiveTheme, Badge, EmptyState, Icon, IconName, InsetCanvas, ScrollArea, SegmentedControl,
    Select, SelectOption, UiTone, equal_width_row, h_between_gap, h_stack, text_el, v_stack,
};

use crate::app_runtime::now_ms;
use crate::app_state::{
    ActiveSurface, AppState, ChatSummary, display_chat_title, format_relative_time,
    next_relative_time_refresh_delay_ms,
};
use crate::utils::{resolve_provider_logo, schedule_relative_time_refresh};
use crate::views::app_actions::{cancel_turn, dispatch_prompt_response, open_target};
use crate::views::topbar_view::sidebar_occupied_width_px;
use crate::views::view_helpers::observe_active_theme_locale;
use crate::views::workspace_view::chat_session_host::PromptResponsePayload;
use crate::views::{INSET_MARGIN, ShellOverlayState};

const FEED_SCROLL_PAD_X: f32 = 24.0;
const FEED_SCROLL_PAD_Y: f32 = 20.0;
const NEEDS_YOU_GRID_GAP: f32 = 14.0;
const TASKS_GRID_GAP: f32 = 10.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
enum FeedStatusFilter {
    #[default]
    All,
    NeedsYou,
    Working,
    Done,
}

/// Assigns frozen monotonic slot numbers to `Working` chats so concurrent streaming updates
/// never reorder or flicker active cards in the Feed grid.
#[derive(Default)]
struct WorkingSlotTracker {
    slots: HashMap<ChatId, u64>,
    next_seq: u64,
}

impl WorkingSlotTracker {
    fn sync_and_sort(&mut self, chats: &[ChatSummary], working_indices: &mut [usize]) {
        let active_ids: HashSet<&ChatId> = working_indices
            .iter()
            .map(|&idx| &chats[idx].chat_id)
            .collect();

        self.slots.retain(|chat_id, _| active_ids.contains(chat_id));

        let mut newly_working: Vec<usize> = working_indices
            .iter()
            .copied()
            .filter(|&idx| !self.slots.contains_key(&chats[idx].chat_id))
            .collect();

        // Deterministic FIFO order for concurrently discovered working chats.
        newly_working.sort_by(|&a, &b| {
            chats[a]
                .created_at_ms
                .cmp(&chats[b].created_at_ms)
                .then_with(|| chats[a].chat_id.as_str().cmp(chats[b].chat_id.as_str()))
        });

        for idx in newly_working {
            let seq = self.next_seq;
            self.next_seq = self.next_seq.saturating_add(1);
            self.slots.insert(chats[idx].chat_id.clone(), seq);
        }

        working_indices.sort_by(|&a, &b| {
            let seq_a = self
                .slots
                .get(&chats[a].chat_id)
                .copied()
                .unwrap_or(u64::MAX);

            let seq_b = self
                .slots
                .get(&chats[b].chat_id)
                .copied()
                .unwrap_or(u64::MAX);

            seq_a
                .cmp(&seq_b)
                .then_with(|| chats[a].chat_id.as_str().cmp(chats[b].chat_id.as_str()))
        });
    }
}

struct PendingDoneEntry {
    started_at: Instant,
    _task: Task<()>,
}

struct CachedFeedModel {
    version: u64,
    workspaces: Vec<(WorkspaceId, String)>,
    workspace_names: HashMap<WorkspaceId, String>,
    workspace_roots: HashMap<WorkspaceId, String>,
    provider_icons: HashMap<ProviderId, String>,
    chats: Vec<ChatSummary>,
    needs_you: Vec<usize>,
    working: Vec<usize>,
    unread: Vec<usize>,
    earlier: Vec<usize>,
    /// Unified lower-section list ordered as `Working (frozen) -> Unread -> Done`.
    merged_tasks: Vec<usize>,
    dirty: bool,
}

impl Default for CachedFeedModel {
    fn default() -> Self {
        Self {
            version: 0,
            workspaces: Vec::new(),
            workspace_names: HashMap::new(),
            workspace_roots: HashMap::new(),
            provider_icons: HashMap::new(),
            chats: Vec::new(),
            needs_you: Vec::new(),
            working: Vec::new(),
            unread: Vec::new(),
            earlier: Vec::new(),
            merged_tasks: Vec::new(),
            dirty: true,
        }
    }
}

/// Revision- and filter-keyed projection of [`CachedFeedModel`] so 50ms undo countdown ticks,
/// hover repaints, and resize renders reuse pre-filtered indices and tab counts with zero
/// per-frame filtering or allocation.
#[derive(Default)]
struct CachedFilteredFeed {
    model_version: u64,
    status_filter: FeedStatusFilter,
    workspace_filter: Option<WorkspaceId>,
    valid: bool,
    ws_all_count: usize,
    ws_needs_you_count: usize,
    ws_working_count: usize,
    ws_done_tab_count: usize,
    visible_needs_you: Vec<usize>,
    visible_tasks: Vec<usize>,
    visible_working_count: usize,
    visible_unread_count: usize,
}

impl CachedFilteredFeed {
    fn ensure_synced(
        &mut self,
        model: &CachedFeedModel,
        status_filter: FeedStatusFilter,
        workspace_filter: &Option<WorkspaceId>,
    ) {
        if self.valid
            && self.model_version == model.version
            && self.status_filter == status_filter
            && &self.workspace_filter == workspace_filter
        {
            return;
        }

        let matches_ws = |idx: usize| -> bool {
            workspace_filter
                .as_ref()
                .is_none_or(|ws_id| &model.chats[idx].workspace_id == ws_id)
        };

        self.visible_needs_you.clear();
        self.visible_tasks.clear();

        self.ws_needs_you_count = model
            .needs_you
            .iter()
            .filter(|&&idx| matches_ws(idx))
            .count();

        self.ws_working_count = model.working.iter().filter(|&&idx| matches_ws(idx)).count();
        let ws_unread_count = model.unread.iter().filter(|&&idx| matches_ws(idx)).count();
        let ws_earlier_count = model.earlier.iter().filter(|&&idx| matches_ws(idx)).count();
        self.ws_done_tab_count = ws_unread_count + ws_earlier_count;
        self.ws_all_count =
            self.ws_needs_you_count + self.ws_working_count + self.ws_done_tab_count;

        if matches!(
            status_filter,
            FeedStatusFilter::All | FeedStatusFilter::NeedsYou
        ) {
            self.visible_needs_you.extend(
                model
                    .needs_you
                    .iter()
                    .copied()
                    .filter(|&idx| matches_ws(idx)),
            );
        }

        match status_filter {
            FeedStatusFilter::All => {
                self.visible_tasks.extend(
                    model
                        .merged_tasks
                        .iter()
                        .copied()
                        .filter(|&idx| matches_ws(idx)),
                );

                self.visible_working_count = self.ws_working_count;
                self.visible_unread_count = ws_unread_count;
            }
            FeedStatusFilter::NeedsYou => {
                self.visible_working_count = 0;
                self.visible_unread_count = 0;
            }
            FeedStatusFilter::Working => {
                self.visible_tasks
                    .extend(model.working.iter().copied().filter(|&idx| matches_ws(idx)));
                self.visible_working_count = self.visible_tasks.len();
                self.visible_unread_count = 0;
            }
            FeedStatusFilter::Done => {
                self.visible_tasks.extend(
                    model
                        .unread
                        .iter()
                        .chain(model.earlier.iter())
                        .copied()
                        .filter(|&idx| matches_ws(idx)),
                );

                self.visible_working_count = 0;
                self.visible_unread_count = ws_unread_count;
            }
        }

        self.model_version = model.version;
        self.status_filter = status_filter;
        self.workspace_filter = workspace_filter.clone();
        self.valid = true;
    }
}

pub(crate) struct FeedView {
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    scroll_handle: ScrollHandle,
    pending_done: HashMap<ChatId, PendingDoneEntry>,
    dismissed_chats: HashSet<ChatId>,
    submitting_permissions: HashSet<(ChatId, String)>,
    working_slots: WorkingSlotTracker,
    status_filter: FeedStatusFilter,
    workspace_filter: Option<WorkspaceId>,
    cached_model: CachedFeedModel,
    cached_filtered: CachedFilteredFeed,
    feed_active: bool,
    last_viewport_w: f32,
    last_grid_cols: (usize, usize),
    window_visible: bool,
    countdown_ticker: Option<Task<()>>,
    relative_time_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl FeedView {
    pub fn new(
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let (
            mut last_feed_revision,
            mut last_providers_revision,
            mut last_sidebar_open,
            mut last_sidebar_width_rev,
            initial_feed_active,
        ) = {
            let store_ref = store.read(cx);

            (
                store_ref.feed_revision(),
                store_ref.providers_revision(),
                store_ref.sidebar_open(),
                store_ref.sidebar_width_revision(),
                store_ref.active_surface() == ActiveSurface::Feed,
            )
        };

        let store_sub = cx.observe(&store, move |this, store, cx| {
            // Re-show a previously marked-done chat if it becomes busy or needs attention again.
            let store_ref = store.read(cx);
            let feed_active = store_ref.active_surface() == ActiveSurface::Feed;
            let feed_rev = store_ref.feed_revision();
            let providers_rev = store_ref.providers_revision();
            let sidebar_open = store_ref.sidebar_open();
            let sidebar_width = store_ref.sidebar_width();
            let sidebar_width_rev = store_ref.sidebar_width_revision();

            this.feed_active = feed_active;

            let data_changed =
                feed_rev != last_feed_revision || providers_rev != last_providers_revision;
            let layout_changed =
                sidebar_open != last_sidebar_open || sidebar_width_rev != last_sidebar_width_rev;

            if !data_changed && !layout_changed {
                return;
            }

            last_feed_revision = feed_rev;
            last_providers_revision = providers_rev;
            last_sidebar_open = sidebar_open;
            last_sidebar_width_rev = sidebar_width_rev;

            if data_changed {
                this.cached_model.dirty = true;

                if !this.dismissed_chats.is_empty() {
                    this.dismissed_chats.retain(|chat_id| {
                        store_ref
                            .feed_visible_chats()
                            .find(|c| &c.chat_id == chat_id)
                            .is_some_and(should_keep_dismissed)
                    });
                }

                if feed_active || this.relative_time_task.is_some() {
                    this.sync_relative_time_timer(cx);
                }

                if feed_active {
                    cx.notify();
                }

                return;
            }

            // Sidebar open/drag changes only need a FeedView re-render when crossing a grid
            // column breakpoint; flex rows resize smoothly without re-running render().
            if feed_active && this.last_viewport_w > 0.0 {
                let next_content_w =
                    feed_content_width(this.last_viewport_w, sidebar_open, sidebar_width);

                let next_cols = (
                    feed_needs_you_columns(
                        next_content_w,
                        this.cached_filtered.visible_needs_you.len(),
                    ),
                    feed_tasks_grid_columns(next_content_w),
                );

                if next_cols != this.last_grid_cols {
                    cx.notify();
                }
            }
        });

        let [theme_sub, locale_sub] = observe_active_theme_locale(cx, |this| this.feed_active);
        let window_runtime = store.read(cx).window_runtime().clone();
        let window_visible = window_runtime.read(cx).window_visible();

        let window_runtime_sub = cx.observe(&window_runtime, |this, rt, cx| {
            let visible = rt.read(cx).window_visible();

            if this.window_visible == visible {
                return;
            }

            this.window_visible = visible;
            this.sync_relative_time_timer(cx);

            if visible && this.feed_active {
                cx.notify();
            }
        });

        let mut view = Self {
            store,
            overlays,
            scroll_handle: ScrollHandle::new(),
            pending_done: HashMap::new(),
            dismissed_chats: HashSet::new(),
            submitting_permissions: HashSet::new(),
            working_slots: WorkingSlotTracker::default(),
            status_filter: FeedStatusFilter::All,
            workspace_filter: None,
            cached_model: CachedFeedModel::default(),
            cached_filtered: CachedFilteredFeed::default(),
            feed_active: initial_feed_active,
            last_viewport_w: 0.0,
            last_grid_cols: (1, 1),
            window_visible,
            countdown_ticker: None,
            relative_time_task: None,
            _subscriptions: vec![store_sub, window_runtime_sub, theme_sub, locale_sub],
        };
        view.sync_relative_time_timer(cx);

        view
    }

    fn sync_relative_time_timer(&mut self, cx: &mut Context<Self>) {
        self.relative_time_task = None;

        if !self.window_visible {
            return;
        }

        let store_ref = self.store.read(cx);

        if store_ref.active_surface() != ActiveSurface::Feed {
            return;
        }

        let current_ms = now_ms();

        let Some(delay_ms) = store_ref
            .feed_visible_chats()
            .filter(|chat| !self.dismissed_chats.contains(&chat.chat_id))
            .map(|chat| next_relative_time_refresh_delay_ms(chat.updated_at_ms, current_ms))
            .min()
        else {
            return;
        };

        self.relative_time_task = Some(schedule_relative_time_refresh(delay_ms, cx, |this, cx| {
            this.relative_time_task = None;

            if !this.window_visible {
                return;
            }

            this.sync_relative_time_timer(cx);

            if this.store.read(cx).active_surface() == ActiveSurface::Feed {
                cx.notify();
            }
        }));
    }

    fn start_mark_done(&mut self, chat_id: ChatId, cx: &mut Context<Self>) {
        if self.pending_done.contains_key(&chat_id) {
            return;
        }
        if cx.reduce_motion() {
            self.finish_mark_done(&chat_id, cx);
            return;
        }

        let target = chat_id.clone();

        let task = cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(FEED_CARD_COMPLETE_UNDO_MS))
                .await;
            let _ = this.update(cx, |this, cx| {
                this.finish_mark_done(&target, cx);
            });
        });

        self.pending_done.insert(
            chat_id,
            PendingDoneEntry {
                started_at: Instant::now(),
                _task: task,
            },
        );

        self.ensure_countdown_ticker(cx);
        cx.notify();
    }

    fn undo_mark_done(&mut self, chat_id: &ChatId, cx: &mut Context<Self>) {
        if self.pending_done.remove(chat_id).is_some() {
            if self.pending_done.is_empty() {
                self.countdown_ticker = None;
            }
            cx.notify();
        }
    }

    fn finish_mark_done(&mut self, chat_id: &ChatId, cx: &mut Context<Self>) {
        self.pending_done.remove(chat_id);
        self.dismissed_chats.insert(chat_id.clone());
        self.cached_model.dirty = true;

        if self.pending_done.is_empty() {
            self.countdown_ticker = None;
        }

        let chat_id_owned = chat_id.clone();
        self.store.update(cx, |store, cx| {
            store.mark_chat_read(&chat_id_owned, cx);
        });
        cx.notify();
    }

    fn ensure_countdown_ticker(&mut self, cx: &mut Context<Self>) {
        if self.countdown_ticker.is_some() || self.pending_done.is_empty() {
            return;
        }

        self.countdown_ticker = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(50))
                    .await;

                let keep_running = this
                    .update(cx, |this, cx| {
                        if this.pending_done.is_empty() {
                            this.countdown_ticker = None;
                            return false;
                        }

                        if this.window_visible
                            && this.store.read(cx).active_surface() == ActiveSurface::Feed
                        {
                            cx.notify();
                        }

                        true
                    })
                    .unwrap_or(false);

                if !keep_running {
                    break;
                }
            }
        }));
    }

    fn build_card_data(
        &self,
        chat: &ChatSummary,
        workspace_name: &str,
        current_ms: u64,
        cx: &App,
    ) -> FeedCardData {
        let status = classify_feed_status(chat);

        let provider_icon = self
            .cached_model
            .provider_icons
            .get(&chat.provider_id)
            .map(String::as_str);
        let provider_logo = resolve_provider_logo(Some(chat.provider_type), provider_icon);

        let working = if status == FeedCardStatus::Working {
            let current_step = chat
                .activity
                .active_plan_step
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| SharedString::from(s.to_string()))
                .unwrap_or_else(|| {
                    if chat.activity.active_background_task_count > 0 {
                        tr!(
                            cx,
                            "background_task.running_multiple",
                            count = chat.activity.active_background_task_count
                        )
                    } else if chat.activity.active_subagent_count > 0 {
                        tr!(
                            cx,
                            "subagent.active_bar_multiple",
                            count = chat.activity.active_subagent_count
                        )
                    } else {
                        tr!(cx, "chat.working")
                    }
                });

            Some(FeedWorkingProgress {
                completed: chat.activity.plan_completed,
                total: chat.activity.plan_total,
                current_step,
            })
        } else {
            None
        };

        let plan = chat
            .activity
            .plan_artifact_title
            .as_ref()
            .map(|title| FeedPlanPreview {
                title: SharedString::from(title.clone()),
                summary: chat
                    .activity
                    .plan_artifact_summary
                    .clone()
                    .map(SharedString::from),
                path: chat
                    .activity
                    .plan_artifact_path
                    .clone()
                    .map(SharedString::from),
                awaiting_review: chat.activity.plan_artifact_awaiting_review,
            });

        let blocker =
            chat.activity
                .pending_blocker_title
                .as_ref()
                .map(|title| FeedBlockerPreview {
                    title: SharedString::from(title.clone()),
                    detail: chat
                        .activity
                        .pending_blocker_detail
                        .clone()
                        .map(SharedString::from),
                    approve_label: None,
                    deny_label: None,
                });

        let completing_remaining = self.pending_done.get(&chat.chat_id).map(|entry| {
            let elapsed = entry.started_at.elapsed().as_secs_f32() * 1000.0;
            (1.0 - elapsed / FEED_CARD_COMPLETE_UNDO_MS as f32).clamp(0.0, 1.0)
        });

        FeedCardData {
            chat_id: chat.chat_id.clone(),
            title: display_chat_title(&chat.title, cx),
            workspace_name: SharedString::from(workspace_name.to_string()),
            provider_logo,
            status,
            active_subagents: chat.activity.active_subagent_count,
            active_background_tasks: chat.activity.active_background_task_count,
            changed_files: chat.activity.changed_files,
            relative_time: SharedString::from(format_relative_time(chat.updated_at_ms, current_ms)),
            latest_preview: chat.activity.latest_preview.clone().map(SharedString::from),
            working,
            plan,
            blocker,
            completing_remaining,
        }
    }

    fn submit_permission_response(
        &mut self,
        chat_id: ChatId,
        request_id: String,
        decision: PermissionDecision,
        cx: &mut Context<Self>,
    ) {
        let key = (chat_id.clone(), request_id.clone());

        if !self.submitting_permissions.insert(key.clone()) {
            return;
        }

        let weak_self = cx.weak_entity();

        dispatch_prompt_response(
            &self.store,
            &self.overlays,
            chat_id,
            request_id,
            PromptResponsePayload::Permission(decision),
            cx,
            move |_result, async_cx| {
                let _ = weak_self.update(async_cx, |this, _cx| {
                    this.submitting_permissions.remove(&key);
                });
            },
        );
    }

    fn permission_action(
        &self,
        chat_id: &ChatId,
        req_id: String,
        decision: PermissionDecision,
        cx: &Context<Self>,
    ) -> FeedCardAction {
        let entity = cx.entity().clone();
        let target_chat = chat_id.clone();

        Rc::new(move |_window: &mut Window, cx: &mut App| {
            let chat_id = target_chat.clone();
            let req = req_id.clone();
            let decision = decision.clone();
            entity.update(cx, |this, cx| {
                this.submit_permission_response(chat_id, req, decision, cx);
            });
        })
    }

    fn render_card(
        &self,
        chat: &ChatSummary,
        workspace_name: &str,
        workspace_root: Option<&str>,
        layout: FeedCardLayout,
        current_ms: u64,
        cx: &Context<Self>,
    ) -> AnyElement {
        let data = self.build_card_data(chat, workspace_name, current_ms, cx);
        let chat_id_open = chat.chat_id.clone();
        let store_open = self.store.clone();

        let on_open: FeedCardAction = Rc::new(move |_window, cx| {
            let target = chat_id_open.clone();
            store_open.update(cx, |store, cx| {
                store.select_chat(&target, cx);
            });
        });

        let chat_cwd = (!chat.cwd.trim().is_empty()).then(|| chat.cwd.clone());
        let ws_root_owned = workspace_root.map(str::to_string);

        let on_view_plan: Option<FeedCardAction> =
            chat.activity.plan_artifact_path.clone().map(|path| {
                Rc::new(move |_window: &mut Window, cx: &mut App| {
                    open_target(
                        &path,
                        false,
                        chat_cwd.as_deref(),
                        ws_root_owned.as_deref(),
                        cx,
                    );
                }) as FeedCardAction
            });

        let on_approve_proceed: Option<FeedCardAction> = if let (Some(req_id), Some(opt_id)) = (
            chat.activity.pending_permission_request_id.clone(),
            chat.activity.pending_approve_option_id.clone(),
        ) {
            Some(self.permission_action(
                &chat.chat_id,
                req_id,
                PermissionDecision::Selected { option_id: opt_id },
                cx,
            ))
        } else if chat.activity.plan_artifact_awaiting_review {
            let plan = plan_artifact_proceed(
                InteractionSurface::FeedCard,
                chat.chat_id.clone(),
                None,
                chat.activity.plan_artifact_title.as_deref(),
            );

            let store = self.store.clone();

            Some(Rc::new(move |_window: &mut Window, cx: &mut App| {
                if let ArtifactProceedPlan::SelectChatForReview { chat_id } = &plan {
                    store.update(cx, |store, cx| {
                        store.select_chat(chat_id, cx);
                    });
                }
            }) as FeedCardAction)
        } else {
            None
        };

        let on_deny_blocker: Option<FeedCardAction> = chat
            .activity
            .pending_permission_request_id
            .clone()
            .map(|req_id| {
                let decision = chat
                    .activity
                    .pending_deny_decision
                    .clone()
                    .unwrap_or(PermissionDecision::Cancelled);

                self.permission_action(&chat.chat_id, req_id, decision, cx)
            });

        let on_pause: Option<FeedCardAction> = if data.status == FeedCardStatus::Working {
            let store = self.store.clone();
            let overlays = self.overlays.clone();
            let target_chat = chat.chat_id.clone();

            Some(Rc::new(move |_window: &mut Window, cx: &mut App| {
                cancel_turn(&store, &overlays, target_chat.clone(), cx);
            }) as FeedCardAction)
        } else {
            None
        };

        let entity_done = cx.entity().clone();
        let chat_id_done = chat.chat_id.clone();

        let on_mark_done: FeedCardAction = Rc::new(move |_window, cx| {
            let target = chat_id_done.clone();
            entity_done.update(cx, |this, cx| {
                this.start_mark_done(target, cx);
            });
        });

        let entity_undo = cx.entity().clone();
        let chat_id_undo = chat.chat_id.clone();

        let on_undo_done: FeedCardAction = Rc::new(move |_window, cx| {
            entity_undo.update(cx, |this, cx| {
                this.undo_mark_done(&chat_id_undo, cx);
            });
        });

        FeedTaskCard::new(
            SharedString::from(format!("feed-card-{}", chat.chat_id.as_str())),
            data,
        )
        .layout(layout)
        .on_open(Some(on_open))
        .on_view_plan(on_view_plan)
        .on_approve_proceed(on_approve_proceed)
        .on_deny_blocker(on_deny_blocker)
        .on_pause(on_pause)
        .on_mark_done(Some(on_mark_done))
        .on_undo_done(Some(on_undo_done))
        .into_any_element()
    }
}

pub(crate) fn classify_feed_status(chat: &ChatSummary) -> FeedCardStatus {
    FeedCardStatus::from(chat.feed_bucket())
}

fn should_keep_dismissed(chat: &ChatSummary) -> bool {
    chat.feed_bucket() == ChatFeedBucket::Earlier
}

fn feed_content_width(viewport_w: f32, sidebar_open: bool, sidebar_width: f32) -> f32 {
    let sidebar_w = sidebar_occupied_width_px(sidebar_open, sidebar_width);
    (viewport_w - sidebar_w - INSET_MARGIN - FEED_SCROLL_PAD_X * 2.0).max(320.0)
}

/// Computes the responsive column count for the top `Needs you` section.
/// A lone blocker spans full width as a clean priority banner; 2+ blockers tile into 2 columns
/// once enough horizontal room is available.
fn feed_needs_you_columns(content_width: f32, item_count: usize) -> usize {
    if item_count <= 1 || content_width < 920.0 {
        1
    } else {
        2
    }
}

/// Computes the responsive column count for the merged `Tasks` (`Working / Unread / Done`) grid.
/// Keeps every card at `<= 1/3` width on desktop viewports (`>= 920px`), scaling `3 -> 4 -> 5`.
fn feed_tasks_grid_columns(content_width: f32) -> usize {
    if content_width < 640.0 {
        1
    } else if content_width < 920.0 {
        2
    } else if content_width < 1320.0 {
        3
    } else if content_width < 1840.0 {
        4
    } else {
        5
    }
}

struct FeedPartitions {
    needs_you: Vec<usize>,
    working: Vec<usize>,
    unread: Vec<usize>,
    earlier: Vec<usize>,
    merged_tasks: Vec<usize>,
}

/// Partitions `chats` into feed sections while freezing relative positions among `Working` chats
/// via `working_slots` so streaming status updates do not reshuffle active cards.
fn partition_feed_chats(
    chats: &[ChatSummary],
    working_slots: &mut WorkingSlotTracker,
) -> FeedPartitions {
    let mut needs_you = Vec::new();
    let mut working = Vec::new();
    let mut unread = Vec::new();
    let mut earlier = Vec::new();

    for (idx, chat) in chats.iter().enumerate() {
        match classify_feed_status(chat) {
            FeedCardStatus::NeedsYou => needs_you.push(idx),
            FeedCardStatus::Working => working.push(idx),
            FeedCardStatus::Unread => unread.push(idx),
            FeedCardStatus::Done => earlier.push(idx),
        }
    }

    let sort_recent = |indices: &mut Vec<usize>| {
        indices.sort_by(|&a, &b| {
            Reverse(chats[a].updated_at_ms)
                .cmp(&Reverse(chats[b].updated_at_ms))
                .then_with(|| chats[a].chat_id.as_str().cmp(chats[b].chat_id.as_str()))
        });
    };

    sort_recent(&mut needs_you);
    working_slots.sync_and_sort(chats, &mut working);
    sort_recent(&mut unread);
    sort_recent(&mut earlier);

    let mut merged_tasks = Vec::with_capacity(working.len() + unread.len() + earlier.len());
    merged_tasks.extend_from_slice(&working);
    merged_tasks.extend_from_slice(&unread);
    merged_tasks.extend_from_slice(&earlier);

    FeedPartitions {
        needs_you,
        working,
        unread,
        earlier,
        merged_tasks,
    }
}

/// Renders a list of cards into an equal-width multi-column grid, padding any partial final row
/// with invisible flex spacers so trailing cards preserve the exact `1 / cols` tile width.
fn render_card_grid(cols: usize, gap: f32, cards: Vec<AnyElement>) -> AnyElement {
    let cols = cols.max(1);
    let mut grid = v_stack(gap).w_full();
    let mut iter = cards.into_iter();

    loop {
        let mut row: Vec<AnyElement> = iter.by_ref().take(cols).collect();

        if row.is_empty() {
            break;
        }

        while row.len() < cols {
            row.push(div().w_full().into_any_element());
        }

        grid = grid.child(equal_width_row(gap, row));
    }

    grid.into_any_element()
}

fn format_filter_tab_label(label: SharedString, count: usize) -> SharedString {
    if count > 0 {
        SharedString::from(format!("{label} {count}"))
    } else {
        label
    }
}

impl FeedView {
    fn ensure_feed_model(&mut self, cx: &App) {
        if !self.cached_model.dirty {
            return;
        }

        let store_ref = self.store.read(cx);
        self.cached_model.workspaces.clear();
        self.cached_model.workspace_names.clear();
        self.cached_model.workspace_roots.clear();
        self.cached_model.provider_icons.clear();

        for ws in store_ref.workspaces() {
            self.cached_model
                .workspaces
                .push((ws.id.clone(), ws.name.clone()));
            self.cached_model
                .workspace_names
                .insert(ws.id.clone(), ws.name.clone());
            self.cached_model
                .workspace_roots
                .insert(ws.id.clone(), ws.root_path.clone());
        }

        if let Some(selected_ws) = &self.workspace_filter
            && !self.cached_model.workspace_names.contains_key(selected_ws)
        {
            self.workspace_filter = None;
        }

        for provider in store_ref.providers() {
            self.cached_model
                .provider_icons
                .insert(provider.id.clone(), provider.icon.clone());
        }

        self.cached_model.chats.clear();

        self.cached_model.chats.extend(
            store_ref
                .feed_visible_chats()
                .filter(|chat| !self.dismissed_chats.contains(&chat.chat_id))
                .cloned(),
        );

        let partitions = partition_feed_chats(&self.cached_model.chats, &mut self.working_slots);
        self.cached_model.needs_you = partitions.needs_you;
        self.cached_model.working = partitions.working;
        self.cached_model.unread = partitions.unread;
        self.cached_model.earlier = partitions.earlier;
        self.cached_model.merged_tasks = partitions.merged_tasks;
        self.cached_model.version = self.cached_model.version.wrapping_add(1);
        self.cached_model.dirty = false;
    }

    fn render_card_for_index(
        &self,
        chat_idx: usize,
        layout: FeedCardLayout,
        current_ms: u64,
        cx: &Context<Self>,
    ) -> AnyElement {
        let model = &self.cached_model;
        let chat = &model.chats[chat_idx];

        let ws_name = model
            .workspace_names
            .get(&chat.workspace_id)
            .map(String::as_str)
            .unwrap_or("");

        let ws_root = model
            .workspace_roots
            .get(&chat.workspace_id)
            .map(String::as_str);

        self.render_card(chat, ws_name, ws_root, layout, current_ms, cx)
    }
}

impl Render for FeedView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_feed_model(cx);

        self.cached_filtered.ensure_synced(
            &self.cached_model,
            self.status_filter,
            &self.workspace_filter,
        );

        let theme = cx.theme();
        let current_ms = now_ms();

        let (sidebar_open, sidebar_width) = {
            let store_ref = self.store.read(cx);
            (store_ref.sidebar_open(), store_ref.sidebar_width())
        };

        let viewport_w = f32::from(window.viewport_size().width);
        let content_w = feed_content_width(viewport_w, sidebar_open, sidebar_width);
        let needs_cols =
            feed_needs_you_columns(content_w, self.cached_filtered.visible_needs_you.len());
        let task_cols = feed_tasks_grid_columns(content_w);
        self.last_viewport_w = viewport_w;
        self.last_grid_cols = (needs_cols, task_cols);

        let model = &self.cached_model;
        let filtered = &self.cached_filtered;
        let has_any_chats = !model.chats.is_empty();

        let mut header = h_between_gap(12.0)
            .w_full()
            .flex_wrap()
            .pb(px(12.0))
            .border_b_1()
            .border_color(theme.border_subtle)
            .child(
                v_stack(3.0)
                    .child(
                        h_stack(8.0)
                            .child(
                                Icon::new(IconName::Layers)
                                    .size(px(18.0))
                                    .color(theme.accent),
                            )
                            .child(
                                text_el(19.0, theme.fg_primary, tr!(cx, "feed.title"))
                                    .font_weight(FontWeight::SEMIBOLD),
                            ),
                    )
                    .child(text_el(12.5, theme.fg_muted, tr!(cx, "feed.subtitle"))),
            );

        // Keep empty-feed renders allocation-free: skip building filter controls when empty.
        if has_any_chats {
            let entity_status = cx.entity().clone();

            let status_tabs = [
                (
                    FeedStatusFilter::All,
                    format_filter_tab_label(tr!(cx, "feed.filter_all"), filtered.ws_all_count),
                ),
                (
                    FeedStatusFilter::NeedsYou,
                    format_filter_tab_label(
                        tr!(cx, "feed.status_needs_you"),
                        filtered.ws_needs_you_count,
                    ),
                ),
                (
                    FeedStatusFilter::Working,
                    format_filter_tab_label(
                        tr!(cx, "feed.status_working"),
                        filtered.ws_working_count,
                    ),
                ),
                (
                    FeedStatusFilter::Done,
                    format_filter_tab_label(
                        tr!(cx, "feed.status_done"),
                        filtered.ws_done_tab_count,
                    ),
                ),
            ];

            let mut header_controls = h_stack(8.0).flex_wrap().child(
                SegmentedControl::for_value(
                    "feed-status-filter",
                    &status_tabs,
                    self.status_filter,
                    move |next_filter, _window, cx| {
                        entity_status.update(cx, |this, cx| {
                            if this.status_filter != next_filter {
                                this.status_filter = next_filter;
                                cx.notify();
                            }
                        });
                    },
                )
                .compact(true),
            );

            if model.workspaces.len() > 1 {
                let mut ws_values: Vec<Option<WorkspaceId>> =
                    Vec::with_capacity(model.workspaces.len() + 1);
                let mut ws_options: Vec<SelectOption> =
                    Vec::with_capacity(model.workspaces.len() + 1);

                ws_values.push(None);
                ws_options.push(SelectOption::new(tr!(cx, "feed.filter_all_workspaces")));

                for (ws_id, ws_name) in &model.workspaces {
                    ws_values.push(Some(ws_id.clone()));
                    ws_options.push(SelectOption::new(ws_name.clone()));
                }

                let entity_ws = cx.entity().clone();

                header_controls = header_controls.child(
                    Select::for_value(
                        "feed-workspace-filter",
                        ws_values,
                        ws_options,
                        &self.workspace_filter,
                        move |next_ws, _window, cx| {
                            let next_ws = next_ws.clone();

                            entity_ws.update(cx, |this, cx| {
                                if this.workspace_filter != next_ws {
                                    this.workspace_filter = next_ws;
                                    cx.notify();
                                }
                            });
                        },
                    )
                    .compact(true)
                    .min_width(px(144.0)),
                );
            }

            header = header.child(header_controls);
        }

        let mut column = v_stack(18.0).w_full().child(header);

        if !has_any_chats {
            column = column.child(
                div().pt(px(48.0)).child(
                    EmptyState::new(IconName::CircleCheck, tr!(cx, "feed.empty_title"))
                        .description(tr!(cx, "feed.empty_desc")),
                ),
            );
        } else if filtered.visible_needs_you.is_empty() && filtered.visible_tasks.is_empty() {
            column = column.child(
                div().pt(px(48.0)).child(
                    EmptyState::new(
                        IconName::SlidersHorizontal,
                        tr!(cx, "feed.empty_filtered_title"),
                    )
                    .description(tr!(cx, "feed.empty_filtered_desc")),
                ),
            );
        } else {
            // Tier 1: Needs you (rich expanded cards, 1-col full-width banner or 2-col tiled grid).
            if !filtered.visible_needs_you.is_empty() {
                let cards: Vec<AnyElement> = filtered
                    .visible_needs_you
                    .iter()
                    .map(|&idx| {
                        self.render_card_for_index(idx, FeedCardLayout::Expanded, current_ms, cx)
                    })
                    .collect();

                let needs_section = v_stack(10.0)
                    .w_full()
                    .child(
                        h_stack(8.0)
                            .child(
                                text_el(12.5, theme.fg_primary, tr!(cx, "feed.section_needs_you"))
                                    .font_weight(FontWeight::SEMIBOLD),
                            )
                            .child(
                                Badge::new(filtered.visible_needs_you.len().to_string())
                                    .tone(UiTone::Warn),
                            ),
                    )
                    .child(render_card_grid(needs_cols, NEEDS_YOU_GRID_GAP, cards));

                column = column.child(needs_section);
            }

            // Tier 2: Unified Tasks grid (Working pinned at head -> Unread -> Done), <= 1/3 width.
            if !filtered.visible_tasks.is_empty() {
                let cards: Vec<AnyElement> = filtered
                    .visible_tasks
                    .iter()
                    .map(|&idx| {
                        self.render_card_for_index(idx, FeedCardLayout::Compact, current_ms, cx)
                    })
                    .collect();

                let section_title = match self.status_filter {
                    FeedStatusFilter::Working => tr!(cx, "feed.section_working"),
                    FeedStatusFilter::Done => tr!(cx, "feed.section_earlier"),
                    FeedStatusFilter::All | FeedStatusFilter::NeedsYou => {
                        tr!(cx, "feed.section_tasks")
                    }
                };

                let tasks_section = v_stack(10.0)
                    .w_full()
                    .child(
                        h_stack(8.0)
                            .child(
                                text_el(12.5, theme.fg_primary, section_title)
                                    .font_weight(FontWeight::SEMIBOLD),
                            )
                            .child(
                                Badge::new(filtered.visible_tasks.len().to_string())
                                    .tone(UiTone::Neutral),
                            )
                            .when(
                                self.status_filter == FeedStatusFilter::All
                                    && filtered.visible_working_count > 0,
                                |el| {
                                    el.child(
                                        Badge::new(format!(
                                            "{} {}",
                                            filtered.visible_working_count,
                                            tr!(cx, "feed.status_working")
                                        ))
                                        .tone(UiTone::Accent),
                                    )
                                },
                            )
                            .when(
                                self.status_filter != FeedStatusFilter::Working
                                    && filtered.visible_unread_count > 0,
                                |el| {
                                    el.child(
                                        Badge::new(format!(
                                            "{} {}",
                                            filtered.visible_unread_count,
                                            tr!(cx, "feed.status_unread")
                                        ))
                                        .tone(UiTone::Accent),
                                    )
                                },
                            ),
                    )
                    .child(render_card_grid(task_cols, TASKS_GRID_GAP, cards));

                column = column.child(tasks_section);
            }
        }

        div()
            .debug_selector(|| "feed-view-root".to_string())
            .flex()
            .flex_1()
            .size_full()
            .min_w_0()
            .min_h_0()
            .pr(px(INSET_MARGIN))
            .pb(px(INSET_MARGIN))
            .child(
                InsetCanvas::new().child(
                    ScrollArea::new("feed-view-scroll", self.scroll_handle.clone())
                        .pad_xy(FEED_SCROLL_PAD_X, FEED_SCROLL_PAD_Y)
                        .child(column),
                ),
            )
    }
}

#[cfg(test)]
mod tests {
    use nmd_base::id::{ChatId, ProviderId, WorkspaceId};
    use nmd_protocol::chat::ChatPhase;
    use nmd_protocol::provider::ProviderType;

    use super::{
        WorkingSlotTracker, feed_needs_you_columns, feed_tasks_grid_columns, partition_feed_chats,
    };
    use crate::app_state::{ChatActivitySummary, ChatSummary};

    fn make_chat(
        id: &str,
        phase: ChatPhase,
        created_at_ms: u64,
        updated_at_ms: u64,
    ) -> ChatSummary {
        ChatSummary {
            chat_id: ChatId::from(id),
            workspace_id: WorkspaceId::from("ws-1"),
            provider_id: ProviderId::from("claude"),
            provider_type: ProviderType::Claude,
            cwd: "/tmp".to_string(),
            auto_title: id.to_string(),
            title: id.to_string(),
            has_custom_title: false,
            phase,
            hibernated: false,
            pinned: false,
            has_external_update: false,
            activity: ChatActivitySummary::default(),
            last_mode_id: None,
            last_model_id: None,
            last_thought_level: None,
            parent_chat_id: None,
            forked_from_turn: None,
            forked_from_item_id: None,
            created_at_ms,
            updated_at_ms,
            last_activity_at_ms: Some(updated_at_ms),
            bot_id: None,
            persisted: true,
        }
    }

    #[test]
    fn working_cards_keep_frozen_order_across_streaming_updates() {
        let mut tracker = WorkingSlotTracker::default();

        let mut chats = vec![
            make_chat("done-old", ChatPhase::Idle, 10, 50),
            make_chat("work-a", ChatPhase::Prompting, 100, 110),
            make_chat("work-b", ChatPhase::Prompting, 200, 210),
            make_chat("work-c", ChatPhase::Prompting, 300, 310),
            make_chat("done-new", ChatPhase::Idle, 40, 400),
        ];
        chats[4].activity.has_unread = true;

        let p1 = partition_feed_chats(&chats, &mut tracker);

        let working_ids: Vec<&str> = p1
            .working
            .iter()
            .map(|&i| chats[i].chat_id.as_str())
            .collect();

        let merged_ids: Vec<&str> = p1
            .merged_tasks
            .iter()
            .map(|&i| chats[i].chat_id.as_str())
            .collect();

        assert_eq!(working_ids, vec!["work-a", "work-b", "work-c"]);
        assert_eq!(
            merged_ids,
            vec!["work-a", "work-b", "work-c", "done-new", "done-old"]
        );

        // Streaming status updates reverse `updated_at_ms` among Working chats; positions must not jump.
        chats[3].updated_at_ms = 9_999; // work-c updated newest
        chats[1].updated_at_ms = 1_000; // work-a updated oldest
        chats[2].updated_at_ms = 5_000; // work-b updated middle

        let p2 = partition_feed_chats(&chats, &mut tracker);

        let working_ids2: Vec<&str> = p2
            .working
            .iter()
            .map(|&i| chats[i].chat_id.as_str())
            .collect();
        assert_eq!(working_ids2, vec!["work-a", "work-b", "work-c"]);

        // Starting a new working chat appends it to the tail without shifting existing active cards.
        chats.push(make_chat("work-d", ChatPhase::Prompting, 50, 10_500));
        let p3 = partition_feed_chats(&chats, &mut tracker);

        let working_ids3: Vec<&str> = p3
            .working
            .iter()
            .map(|&i| chats[i].chat_id.as_str())
            .collect();
        assert_eq!(working_ids3, vec!["work-a", "work-b", "work-c", "work-d"]);

        // When work-b settles into unread, remaining active cards preserve exact relative order
        // and work-b appears immediately after the active cluster.
        chats[2].phase = ChatPhase::Idle;
        chats[2].activity.has_unread = true;
        chats[2].updated_at_ms = 12_000;

        let p4 = partition_feed_chats(&chats, &mut tracker);

        let working_ids4: Vec<&str> = p4
            .working
            .iter()
            .map(|&i| chats[i].chat_id.as_str())
            .collect();

        let merged_ids4: Vec<&str> = p4
            .merged_tasks
            .iter()
            .map(|&i| chats[i].chat_id.as_str())
            .collect();

        assert_eq!(working_ids4, vec!["work-a", "work-c", "work-d"]);
        assert_eq!(
            merged_ids4,
            vec![
                "work-a", "work-c", "work-d", "work-b", "done-new", "done-old"
            ]
        );

        // If work-b becomes Prompting again later, it gets a fresh slot at the tail of Working.
        chats[2].phase = ChatPhase::Prompting;
        chats[2].activity.has_unread = false;
        let p5 = partition_feed_chats(&chats, &mut tracker);

        let working_ids5: Vec<&str> = p5
            .working
            .iter()
            .map(|&i| chats[i].chat_id.as_str())
            .collect();
        assert_eq!(working_ids5, vec!["work-a", "work-c", "work-d", "work-b"]);
    }

    #[test]
    fn responsive_grid_columns_keep_done_cards_at_most_one_third_width_on_desktop() {
        assert_eq!(feed_tasks_grid_columns(500.0), 1);
        assert_eq!(feed_tasks_grid_columns(800.0), 2);
        assert_eq!(feed_tasks_grid_columns(960.0), 3);
        assert_eq!(feed_tasks_grid_columns(1280.0), 3);
        assert_eq!(feed_tasks_grid_columns(1560.0), 4);
        assert_eq!(feed_tasks_grid_columns(1920.0), 5);

        assert_eq!(feed_needs_you_columns(1600.0, 1), 1);
        assert_eq!(feed_needs_you_columns(1600.0, 2), 2);
        assert_eq!(feed_needs_you_columns(800.0, 3), 1);
    }
}
