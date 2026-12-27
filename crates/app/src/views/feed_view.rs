//! Multi-workspace Task Feed surface (`ActiveSurface::Feed`) rendering Onyx `FeedTaskCard`s
//! grouped by `Needs you -> Working -> Unread -> Earlier`, with inline approvals, pause,
//! plan jump, and 2200ms undoable mark-done countdown.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, App, Context, Entity, FontWeight, InteractiveElement, IntoElement, ParentElement,
    Render, ScrollHandle, SharedString, Styled, Subscription, Task, Window, div, px,
};
use nmd_app_core::{ArtifactProceedPlan, InteractionSurface, plan_artifact_proceed};
use nmd_base::id::{ChatId, ProviderId, WorkspaceId};
use nmd_chat_ui::{
    FEED_CARD_COMPLETE_UNDO_MS, FeedBlockerPreview, FeedCardAction, FeedCardData, FeedCardStatus,
    FeedPlanPreview, FeedTaskCard, FeedWorkingProgress,
};
use nmd_i18n::tr;
use nmd_protocol::chat::{ChatFeedBucket, PermissionDecision};
use nmd_ui::{
    ActiveTheme, Badge, EmptyState, Icon, IconName, InsetCanvas, ScrollArea, UiTone, h_between_gap,
    h_stack, text_el, v_stack,
};

use crate::app_runtime::now_ms;
use crate::app_state::{
    ActiveSurface, AppState, ChatSummary, display_chat_title, format_relative_time,
    next_relative_time_refresh_delay_ms,
};
use crate::utils::{resolve_provider_logo, schedule_relative_time_refresh};
use crate::views::app_actions::{cancel_turn, dispatch_prompt_response, open_target};
use crate::views::settings_helpers::observe_theme_locale;
use crate::views::workspace_view::chat_session_host::PromptResponsePayload;
use crate::views::{INSET_MARGIN, ShellOverlayState};

struct PendingDoneEntry {
    started_at: Instant,
    _task: Task<()>,
}

struct CachedFeedModel {
    workspace_names: HashMap<WorkspaceId, String>,
    workspace_roots: HashMap<WorkspaceId, String>,
    provider_icons: HashMap<ProviderId, String>,
    chats: Vec<ChatSummary>,
    needs_you: Vec<usize>,
    working: Vec<usize>,
    unread: Vec<usize>,
    earlier: Vec<usize>,
    dirty: bool,
}

impl Default for CachedFeedModel {
    fn default() -> Self {
        Self {
            workspace_names: HashMap::new(),
            workspace_roots: HashMap::new(),
            provider_icons: HashMap::new(),
            chats: Vec::new(),
            needs_you: Vec::new(),
            working: Vec::new(),
            unread: Vec::new(),
            earlier: Vec::new(),
            dirty: true,
        }
    }
}

pub(crate) struct FeedView {
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    scroll_handle: ScrollHandle,
    pending_done: HashMap<ChatId, PendingDoneEntry>,
    dismissed_chats: HashSet<ChatId>,
    submitting_permissions: HashSet<(ChatId, String)>,
    cached_model: CachedFeedModel,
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
        let (mut last_feed_revision, mut last_providers_revision) = {
            let store_ref = store.read(cx);
            (store_ref.feed_revision(), store_ref.providers_revision())
        };

        let store_sub = cx.observe(&store, move |this, store, cx| {
            // Re-show a previously marked-done chat if it becomes busy or needs attention again.
            let store_ref = store.read(cx);
            let feed_rev = store_ref.feed_revision();
            let providers_rev = store_ref.providers_revision();

            if feed_rev == last_feed_revision && providers_rev == last_providers_revision {
                return;
            }

            last_feed_revision = feed_rev;
            last_providers_revision = providers_rev;
            this.cached_model.dirty = true;

            if !this.dismissed_chats.is_empty() {
                this.dismissed_chats.retain(|chat_id| {
                    store_ref
                        .feed_visible_chats()
                        .find(|c| &c.chat_id == chat_id)
                        .is_some_and(should_keep_dismissed)
                });
            }

            let feed_active = store_ref.active_surface() == ActiveSurface::Feed;

            if feed_active || this.relative_time_task.is_some() {
                this.sync_relative_time_timer(cx);
            }
            if feed_active {
                cx.notify();
            }
        });

        let [theme_sub, locale_sub] = observe_theme_locale(cx);
        let window_runtime = store.read(cx).window_runtime().clone();
        let window_visible = window_runtime.read(cx).window_visible();

        let window_runtime_sub = cx.observe(&window_runtime, |this, rt, cx| {
            let visible = rt.read(cx).window_visible();

            if this.window_visible == visible {
                return;
            }

            this.window_visible = visible;
            this.sync_relative_time_timer(cx);

            if visible && this.store.read(cx).active_surface() == ActiveSurface::Feed {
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
            cached_model: CachedFeedModel::default(),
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

impl FeedView {
    fn ensure_feed_model(&mut self, cx: &App) {
        if !self.cached_model.dirty {
            return;
        }

        let store_ref = self.store.read(cx);
        self.cached_model.workspace_names.clear();
        self.cached_model.workspace_roots.clear();
        self.cached_model.provider_icons.clear();

        for ws in store_ref.workspaces() {
            self.cached_model
                .workspace_names
                .insert(ws.id.clone(), ws.name.clone());
            self.cached_model
                .workspace_roots
                .insert(ws.id.clone(), ws.root_path.clone());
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

        self.cached_model
            .chats
            .sort_by_key(|chat| Reverse(chat.updated_at_ms));
        self.cached_model.needs_you.clear();
        self.cached_model.working.clear();
        self.cached_model.unread.clear();
        self.cached_model.earlier.clear();

        for (idx, chat) in self.cached_model.chats.iter().enumerate() {
            match classify_feed_status(chat) {
                FeedCardStatus::NeedsYou => self.cached_model.needs_you.push(idx),
                FeedCardStatus::Working => self.cached_model.working.push(idx),
                FeedCardStatus::Unread => self.cached_model.unread.push(idx),
                FeedCardStatus::Done => self.cached_model.earlier.push(idx),
            }
        }

        self.cached_model.dirty = false;
    }
}

impl Render for FeedView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_feed_model(cx);
        let theme = cx.theme();
        let current_ms = now_ms();
        let model = &self.cached_model;

        let mut column = v_stack(20.0).w_full().max_w(px(760.0)).child(
            v_stack(4.0)
                .child(
                    h_between_gap(12.0)
                        .child(
                            h_stack(8.0)
                                .child(
                                    Icon::new(IconName::Layers)
                                        .size(px(18.0))
                                        .color(theme.accent),
                                )
                                .child(
                                    text_el(20.0, theme.fg_primary, tr!(cx, "feed.title"))
                                        .font_weight(FontWeight::SEMIBOLD),
                                ),
                        )
                        .child(
                            h_stack(6.0)
                                .when(!model.needs_you.is_empty(), |el| {
                                    el.child(
                                        Badge::new(format!(
                                            "{} {}",
                                            model.needs_you.len(),
                                            tr!(cx, "feed.status_needs_you")
                                        ))
                                        .tone(UiTone::Warn),
                                    )
                                })
                                .when(!model.working.is_empty(), |el| {
                                    el.child(
                                        Badge::new(format!(
                                            "{} {}",
                                            model.working.len(),
                                            tr!(cx, "feed.status_working")
                                        ))
                                        .tone(UiTone::Accent),
                                    )
                                }),
                        ),
                )
                .child(text_el(13.0, theme.fg_muted, tr!(cx, "feed.subtitle"))),
        );

        let mut sections: Vec<(SharedString, UiTone, &[usize])> = Vec::new();

        if !model.needs_you.is_empty() {
            sections.push((
                tr!(cx, "feed.section_needs_you"),
                UiTone::Warn,
                &model.needs_you,
            ));
        }

        if !model.working.is_empty() {
            sections.push((
                tr!(cx, "feed.section_working"),
                UiTone::Accent,
                &model.working,
            ));
        }

        if !model.unread.is_empty() {
            sections.push((
                tr!(cx, "feed.section_unread"),
                UiTone::Accent,
                &model.unread,
            ));
        }

        if !model.earlier.is_empty() {
            sections.push((
                tr!(cx, "feed.section_earlier"),
                UiTone::Neutral,
                &model.earlier,
            ));
        }

        if sections.is_empty() {
            column = column.child(
                div().pt(px(40.0)).child(
                    EmptyState::new(IconName::CircleCheck, tr!(cx, "feed.empty_title"))
                        .description(tr!(cx, "feed.empty_desc")),
                ),
            );
        } else {
            for (heading, tone, group) in sections {
                let mut group_col = v_stack(10.0).w_full().child(
                    h_stack(8.0)
                        .child(
                            text_el(12.0, theme.fg_secondary, heading)
                                .font_weight(FontWeight::SEMIBOLD),
                        )
                        .child(Badge::new(group.len().to_string()).tone(tone)),
                );

                for &chat_idx in group {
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
                    group_col =
                        group_col.child(self.render_card(chat, ws_name, ws_root, current_ms, cx));
                }

                column = column.child(group_col);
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
                        .pad_xy(28.0, 24.0)
                        .child(div().flex().justify_center().w_full().child(column)),
                ),
            )
    }
}

trait FluentWhen: Sized {
    fn when(self, condition: bool, f: impl FnOnce(Self) -> Self) -> Self {
        if condition { f(self) } else { self }
    }
}

impl<T> FluentWhen for T {}

#[cfg(test)]
mod tests {
    use nmd_base::id::{ChatId, ProviderId, WorkspaceId};
    use nmd_chat_ui::FeedCardStatus;
    use nmd_protocol::chat::ChatPhase;
    use nmd_protocol::provider::ProviderType;

    use super::{classify_feed_status, should_keep_dismissed};
    use crate::app_state::{ChatActivitySummary, ChatSummary};

    fn sample_chat() -> ChatSummary {
        ChatSummary {
            chat_id: ChatId::from("chat-1"),
            workspace_id: WorkspaceId::from("ws-1"),
            provider_id: ProviderId::from("claude"),
            provider_type: ProviderType::Claude,
            cwd: "/tmp/ws".to_string(),
            auto_title: "Chat".to_string(),
            title: "Chat".to_string(),
            has_custom_title: false,
            phase: ChatPhase::Ready,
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
            created_at_ms: 1,
            updated_at_ms: 1,
            last_activity_at_ms: Some(1),
            bot_id: None,
            persisted: true,
        }
    }

    #[test]
    fn dismissed_chats_only_stay_hidden_while_in_earlier_bucket() {
        let idle = sample_chat();
        assert!(should_keep_dismissed(&idle));
        assert_eq!(classify_feed_status(&idle), FeedCardStatus::Done);

        let mut blocker = sample_chat();
        blocker.activity.pending_blocker_title = Some("Confirm action".into());
        assert!(!should_keep_dismissed(&blocker));
        assert_eq!(classify_feed_status(&blocker), FeedCardStatus::NeedsYou);

        let mut subagent = sample_chat();
        subagent.activity.active_subagent_count = 1;
        assert!(!should_keep_dismissed(&subagent));
        assert_eq!(classify_feed_status(&subagent), FeedCardStatus::Working);

        let mut bg_task = sample_chat();
        bg_task.activity.active_background_task_count = 1;
        assert!(!should_keep_dismissed(&bg_task));
        assert_eq!(classify_feed_status(&bg_task), FeedCardStatus::Working);

        let mut unread = sample_chat();
        unread.activity.has_unread = true;
        assert!(!should_keep_dismissed(&unread));
        assert_eq!(classify_feed_status(&unread), FeedCardStatus::Unread);
    }
}
