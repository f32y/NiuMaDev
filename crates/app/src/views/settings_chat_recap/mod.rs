//! Local Chat Recap settings panel mounted inside `SettingsDialog -> Agent -> Chat Recap`.
//!
//! Queries `transcript_item_stats` off-thread on the SQLite WAL reader pool, skips all redraws
//! while inactive, and avoids adding any background polling or global observers to `AppState`.

mod breakdowns;
mod charts;
mod helpers;

use std::time::Duration;

use chrono::{Local, NaiveDate};
use gpui::{
    ClipboardItem, Context, Entity, FontWeight, InteractiveElement, IntoElement, ParentElement,
    Render, SharedString, StatefulInteractiveElement, Styled, Subscription, Task, Window, div, px,
};
use nmd_base::format::{format_compact_tokens, format_elapsed_duration_ms, format_integer_grouped};
use nmd_base::id::WorkspaceId;
use nmd_chat_ui::ProviderLogo;
use nmd_i18n::{ResolvedLocale, UiLocale, tr};
use nmd_protocol::chat_recap::{
    CHAT_RECAP_DEFAULT_TOP_SESSIONS_LIMIT, ChatRecapQuery, ChatRecapSnapshot, RecapBucketPoint,
    RecapGranularity, RecapSessionRow,
};
use nmd_protocol::workspace::ChatLifecycle;
use nmd_ui::{
    ActiveTheme, Banner, Button, Card, Disableable, EmptyState, Icon, IconButton, IconName,
    OVERLAY_PRIORITY_DIALOG, SegmentOption, SegmentedControl, Select, SelectAlign, SelectOption,
    Spinner, Theme, UiSize, UiTone,
};

use self::breakdowns::{
    KpiCardProps, render_harness_breakdown, render_kpi_card, render_model_breakdown_card,
    render_tool_breakdown_card, render_top_sessions_card, render_workspace_breakdown_card,
};
use self::charts::{
    RecapChartMode, render_activity_chart, render_rhythm_heatmap_card, render_text_mix_card,
};
use self::helpers::{
    build_markdown_recap, build_period_window, can_step_next, format_delta_badge,
    format_period_title, is_current_period, shift_anchor_date,
};
use crate::app_state::AppState;
use crate::views::ShellOverlayState;
use crate::views::settings_helpers::OverlayToastExt;

#[derive(Clone, Debug, PartialEq, Eq)]
struct CachedRecapDerivedKey {
    snapshot_seq: u64,
    granularity: RecapGranularity,
    anchor_date: NaiveDate,
    locale: ResolvedLocale,
}

#[derive(Clone, Debug)]
struct CachedRecapDerived {
    period_title: String,
    peak_bucket: Option<RecapBucketPoint>,
    top_harness_name: Option<String>,
    top_harness_share: Option<SharedString>,
}

pub(crate) struct ChatRecapSettingsPanel {
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    active: bool,
    granularity: RecapGranularity,
    anchor_date: NaiveDate,
    harness_filter: Option<String>,
    workspace_filter: Option<WorkspaceId>,
    include_bots: bool,
    chart_mode: RecapChartMode,
    harness_select_open: bool,
    workspace_select_open: bool,
    sessions_expanded: bool,
    snapshot: Option<ChatRecapSnapshot>,
    snapshot_seq: u64,
    cached_derived: Option<(CachedRecapDerivedKey, CachedRecapDerived)>,
    loading: bool,
    error: Option<String>,
    request_seq: u64,
    backfill_poll_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl ChatRecapSettingsPanel {
    pub(crate) fn new(
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let theme_sub = cx.observe_global::<Theme>(|this, cx| {
            if this.active {
                cx.notify();
            }
        });

        let locale_sub = cx.observe_global::<UiLocale>(|this, cx| {
            if this.active {
                this.reload(cx);
            }
        });

        Self {
            store,
            overlays,
            active: false,
            granularity: RecapGranularity::Week,
            anchor_date: Local::now().date_naive(),
            harness_filter: None,
            workspace_filter: None,
            include_bots: false,
            chart_mode: RecapChartMode::Activity,
            harness_select_open: false,
            workspace_select_open: false,
            sessions_expanded: false,
            snapshot: None,
            snapshot_seq: 0,
            cached_derived: None,
            loading: false,
            error: None,
            request_seq: 0,
            backfill_poll_task: None,
            _subscriptions: vec![theme_sub, locale_sub],
        }
    }

    pub(crate) fn on_activated(&mut self, cx: &mut Context<Self>) {
        self.active = true;

        let today = Local::now().date_naive();

        if self.anchor_date > today {
            self.anchor_date = today;
        }

        // Kick off idempotent background backfill in case this is a freshly migrated database.
        self.store.read(cx).runtime().start_recap_stats_backfill(cx);

        self.reload(cx);
    }

    pub(crate) fn on_deactivated(&mut self) {
        self.active = false;
        self.harness_select_open = false;
        self.workspace_select_open = false;
        self.backfill_poll_task = None;
        self.request_seq = self.request_seq.wrapping_add(1);
    }

    pub(crate) fn close_popovers(&mut self, cx: &mut Context<Self>) {
        if self.harness_select_open || self.workspace_select_open {
            self.harness_select_open = false;
            self.workspace_select_open = false;

            cx.notify();
        }
    }

    #[cfg(test)]
    pub(crate) fn set_granularity_for_test(
        &mut self,
        granularity: RecapGranularity,
        cx: &mut Context<Self>,
    ) {
        if self.granularity != granularity {
            self.granularity = granularity;

            self.reload(cx);
        }
    }

    #[cfg(test)]
    pub(crate) fn snapshot_for_test(&self) -> Option<&ChatRecapSnapshot> {
        self.snapshot.as_ref()
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        self.reload_inner(false, cx);
    }

    fn reload_inner(&mut self, silent: bool, cx: &mut Context<Self>) {
        let locale = cx.global::<UiLocale>().0;
        let window = build_period_window(self.granularity, self.anchor_date, locale);

        let query = ChatRecapQuery {
            granularity: self.granularity,
            start_ms: window.start_ms,
            end_ms: window.end_ms,
            prev_start_ms: window.prev_start_ms,
            prev_end_ms: window.prev_end_ms,
            buckets: window.buckets,
            harness_filter: self.harness_filter.clone(),
            workspace_id: self.workspace_filter.clone(),
            include_bots: self.include_bots,
            top_sessions_limit: CHAT_RECAP_DEFAULT_TOP_SESSIONS_LIMIT,
        };

        self.request_seq = self.request_seq.wrapping_add(1);

        let seq = self.request_seq;
        let runtime = self.store.read(cx).runtime().clone();

        self.backfill_poll_task = None;

        // Avoid speculative pre-query redraws when refreshing existing data or polling backfill;
        // only paint an immediate loading state on initial cold load before any snapshot exists.
        if !silent {
            let show_initial_spinner = self.snapshot.is_none() && !self.loading;

            self.loading = true;

            if show_initial_spinner {
                cx.notify();
            }
        }

        cx.spawn(async move |this, cx| {
            let result = runtime.query_chat_recap(query).await;

            let _ = this.update(cx, |this, cx| {
                if !this.active || this.request_seq != seq {
                    return;
                }

                let was_showing_spinner = this.loading && this.snapshot.is_none();

                if !silent {
                    this.loading = false;
                }

                match result {
                    Ok(snapshot) => {
                        let needs_poll = !snapshot.backfill.done;

                        let data_changed = this
                            .snapshot
                            .as_ref()
                            .is_none_or(|prev| !prev.content_eq(&snapshot));

                        let error_cleared = this.error.take().is_some();

                        if data_changed {
                            this.snapshot = Some(snapshot);
                            this.snapshot_seq = this.snapshot_seq.wrapping_add(1);
                        }

                        if needs_poll {
                            this.schedule_backfill_refresh(cx);
                        }

                        if data_changed || error_cleared || was_showing_spinner {
                            cx.notify();
                        }
                    }
                    Err(err) => {
                        let next_error = Some(err.to_string());

                        if this.error != next_error || was_showing_spinner {
                            this.error = next_error;

                            cx.notify();
                        }
                    }
                }
            });
        })
        .detach();
    }

    fn schedule_backfill_refresh(&mut self, cx: &mut Context<Self>) {
        let seq = self.request_seq;

        self.backfill_poll_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(900))
                .await;

            let _ = this.update(cx, |this, cx| {
                if this.active && this.request_seq == seq {
                    this.reload_inner(true, cx);
                }
            });
        }));
    }

    fn ensure_derived_cache(&mut self, locale: ResolvedLocale) -> &CachedRecapDerived {
        let key = CachedRecapDerivedKey {
            snapshot_seq: self.snapshot_seq,
            granularity: self.granularity,
            anchor_date: self.anchor_date,
            locale,
        };

        let cache_hit = self
            .cached_derived
            .as_ref()
            .is_some_and(|(cached_key, _)| *cached_key == key);

        if !cache_hit {
            let period_title = format_period_title(self.granularity, self.anchor_date, locale);

            let (peak_bucket, top_harness_name, top_harness_share) = match self.snapshot.as_ref() {
                Some(snap) => {
                    let peak = snap.peak_bucket().cloned();

                    let (name, share) = match snap.top_harness() {
                        Some(top) => {
                            let total_h_prompts: u64 = snap
                                .harnesses
                                .iter()
                                .map(|h| h.prompt_count)
                                .fold(0, u64::saturating_add);

                            let pct = (total_h_prompts > 0).then(|| {
                                let val = ((top.prompt_count as f64 / total_h_prompts as f64)
                                    * 100.0)
                                    .round() as u32;

                                SharedString::from(format!("{val}%"))
                            });

                            (Some(top.name.clone()), pct)
                        }
                        None => (None, None),
                    };

                    (peak, name, share)
                }
                None => (None, None, None),
            };

            self.cached_derived = Some((
                key,
                CachedRecapDerived {
                    period_title,
                    peak_bucket,
                    top_harness_name,
                    top_harness_share,
                },
            ));
        }

        &self
            .cached_derived
            .as_ref()
            .expect("derived cache just populated")
            .1
    }

    fn copy_markdown_summary(&mut self, cx: &mut Context<Self>) {
        let Some(snapshot) = self.snapshot.as_ref() else {
            return;
        };

        let locale = cx.global::<UiLocale>().0;
        let period_title = format_period_title(self.granularity, self.anchor_date, locale);
        let markdown = build_markdown_recap(snapshot, &period_title, locale);

        cx.write_to_clipboard(ClipboardItem::new_string(markdown));

        self.overlays
            .toast_ok(tr!(cx, "chat_recap.copied_toast"), None, cx);
    }

    fn open_session(&mut self, session: RecapSessionRow, cx: &mut Context<Self>) {
        let reopen_task = self.store.update(cx, |store, cx| {
            if session.lifecycle == ChatLifecycle::Open {
                store.select_chat(&session.chat_id, cx);

                None
            } else {
                Some(store.reopen_chat_from_history(&session.chat_id, cx))
            }
        });

        if let Some(task) = reopen_task {
            let overlays = self.overlays.clone();

            cx.spawn(async move |_this, cx| {
                let res = task.await;

                cx.update(|cx| match res {
                    Ok(_) => {
                        overlays.update(cx, |overlays, cx| {
                            overlays.dismiss_dialogs(cx);
                        });
                    }
                    Err(err) => {
                        overlays.toast_err(
                            tr!(cx, "resume.restore_failed"),
                            Some(SharedString::from(err.to_string())),
                            cx,
                        );
                    }
                });
            })
            .detach();
        } else {
            self.overlays.update(cx, |overlays, cx| {
                overlays.dismiss_dialogs(cx);
            });
        }
    }
}

impl Render for ChatRecapSettingsPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let locale = cx.global::<UiLocale>().0;
        let today = Local::now().date_naive();
        let at_current = is_current_period(self.granularity, self.anchor_date, today);
        let can_next = can_step_next(self.granularity, self.anchor_date, today);

        let (period_title, peak_bucket, top_harness_name, top_harness_share) = {
            let derived = self.ensure_derived_cache(locale);

            (
                derived.period_title.clone(),
                derived.peak_bucket.clone(),
                derived.top_harness_name.clone(),
                derived.top_harness_share.clone(),
            )
        };

        // 1. Period granularity + calendar navigation bar.
        let selected_granularity_idx = RecapGranularity::ALL
            .iter()
            .position(|&g| g == self.granularity)
            .unwrap_or(1);

        let granularity_control = SegmentedControl::new(
            "chat-recap-granularity",
            vec![
                SegmentOption::text(tr!(cx, "chat_recap.granularity_day")),
                SegmentOption::text(tr!(cx, "chat_recap.granularity_week")),
                SegmentOption::text(tr!(cx, "chat_recap.granularity_month")),
            ],
            selected_granularity_idx,
        )
        .compact(true)
        .on_select(cx.listener(|this, &idx: &usize, _window, cx| {
            if let Some(&next) = RecapGranularity::ALL.get(idx)
                && this.granularity != next
            {
                this.granularity = next;
                this.sessions_expanded = false;

                this.reload(cx);
            }
        }));

        let current_jump_label = match self.granularity {
            RecapGranularity::Day => tr!(cx, "chat_recap.jump_today"),
            RecapGranularity::Week => tr!(cx, "chat_recap.jump_this_week"),
            RecapGranularity::Month => tr!(cx, "chat_recap.jump_this_month"),
        };

        let mut period_nav = div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .child(
                IconButton::new("chat-recap-prev-period", IconName::ChevronLeft)
                    .size(UiSize::Xs)
                    .outline()
                    .on_click(cx.listener(|this, _event, _window, cx| {
                        this.anchor_date =
                            shift_anchor_date(this.granularity, this.anchor_date, -1);

                        this.sessions_expanded = false;

                        this.reload(cx);
                    })),
            )
            .child(
                div()
                    .px(px(8.0))
                    .text_size(px(12.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.fg_primary)
                    .whitespace_nowrap()
                    .child(period_title),
            )
            .child(
                IconButton::new("chat-recap-next-period", IconName::ChevronRight)
                    .size(UiSize::Xs)
                    .outline()
                    .disabled(!can_next)
                    .on_click(cx.listener(|this, _event, _window, cx| {
                        let today = Local::now().date_naive();

                        if can_step_next(this.granularity, this.anchor_date, today) {
                            let shifted = shift_anchor_date(this.granularity, this.anchor_date, 1);

                            this.anchor_date = shifted.min(today);
                            this.sessions_expanded = false;

                            this.reload(cx);
                        }
                    })),
            );

        if !at_current {
            period_nav = period_nav.child(
                Button::new("chat-recap-jump-current", current_jump_label)
                    .outline()
                    .size(UiSize::Xs)
                    .on_click(cx.listener(|this, _event, _window, cx| {
                        this.anchor_date = Local::now().date_naive();
                        this.sessions_expanded = false;

                        this.reload(cx);
                    })),
            );
        }

        let header_bar = div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .child(granularity_control)
            .child(period_nav);

        // 2. Filter & action bar (Harness select, Workspace select, Include Bots chip, Copy, Refresh).
        let mut harness_keys: Vec<Option<String>> = vec![None];

        let mut harness_options = vec![
            SelectOption::new(tr!(cx, "chat_recap.all_harnesses")).leading_icon(IconName::Layers),
        ];

        if let Some(snap) = &self.snapshot {
            for h in &snap.available_harnesses {
                let logo = ProviderLogo::from_icon_key(&h.icon_key);

                harness_keys.push(Some(h.filter_key.clone()));

                harness_options.push(
                    SelectOption::new(h.name.clone())
                        .leading_svg_path(ProviderLogo::asset_path_or_fallback(logo)),
                );
            }
        }

        let selected_harness_idx = harness_keys
            .iter()
            .position(|k| k == &self.harness_filter)
            .unwrap_or(0);

        let harness_select = Select::new(
            "chat-recap-harness-select",
            harness_options,
            selected_harness_idx,
            self.harness_select_open,
        )
        .align(SelectAlign::Left)
        .min_width(px(142.0))
        .priority(OVERLAY_PRIORITY_DIALOG + 5)
        .on_open_change(cx.listener(|this, &open: &bool, _window, cx| {
            if this.harness_select_open != open {
                this.harness_select_open = open;

                if open {
                    this.workspace_select_open = false;
                }

                cx.notify();
            }
        }))
        .on_select(cx.listener(move |this, &idx: &usize, _window, cx| {
            let was_open = this.harness_select_open;

            this.harness_select_open = false;

            if let Some(next) = harness_keys.get(idx).cloned()
                && this.harness_filter != next
            {
                this.harness_filter = next;
                this.sessions_expanded = false;

                this.reload(cx);
            } else if was_open {
                cx.notify();
            }
        }));

        let mut ws_keys: Vec<Option<WorkspaceId>> = vec![None];

        let mut ws_options = vec![
            SelectOption::new(tr!(cx, "chat_recap.all_workspaces")).leading_icon(IconName::Folder),
        ];

        if let Some(snap) = &self.snapshot {
            for ws in &snap.available_workspaces {
                ws_keys.push(Some(ws.workspace_id.clone()));
                ws_options.push(SelectOption::new(ws.name.clone()).leading_icon(IconName::Folder));
            }
        }

        let selected_ws_idx = ws_keys
            .iter()
            .position(|k| k == &self.workspace_filter)
            .unwrap_or(0);

        let ws_select = Select::new(
            "chat-recap-workspace-select",
            ws_options,
            selected_ws_idx,
            self.workspace_select_open,
        )
        .align(SelectAlign::Left)
        .min_width(px(142.0))
        .priority(OVERLAY_PRIORITY_DIALOG + 5)
        .on_open_change(cx.listener(|this, &open: &bool, _window, cx| {
            if this.workspace_select_open != open {
                this.workspace_select_open = open;

                if open {
                    this.harness_select_open = false;
                }

                cx.notify();
            }
        }))
        .on_select(cx.listener(move |this, &idx: &usize, _window, cx| {
            let was_open = this.workspace_select_open;

            this.workspace_select_open = false;

            if let Some(next) = ws_keys.get(idx).cloned()
                && this.workspace_filter != next
            {
                this.workspace_filter = next;
                this.sessions_expanded = false;

                this.reload(cx);
            } else if was_open {
                cx.notify();
            }
        }));

        let bots_toggle_bg = if self.include_bots {
            theme.accent.opacity(0.14)
        } else {
            theme.bg_panel
        };

        let bots_toggle_border = if self.include_bots {
            theme.accent
        } else {
            theme.border_subtle
        };

        let bots_toggle_fg = if self.include_bots {
            theme.accent
        } else {
            theme.fg_muted
        };

        let bots_chip = div()
            .id("chat-recap-include-bots")
            .flex()
            .items_center()
            .gap(px(5.0))
            .h(px(28.0))
            .px(px(9.0))
            .rounded(px(7.0))
            .border_1()
            .border_color(bots_toggle_border)
            .bg(bots_toggle_bg)
            .text_size(px(11.0))
            .font_weight(FontWeight::MEDIUM)
            .text_color(bots_toggle_fg)
            .cursor_pointer()
            .on_click(cx.listener(|this, _event, _window, cx| {
                this.include_bots = !this.include_bots;
                this.sessions_expanded = false;

                this.reload(cx);
            }))
            .child(
                Icon::new(IconName::Bot)
                    .size(px(12.5))
                    .color(bots_toggle_fg),
            )
            .child(tr!(cx, "chat_recap.include_bots"));

        let has_data = self
            .snapshot
            .as_ref()
            .is_some_and(|s| s.summary.has_activity());

        let copy_btn = Button::new("chat-recap-copy-md", tr!(cx, "chat_recap.copy_markdown"))
            .outline()
            .size(UiSize::Sm)
            .icon(IconName::Copy)
            .disabled(!has_data)
            .on_click(cx.listener(|this, _event, _window, cx| {
                this.copy_markdown_summary(cx);
            }));

        let refresh_btn = Button::new("chat-recap-refresh", tr!(cx, "chat_recap.refresh"))
            .outline()
            .size(UiSize::Sm)
            .icon(IconName::RefreshCw)
            .disabled(self.loading)
            .on_click(cx.listener(|this, _event, _window, cx| {
                this.reload(cx);
            }));

        let filter_bar = div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.0))
                    .child(harness_select)
                    .child(ws_select)
                    .child(bots_chip),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(copy_btn)
                    .child(refresh_btn),
            );

        let mut root = div()
            .id("settings-chat-recap-section")
            .debug_selector(|| "settings-chat-recap-section".to_string())
            .flex()
            .flex_col()
            .gap(px(14.0))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(header_bar)
                    .child(filter_bar),
            );

        if let Some(err) = self.error.as_deref() {
            root = root.child(
                Banner::new(
                    UiTone::Danger,
                    tr!(cx, "chat_recap.load_error", error = err),
                )
                .icon(IconName::CircleAlert)
                .compact(),
            );
        }

        if let Some(snap) = &self.snapshot
            && !snap.backfill.done
        {
            root = root.child(
                Banner::new(
                    UiTone::Accent,
                    tr!(
                        cx,
                        "chat_recap.indexing_banner",
                        pct = snap.backfill.progress_percent()
                    ),
                )
                .icon(IconName::LoaderCircle)
                .compact(),
            );
        }

        let Some(snapshot) = self.snapshot.as_ref() else {
            if self.loading {
                root = root.child(
                    Card::new().hairline().padding(28.0).child(
                        div()
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap(px(8.0))
                            .child(Spinner::new().size(px(20.0)).color(theme.fg_muted))
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.fg_muted)
                                    .child(tr!(cx, "chat_recap.loading")),
                            ),
                    ),
                );
            }

            return root;
        };

        if !snapshot.summary.has_activity() {
            root = root.child(
                Card::new().hairline().padding(26.0).child(
                    EmptyState::new(IconName::CalendarDays, tr!(cx, "chat_recap.empty_title"))
                        .description(tr!(cx, "chat_recap.empty_desc")),
                ),
            );

            return root;
        }

        let s = &snapshot.summary;
        let prev = &snapshot.previous;

        // KPI Row 1: Prompts, Tool Calls, Sessions, Top Harness.
        let tools_hint = s.tools_per_prompt().map(|ratio| {
            tr!(
                cx,
                "chat_recap.kpi_tools_per_prompt",
                ratio = format!("{ratio:.1}")
            )
        });

        let new_sessions_hint = (s.new_session_count > 0).then(|| {
            tr!(
                cx,
                "chat_recap.kpi_new_sessions_hint",
                count = format_integer_grouped(s.new_session_count)
            )
        });

        let top_harness_val =
            top_harness_name.unwrap_or_else(|| tr!(cx, "token_usage.not_available").to_string());

        let top_harness_hint = top_harness_share;

        let kpi_row_1 = div()
            .flex()
            .items_stretch()
            .gap(px(10.0))
            .w_full()
            .child(
                div()
                    .flex()
                    .items_stretch()
                    .flex_1()
                    .min_w_0()
                    .child(render_kpi_card(
                        KpiCardProps {
                            debug_key: "prompts",
                            label: tr!(cx, "chat_recap.kpi_prompts"),
                            value: format_integer_grouped(s.prompt_count),
                            hint: None,
                            delta: format_delta_badge(s.prompt_count, prev.prompt_count),
                            icon: IconName::Sparkles,
                        },
                        &theme,
                    )),
            )
            .child(
                div()
                    .flex()
                    .items_stretch()
                    .flex_1()
                    .min_w_0()
                    .child(render_kpi_card(
                        KpiCardProps {
                            debug_key: "tools",
                            label: tr!(cx, "chat_recap.kpi_tool_calls"),
                            value: format_integer_grouped(s.tool_call_count),
                            hint: tools_hint,
                            delta: format_delta_badge(s.tool_call_count, prev.tool_call_count),
                            icon: IconName::Wrench,
                        },
                        &theme,
                    )),
            )
            .child(
                div()
                    .flex()
                    .items_stretch()
                    .flex_1()
                    .min_w_0()
                    .child(render_kpi_card(
                        KpiCardProps {
                            debug_key: "sessions",
                            label: tr!(cx, "chat_recap.kpi_sessions"),
                            value: format_integer_grouped(s.active_session_count),
                            hint: new_sessions_hint,
                            delta: format_delta_badge(
                                s.active_session_count,
                                prev.active_session_count,
                            ),
                            icon: IconName::History,
                        },
                        &theme,
                    )),
            )
            .child(
                div()
                    .flex()
                    .items_stretch()
                    .flex_1()
                    .min_w_0()
                    .child(render_kpi_card(
                        KpiCardProps {
                            debug_key: "top-harness",
                            label: tr!(cx, "chat_recap.kpi_top_harness"),
                            value: top_harness_val,
                            hint: top_harness_hint,
                            delta: None,
                            icon: IconName::Layers,
                        },
                        &theme,
                    )),
            );

        // KPI Row 2: Input Chars, Output Chars, Code Diffs, AI Turn Duration.
        let output_ratio_hint = s
            .output_input_ratio()
            .map(|r| SharedString::from(format!("{r:.1}x")));

        let diff_value = if s.total_diff_lines() > 0 {
            format!(
                "+{} / -{}",
                format_compact_tokens(s.diff_added_lines),
                format_compact_tokens(s.diff_deleted_lines)
            )
        } else {
            "0".to_string()
        };

        let diff_hint = (s.diff_file_count > 0).then(|| {
            tr!(
                cx,
                "chat_recap.kpi_diff_files_hint",
                count = format_integer_grouped(s.diff_file_count)
            )
        });

        let duration_value = if s.total_turn_duration_ms > 0 {
            format_elapsed_duration_ms(s.total_turn_duration_ms)
        } else {
            tr!(cx, "token_usage.not_available").to_string()
        };

        let duration_hint = s.median_turn_duration_ms.map(|med| {
            tr!(
                cx,
                "chat_recap.kpi_median_turn_hint",
                time = format_elapsed_duration_ms(med)
            )
        });

        let kpi_row_2 = div()
            .flex()
            .items_stretch()
            .gap(px(10.0))
            .w_full()
            .child(
                div()
                    .flex()
                    .items_stretch()
                    .flex_1()
                    .min_w_0()
                    .child(render_kpi_card(
                        KpiCardProps {
                            debug_key: "input-chars",
                            label: tr!(cx, "chat_recap.kpi_input_chars"),
                            value: format_compact_tokens(s.input_chars),
                            hint: None,
                            delta: format_delta_badge(s.input_chars, prev.input_chars),
                            icon: IconName::ArrowUp,
                        },
                        &theme,
                    )),
            )
            .child(
                div()
                    .flex()
                    .items_stretch()
                    .flex_1()
                    .min_w_0()
                    .child(render_kpi_card(
                        KpiCardProps {
                            debug_key: "output-chars",
                            label: tr!(cx, "chat_recap.kpi_output_chars"),
                            value: format_compact_tokens(s.output_chars),
                            hint: output_ratio_hint,
                            delta: format_delta_badge(s.output_chars, prev.output_chars),
                            icon: IconName::ArrowDown,
                        },
                        &theme,
                    )),
            )
            .child(
                div()
                    .flex()
                    .items_stretch()
                    .flex_1()
                    .min_w_0()
                    .child(render_kpi_card(
                        KpiCardProps {
                            debug_key: "code-diffs",
                            label: tr!(cx, "chat_recap.kpi_code_diffs"),
                            value: diff_value,
                            hint: diff_hint,
                            delta: None,
                            icon: IconName::Code2,
                        },
                        &theme,
                    )),
            )
            .child(
                div()
                    .flex()
                    .items_stretch()
                    .flex_1()
                    .min_w_0()
                    .child(render_kpi_card(
                        KpiCardProps {
                            debug_key: "ai-time",
                            label: tr!(cx, "chat_recap.kpi_ai_time"),
                            value: duration_value,
                            hint: duration_hint,
                            delta: None,
                            icon: IconName::Clock,
                        },
                        &theme,
                    )),
            );

        root = root.child(kpi_row_1).child(kpi_row_2);

        // Activity chart (24h for Day, 7d for Week, daily for Month).
        let panel_weak_mode = cx.weak_entity();

        root = root.child(render_activity_chart(
            snapshot.granularity,
            &snapshot.buckets,
            peak_bucket.as_ref(),
            self.chart_mode,
            locale,
            cx,
            move |mode, _window, cx| {
                let _ = panel_weak_mode.update(cx, |this, cx| {
                    if this.chart_mode != mode {
                        this.chart_mode = mode;

                        cx.notify();
                    }
                });
            },
        ));

        // Overview row: Week/Month pair Rhythm Heatmap + Text Mix; Day gives Text Mix full width.
        if snapshot.granularity == RecapGranularity::Day {
            root = root.child(render_text_mix_card(s, cx));
        } else {
            root = root.child(
                div()
                    .flex()
                    .items_stretch()
                    .gap(px(12.0))
                    .w_full()
                    .child(
                        div()
                            .flex()
                            .items_stretch()
                            .flex_grow(1.15)
                            .flex_basis(px(0.0))
                            .min_w_0()
                            .child(render_rhythm_heatmap_card(
                                snapshot.granularity,
                                &snapshot.buckets,
                                snapshot.active_days,
                                snapshot.longest_streak_days,
                                peak_bucket.as_ref(),
                                locale,
                                cx,
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .items_stretch()
                            .flex_grow(0.85)
                            .flex_basis(px(0.0))
                            .min_w_0()
                            .child(render_text_mix_card(s, cx)),
                    ),
            );
        }

        // Row: Harnesses (left) + Tools Breakdown (right).
        let panel_weak_harness = cx.weak_entity();

        let harness_card = render_harness_breakdown(
            &snapshot.harnesses,
            self.harness_filter.as_deref(),
            cx,
            move |next_filter, _window, cx| {
                let _ = panel_weak_harness.update(cx, |this, cx| {
                    if this.harness_filter != next_filter {
                        this.harness_filter = next_filter;
                        this.sessions_expanded = false;

                        this.reload(cx);
                    }
                });
            },
        );

        let tool_card =
            render_tool_breakdown_card(s, &snapshot.tool_types, &snapshot.top_tools, cx);

        if let Some(harness_el) = harness_card {
            root = root.child(
                div()
                    .flex()
                    .items_stretch()
                    .gap(px(12.0))
                    .w_full()
                    .child(
                        div()
                            .flex()
                            .items_stretch()
                            .flex_1()
                            .min_w_0()
                            .child(harness_el),
                    )
                    .child(
                        div()
                            .flex()
                            .items_stretch()
                            .flex_1()
                            .min_w_0()
                            .child(tool_card),
                    ),
            );
        } else {
            root = root.child(tool_card);
        }

        // Row: Workspaces (left) + Models (right).
        let panel_weak_ws = cx.weak_entity();

        let ws_card = render_workspace_breakdown_card(
            &snapshot.workspaces,
            self.workspace_filter.as_ref(),
            cx,
            move |next_ws, _window, cx| {
                let _ = panel_weak_ws.update(cx, |this, cx| {
                    if this.workspace_filter != next_ws {
                        this.workspace_filter = next_ws;
                        this.sessions_expanded = false;

                        this.reload(cx);
                    }
                });
            },
        );

        let model_card = render_model_breakdown_card(&snapshot.models, cx);

        root = root.child(
            div()
                .flex()
                .items_stretch()
                .gap(px(12.0))
                .w_full()
                .child(
                    div()
                        .flex()
                        .items_stretch()
                        .flex_1()
                        .min_w_0()
                        .child(ws_card),
                )
                .child(
                    div()
                        .flex()
                        .items_stretch()
                        .flex_1()
                        .min_w_0()
                        .child(model_card),
                ),
        );

        // Top active sessions table (clickable to jump to chat).
        let panel_weak_open = cx.weak_entity();
        let panel_weak_expand = cx.weak_entity();

        root = root.child(render_top_sessions_card(
            &snapshot.top_sessions,
            self.sessions_expanded,
            cx,
            move |session, _window, cx| {
                let _ = panel_weak_open.update(cx, |this, cx| {
                    this.open_session(session, cx);
                });
            },
            move |_window, cx| {
                let _ = panel_weak_expand.update(cx, |this, cx| {
                    this.sessions_expanded = !this.sessions_expanded;

                    cx.notify();
                });
            },
        ));

        // Subtle footer hint clarifying local offline scope.
        root = root.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .text_size(px(10.5))
                .text_color(theme.fg_muted)
                .child(tr!(cx, "chat_recap.footer_scope_hint")),
        );

        root
    }
}
