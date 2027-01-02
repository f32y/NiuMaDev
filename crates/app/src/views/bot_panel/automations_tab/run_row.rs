//! Expandable execution history row renderer for `BotAutomationsTab`, showing status badges,
//! collapsible consecutive-skipped groups with spring transitions, active-run cancel action,
//! named "Open <name> chat" actions, script stdout/stderr, script errors, and pipeline details.

use std::collections::HashSet;
use std::rc::Rc;

use gpui::prelude::FluentBuilder;
use gpui::{
    App, Context, Div, FontWeight, InteractiveElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div, px,
};
use nmd_base::format::truncate_chars_ascii_ellipsis;
use nmd_base::id::{BotAutomationId, BotAutomationRunId, ChatId};
use nmd_chat_ui::format_exact_timestamp;
use nmd_i18n::tr;
use nmd_protocol::bot::{
    BotAutomationRunRecord, BotAutomationRunStatus, BotPipelineItemRun, BotPipelineItemStatus,
    BotPipelineTaskRun, BotPipelineTaskStatus,
};
use nmd_ui::{
    ActiveTheme, Badge, CollapsibleReveal, IconButton, IconName, StyledExt, UiSize, UiTone,
    h_between_gap, h_stack, h_wrap, render_rotating_chevron, text_el, tooltip_text, v_stack,
};

use crate::views::bot_panel::automations_tab::BotAutomationsTab;
use crate::views::bot_panel::{bot_open_chat_button, resolve_bot_chat_display_name};

const MAX_UI_LOG_PREVIEW_CHARS: usize = 800;

/// One display entry in an automation's execution history list, collapsing consecutive
/// `SkippedPrecheck` runs of length >= 2 into a single expandable group.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum AutomationRunListEntry {
    Single(Box<BotAutomationRunRecord>),
    SkippedGroup {
        /// Oldest run ID in the consecutive skipped span; remains stable when newer skipped runs
        /// arrive at the top of the group so an expanded group does not flicker or collapse.
        anchor_run_id: BotAutomationRunId,
        runs: Rc<[BotAutomationRunRecord]>,
    },
}

fn is_collapsible_skipped(status: BotAutomationRunStatus) -> bool {
    matches!(status, BotAutomationRunStatus::SkippedPrecheck)
}

/// Groups consecutive `SkippedPrecheck` runs (length >= 2) into a single [`AutomationRunListEntry::SkippedGroup`]
/// while keeping isolated skips and all other runs as [`AutomationRunListEntry::Single`].
pub(super) fn group_automation_runs(
    runs: &[BotAutomationRunRecord],
) -> Vec<AutomationRunListEntry> {
    let mut entries = Vec::with_capacity(runs.len());
    let mut idx = 0;

    while idx < runs.len() {
        if is_collapsible_skipped(runs[idx].status) {
            let start = idx;

            while idx < runs.len() && is_collapsible_skipped(runs[idx].status) {
                idx += 1;
            }

            if idx - start >= 2 {
                let slice = &runs[start..idx];
                let anchor_run_id = slice.last().expect("non-empty skipped slice").id.clone();
                entries.push(AutomationRunListEntry::SkippedGroup {
                    anchor_run_id,
                    runs: Rc::from(slice.to_vec()),
                });
            } else {
                entries.push(AutomationRunListEntry::Single(Box::new(
                    runs[start].clone(),
                )));
            }
        } else {
            entries.push(AutomationRunListEntry::Single(Box::new(runs[idx].clone())));
            idx += 1;
        }
    }

    entries
}

pub(super) fn run_expand_key(run_id: &BotAutomationRunId) -> SharedString {
    SharedString::from(format!("run:{}", run_id.as_str()))
}

pub(super) fn skip_group_expand_key(
    automation_id: &BotAutomationId,
    anchor_run_id: &BotAutomationRunId,
) -> SharedString {
    SharedString::from(format!(
        "skip-group:{}:{}",
        automation_id.as_str(),
        anchor_run_id.as_str()
    ))
}

pub(super) fn render_run_entry(
    tab: &BotAutomationsTab,
    automation_id: &BotAutomationId,
    automation_name: &str,
    entry: &AutomationRunListEntry,
    current_ms: u64,
    cx: &mut Context<BotAutomationsTab>,
) -> Div {
    match entry {
        AutomationRunListEntry::Single(run) => {
            render_run_row(tab, automation_name, run, current_ms, cx)
        }
        AutomationRunListEntry::SkippedGroup {
            anchor_run_id,
            runs,
        } => render_skipped_group_row(
            tab,
            automation_id,
            automation_name,
            anchor_run_id,
            runs,
            current_ms,
            cx,
        ),
    }
}

fn render_skipped_group_row(
    tab: &BotAutomationsTab,
    automation_id: &BotAutomationId,
    automation_name: &str,
    anchor_run_id: &BotAutomationRunId,
    runs: &[BotAutomationRunRecord],
    current_ms: u64,
    cx: &mut Context<BotAutomationsTab>,
) -> Div {
    let theme = cx.theme();
    let expand_key = skip_group_expand_key(automation_id, anchor_run_id);
    let is_open = tab.disclosures.is_open(&expand_key);
    let is_mounted = tab.disclosures.is_mounted(&expand_key);
    let initial_open = tab.disclosures.initial_open(&expand_key);
    let expand_key_click = expand_key;

    let newest_ts = runs
        .first()
        .and_then(|run| {
            format_exact_timestamp(run.started_at_ms.unwrap_or(run.created_at_ms), current_ms)
        })
        .unwrap_or_default();

    let oldest_ts = runs
        .last()
        .and_then(|run| {
            format_exact_timestamp(run.started_at_ms.unwrap_or(run.created_at_ms), current_ms)
        })
        .unwrap_or_default();

    let range_text = if newest_ts.is_empty() && oldest_ts.is_empty() {
        None
    } else if newest_ts == oldest_ts || oldest_ts.is_empty() {
        Some(newest_ts)
    } else {
        Some(SharedString::from(format!("{oldest_ts} – {newest_ts}")))
    };

    let dom_suffix = format!("{}-{}", automation_id.as_str(), anchor_run_id.as_str());
    let hover_bg = theme.bg_control_hover;

    let header = h_stack(5.0)
        .id(SharedString::from(format!(
            "bot-run-skip-group-{dom_suffix}"
        )))
        .debug_selector({
            let suffix = dom_suffix.clone();
            move || format!("bot-run-skip-group:{suffix}")
        })
        .w_full()
        .py(px(3.0))
        .px(px(4.0))
        .rounded(px(5.0))
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .on_click(cx.listener(move |this, _ev, _window, cx| {
            this.disclosures.toggle(
                expand_key_click.clone(),
                |this: &mut BotAutomationsTab| &mut this.disclosures,
                |_this, _key, cx| cx.notify(),
                cx,
            );

            cx.notify();
        }))
        .child(render_rotating_chevron(
            SharedString::from(format!("bot-run-skip-chevron-{dom_suffix}")),
            is_open,
            px(10.0),
            theme.fg_muted,
        ))
        .child(
            Badge::new(tr!(
                cx,
                "bot.automation_skipped_group_label",
                count = runs.len()
            ))
            .tone(UiTone::Warn),
        )
        .when_some(range_text, |el, range| {
            el.child(text_el(10.5, theme.fg_muted, range).truncate())
        });

    let mut wrapper = v_stack(2.0).w_full().child(header);

    if is_mounted {
        let mut detail_list = v_stack(2.0)
            .relative()
            .ml(px(6.0))
            .pl(px(8.0))
            .border_l_1()
            .border_color(theme.border_subtle);

        for run in runs {
            detail_list =
                detail_list.child(render_run_row(tab, automation_name, run, current_ms, cx));
        }

        if !is_open {
            detail_list = detail_list.child(div().absolute().inset_0().occlude());
        }

        wrapper = wrapper.child(
            CollapsibleReveal::new(
                SharedString::from(format!("bot-run-skip-reveal-{dom_suffix}")),
                is_open,
                detail_list,
            )
            .initial_open(initial_open),
        );
    }

    wrapper
}

fn collect_pipeline_chat_shortcuts(
    run: &BotAutomationRunRecord,
    cx: &App,
) -> Vec<(String, ChatId)> {
    if run.item_runs.is_empty() {
        return Vec::new();
    }

    let mut links: Vec<(String, ChatId)> = Vec::new();
    let mut seen: HashSet<ChatId> = HashSet::new();
    let multi_item = run.item_runs.len() > 1;
    let mut summary_label: Option<String> = None;

    for item in &run.item_runs {
        for task in &item.tasks {
            if let Some(chat_id) = &task.chat_id
                && seen.insert(chat_id.clone())
            {
                let name = if multi_item {
                    format!("{} · {}", item.item_key, task.target_name)
                } else {
                    task.target_name.clone()
                };

                links.push((name, chat_id.clone()));
            }
        }
    }

    for item in &run.item_runs {
        if let Some(chat_id) = &item.summary_chat_id
            && seen.insert(chat_id.clone())
        {
            let label =
                summary_label.get_or_insert_with(|| tr!(cx, "bot.summary_chat_label").to_string());
            links.push((label.clone(), chat_id.clone()));
        }
    }

    links
}

pub(super) fn render_run_row(
    tab: &BotAutomationsTab,
    automation_name: &str,
    run: &BotAutomationRunRecord,
    current_ms: u64,
    cx: &mut Context<BotAutomationsTab>,
) -> Div {
    let theme = cx.theme();
    let ts = format_exact_timestamp(run.started_at_ms.unwrap_or(run.created_at_ms), current_ms)
        .unwrap_or_default();

    let is_remote_omitted = tab.is_remote_run_detail_omitted(&run.id);
    let has_details = is_remote_omitted
        || run.precheck.is_some()
        || !run.item_runs.is_empty()
        || !run.script_errors.is_empty();

    let expand_key = run_expand_key(&run.id);
    let is_open = has_details && tab.disclosures.is_open(&expand_key);
    let is_mounted = has_details && tab.disclosures.is_mounted(&expand_key);
    let initial_open = tab.disclosures.initial_open(&expand_key);
    let expand_key_click = expand_key;
    let run_id_expand = run.id.clone();

    let detail_text = run
        .error_text
        .clone()
        .or_else(|| run.summary_text.clone())
        .map(SharedString::from)
        .or_else(|| {
            run.precheck.as_ref().map(|pre| {
                let code = pre
                    .exit_code
                    .map_or_else(|| "none".to_string(), |c| c.to_string());

                tr!(
                    cx,
                    "bot.automation_precheck_detail",
                    code = code,
                    ms = pre.duration_ms
                )
            })
        });

    let run_id_cancel = run.id.clone();

    let mut left_header = h_stack(5.0)
        .id(SharedString::from(format!(
            "bot-run-expand-{}",
            run.id.as_str()
        )))
        .flex_min_w_0()
        .when(has_details, |el| {
            el.cursor_pointer()
                .on_click(cx.listener(move |this, _ev, _window, cx| {
                    let opening = !this.disclosures.is_open(&expand_key_click);

                    this.disclosures.toggle(
                        expand_key_click.clone(),
                        |this: &mut BotAutomationsTab| &mut this.disclosures,
                        |_this, _key, cx| cx.notify(),
                        cx,
                    );

                    if opening {
                        this.load_remote_run_if_needed(run_id_expand.clone(), cx);
                    }

                    cx.notify();
                }))
                .child(render_rotating_chevron(
                    SharedString::from(format!("bot-run-chevron-{}", run.id.as_str())),
                    is_open,
                    px(10.0),
                    theme.fg_muted,
                ))
        })
        .child(Badge::new(run_status_label(run.status, cx)).tone(run_status_tone(run.status)))
        .child(text_el(10.5, theme.fg_muted, ts));

    if !run.item_runs.is_empty() {
        left_header = left_header.child(
            Badge::new(tr!(
                cx,
                "bot.automation_run_items_title",
                count = run.item_runs.len()
            ))
            .tone(UiTone::Neutral),
        );
    }

    let pipeline_chat_links = collect_pipeline_chat_shortcuts(run, cx);

    let top_chat_button = (pipeline_chat_links.is_empty())
        .then(|| run.chat_id.clone())
        .flatten()
        .map(|chat_id| {
            let chat_name = resolve_bot_chat_display_name(
                tab.host_id.as_ref(),
                &chat_id,
                &tab.bot_id,
                Some(automation_name),
                tab.store.read(cx),
                cx,
            );

            bot_open_chat_button(
                SharedString::from(format!("bot-run-chat-{}", run.id.as_str())),
                chat_name,
                tab.host_id.clone(),
                chat_id,
                tab.bot_id.clone(),
                tab.store.clone(),
                tab.overlays.clone(),
                cx,
            )
        });

    let mut row = v_stack(2.0)
        .py(px(3.0))
        .child(
            h_between_gap(6.0).child(left_header).child(
                h_stack(4.0)
                    .flex_shrink_0()
                    .when(!run.status.is_terminal(), |el| {
                        el.child(
                            IconButton::new(
                                SharedString::from(format!("bot-run-cancel-{}", run.id.as_str())),
                                IconName::Square,
                            )
                            .size(UiSize::Xs)
                            .ghost()
                            .tooltip(tooltip_text(tr!(cx, "bot.automation_cancel_run")))
                            .on_click(cx.listener(
                                move |this, _ev, _window, cx| {
                                    this.cancel_automation_run(run_id_cancel.clone(), cx);
                                },
                            )),
                        )
                    })
                    .when_some(top_chat_button, |el, btn| el.child(btn)),
            ),
        )
        .when_some(detail_text, |el, detail| {
            el.child(text_el(11.0, theme.fg_secondary, detail).truncate())
        });

    if !pipeline_chat_links.is_empty() {
        let mut links_row = h_wrap(4.0).pt(px(2.0));

        for (idx, (chat_name, chat_id)) in pipeline_chat_links.into_iter().enumerate() {
            links_row = links_row.child(bot_open_chat_button(
                SharedString::from(format!("bot-run-link-{}-{idx}", run.id.as_str())),
                chat_name,
                tab.host_id.clone(),
                chat_id,
                tab.bot_id.clone(),
                tab.store.clone(),
                tab.overlays.clone(),
                cx,
            ));
        }

        row = row.child(links_row);
    }

    if is_mounted {
        let details = render_run_details(tab, run, cx);

        row = row.child(
            CollapsibleReveal::new(
                SharedString::from(format!("bot-run-reveal-{}", run.id.as_str())),
                is_open,
                details,
            )
            .initial_open(initial_open),
        );
    }

    row
}

fn render_run_details(
    tab: &BotAutomationsTab,
    run: &BotAutomationRunRecord,
    cx: &Context<BotAutomationsTab>,
) -> Div {
    let theme = cx.theme();
    let mono = theme.mono_font_family.clone();

    let mut panel =
        v_stack(6.0)
            .mt(px(4.0))
            .p(px(8.0))
            .surface(6.0, theme.border_subtle, theme.bg_canvas);

    if !run.script_errors.is_empty() {
        let mut errs = v_stack(2.0).child(
            text_el(
                10.5,
                theme.danger,
                tr!(cx, "bot.automation_run_script_errors"),
            )
            .font_weight(FontWeight::MEDIUM),
        );

        for err in run.script_errors.iter().take(5) {
            errs = errs.child(text_el(
                10.5,
                theme.fg_secondary,
                SharedString::from(format!("- {err}")),
            ));
        }

        panel = panel.child(errs);
    }

    if let Some(pre) = run.precheck.as_ref() {
        let code = pre
            .exit_code
            .map_or_else(|| "none".to_string(), |c| c.to_string());

        let mut pre_block = v_stack(3.0).child(
            h_wrap(6.0)
                .child(text_el(
                    10.5,
                    theme.fg_muted,
                    tr!(
                        cx,
                        "bot.automation_precheck_detail",
                        code = code,
                        ms = pre.duration_ms
                    ),
                ))
                .when(pre.timed_out, |el| {
                    el.child(
                        Badge::new(tr!(cx, "bot.automation_task_status_timed_out"))
                            .tone(UiTone::Danger),
                    )
                }),
        );

        let stdout_trimmed = pre.stdout.trim();

        if !stdout_trimmed.is_empty() {
            let preview = truncate_chars_ascii_ellipsis(stdout_trimmed, MAX_UI_LOG_PREVIEW_CHARS);

            pre_block = pre_block.child(render_log_snippet(
                tr!(cx, "bot.automation_run_stdout"),
                preview,
                mono.clone(),
                cx,
            ));
        }

        let stderr_trimmed = pre.stderr.trim();

        if !stderr_trimmed.is_empty() {
            let preview = truncate_chars_ascii_ellipsis(stderr_trimmed, MAX_UI_LOG_PREVIEW_CHARS);

            pre_block = pre_block.child(render_log_snippet(
                tr!(cx, "bot.automation_run_stderr"),
                preview,
                mono.clone(),
                cx,
            ));
        }

        panel = panel.child(pre_block);
    }

    if !run.item_runs.is_empty() {
        let mut items_box = v_stack(6.0);

        for (item_idx, item) in run.item_runs.iter().enumerate() {
            items_box = items_box.child(render_pipeline_item_run(
                tab,
                &run.id,
                item_idx,
                item,
                mono.clone(),
                cx,
            ));
        }

        panel = panel.child(items_box);
    }

    panel
}

fn render_log_snippet(label: SharedString, content: String, mono: SharedString, cx: &App) -> Div {
    let theme = cx.theme();

    v_stack(2.0)
        .child(text_el(10.0, theme.fg_muted, label).font_weight(FontWeight::MEDIUM))
        .child(
            div()
                .p(px(6.0))
                .rounded(px(4.0))
                .bg(theme.bg_panel)
                .font_family(mono)
                .text_size(px(10.0))
                .text_color(theme.fg_secondary)
                .child(SharedString::from(content)),
        )
}

fn render_pipeline_item_run(
    tab: &BotAutomationsTab,
    run_id: &BotAutomationRunId,
    item_idx: usize,
    item: &BotPipelineItemRun,
    mono: SharedString,
    cx: &Context<BotAutomationsTab>,
) -> Div {
    let theme = cx.theme();

    let mut box_el = v_stack(4.0)
        .pt(px(4.0))
        .border_t_1()
        .border_color(theme.border_subtle)
        .child(
            h_between_gap(6.0)
                .child(
                    h_wrap(5.0)
                        .child(Badge::new(SharedString::from(item.item_key.clone())).mono())
                        .child(
                            Badge::new(item_status_label(item.status, cx))
                                .tone(item_status_tone(item.status)),
                        )
                        .when_some(item.label.clone(), |el, label| {
                            el.child(text_el(10.5, theme.fg_muted, SharedString::from(label)))
                        }),
                )
                .when_some(item.summary_chat_id.clone(), |el, chat_id| {
                    el.child(bot_open_chat_button(
                        SharedString::from(format!(
                            "bot-item-summary-chat-{}-{item_idx}",
                            run_id.as_str()
                        )),
                        tr!(cx, "bot.summary_chat_label").to_string(),
                        tab.host_id.clone(),
                        chat_id,
                        tab.bot_id.clone(),
                        tab.store.clone(),
                        tab.overlays.clone(),
                        cx,
                    ))
                }),
        )
        .when_some(
            item.error_text
                .clone()
                .or_else(|| item.summary_text.clone()),
            |el, text| el.child(text_el(10.5, theme.fg_secondary, SharedString::from(text))),
        );

    for (task_idx, task) in item.tasks.iter().enumerate() {
        box_el = box_el.child(render_pipeline_task_run(
            tab,
            run_id,
            item_idx,
            task_idx,
            task,
            mono.clone(),
            cx,
        ));
    }

    box_el
}

fn render_pipeline_task_run(
    tab: &BotAutomationsTab,
    run_id: &BotAutomationRunId,
    item_idx: usize,
    task_idx: usize,
    task: &BotPipelineTaskRun,
    mono: SharedString,
    cx: &Context<BotAutomationsTab>,
) -> Div {
    let theme = cx.theme();

    let model_meta = match (
        task.model_override.as_deref(),
        task.thought_level_override.as_deref(),
    ) {
        (Some(model), Some(thought)) => Some(format!("{model} / {thought}")),
        (Some(model), None) => Some(model.to_string()),
        (None, Some(thought)) => Some(thought.to_string()),
        (None, None) => None,
    };

    v_stack(2.0)
        .pl(px(8.0))
        .py(px(2.0))
        .child(
            h_between_gap(6.0)
                .child(
                    h_wrap(5.0)
                        .child(
                            text_el(
                                11.0,
                                theme.fg_primary,
                                SharedString::from(task.target_name.clone()),
                            )
                            .font_weight(FontWeight::MEDIUM),
                        )
                        .child(
                            Badge::new(task_status_label(task.status, cx))
                                .tone(task_status_tone(task.status)),
                        )
                        .when_some(model_meta, |el, meta| {
                            el.child(text_el(10.0, theme.fg_muted, SharedString::from(meta)))
                        }),
                )
                .when_some(task.chat_id.clone(), |el, chat_id| {
                    el.child(bot_open_chat_button(
                        SharedString::from(format!(
                            "bot-task-chat-{}-{item_idx}-{task_idx}",
                            run_id.as_str()
                        )),
                        task.target_name.clone(),
                        tab.host_id.clone(),
                        chat_id,
                        tab.bot_id.clone(),
                        tab.store.clone(),
                        tab.overlays.clone(),
                        cx,
                    ))
                }),
        )
        .when_some(task.report_path.clone(), |el, path| {
            el.child(
                div()
                    .font_family(mono)
                    .text_size(px(10.0))
                    .text_color(theme.fg_muted)
                    .child(SharedString::from(path)),
            )
        })
        .when_some(
            task.error_text
                .clone()
                .or_else(|| task.summary_text.clone()),
            |el, text| {
                el.child(text_el(10.5, theme.fg_secondary, SharedString::from(text)).truncate())
            },
        )
}

pub(super) fn run_status_label(status: BotAutomationRunStatus, cx: &App) -> SharedString {
    match status {
        BotAutomationRunStatus::Pending => tr!(cx, "bot.automation_status_pending"),
        BotAutomationRunStatus::Prechecking => tr!(cx, "bot.automation_status_prechecking"),
        BotAutomationRunStatus::SkippedPrecheck => {
            tr!(cx, "bot.automation_status_skipped_precheck")
        }
        BotAutomationRunStatus::Running => tr!(cx, "bot.automation_status_running"),
        BotAutomationRunStatus::Succeeded => tr!(cx, "bot.automation_status_succeeded"),
        BotAutomationRunStatus::PartialSucceeded => {
            tr!(cx, "bot.automation_status_partial_succeeded")
        }
        BotAutomationRunStatus::Failed => tr!(cx, "bot.automation_status_failed"),
        BotAutomationRunStatus::Cancelled => tr!(cx, "bot.automation_status_cancelled"),
        BotAutomationRunStatus::SkippedUnavailable => {
            tr!(cx, "bot.automation_status_skipped_unavailable")
        }
    }
}

pub(super) fn run_status_tone(status: BotAutomationRunStatus) -> UiTone {
    match status {
        BotAutomationRunStatus::Pending | BotAutomationRunStatus::Prechecking => UiTone::Neutral,
        BotAutomationRunStatus::Running => UiTone::Accent,
        BotAutomationRunStatus::Succeeded => UiTone::Ok,
        BotAutomationRunStatus::Failed => UiTone::Danger,
        BotAutomationRunStatus::PartialSucceeded
        | BotAutomationRunStatus::SkippedPrecheck
        | BotAutomationRunStatus::Cancelled
        | BotAutomationRunStatus::SkippedUnavailable => UiTone::Warn,
    }
}

fn item_status_label(status: BotPipelineItemStatus, cx: &App) -> SharedString {
    match status {
        BotPipelineItemStatus::Pending => tr!(cx, "bot.automation_status_pending"),
        BotPipelineItemStatus::Running => tr!(cx, "bot.automation_status_running"),
        BotPipelineItemStatus::Summarizing => tr!(cx, "bot.automation_item_status_summarizing"),
        BotPipelineItemStatus::Succeeded => tr!(cx, "bot.automation_status_succeeded"),
        BotPipelineItemStatus::PartialSucceeded => {
            tr!(cx, "bot.automation_status_partial_succeeded")
        }
        BotPipelineItemStatus::Failed => tr!(cx, "bot.automation_status_failed"),
        BotPipelineItemStatus::Cancelled => tr!(cx, "bot.automation_status_cancelled"),
    }
}

fn item_status_tone(status: BotPipelineItemStatus) -> UiTone {
    match status {
        BotPipelineItemStatus::Pending => UiTone::Neutral,
        BotPipelineItemStatus::Running | BotPipelineItemStatus::Summarizing => UiTone::Accent,
        BotPipelineItemStatus::Succeeded => UiTone::Ok,
        BotPipelineItemStatus::Failed => UiTone::Danger,
        BotPipelineItemStatus::PartialSucceeded | BotPipelineItemStatus::Cancelled => UiTone::Warn,
    }
}

fn task_status_label(status: BotPipelineTaskStatus, cx: &App) -> SharedString {
    match status {
        BotPipelineTaskStatus::Pending => tr!(cx, "bot.automation_task_status_pending"),
        BotPipelineTaskStatus::Running => tr!(cx, "bot.automation_task_status_running"),
        BotPipelineTaskStatus::Succeeded => tr!(cx, "bot.automation_task_status_succeeded"),
        BotPipelineTaskStatus::Failed => tr!(cx, "bot.automation_task_status_failed"),
        BotPipelineTaskStatus::TimedOut => tr!(cx, "bot.automation_task_status_timed_out"),
        BotPipelineTaskStatus::Cancelled => tr!(cx, "bot.automation_task_status_cancelled"),
    }
}

fn task_status_tone(status: BotPipelineTaskStatus) -> UiTone {
    match status {
        BotPipelineTaskStatus::Pending => UiTone::Neutral,
        BotPipelineTaskStatus::Running => UiTone::Accent,
        BotPipelineTaskStatus::Succeeded => UiTone::Ok,
        BotPipelineTaskStatus::Failed | BotPipelineTaskStatus::TimedOut => UiTone::Danger,
        BotPipelineTaskStatus::Cancelled => UiTone::Warn,
    }
}

#[cfg(test)]
mod tests {
    use nmd_base::id::{BotAutomationId, BotAutomationRunId, BotId};
    use nmd_protocol::bot::{
        BotAutomationRunRecord, BotAutomationRunStatus, BotAutomationTriggerType,
    };

    use super::{AutomationRunListEntry, group_automation_runs};

    fn make_run(id: &str, status: BotAutomationRunStatus) -> BotAutomationRunRecord {
        BotAutomationRunRecord {
            id: BotAutomationRunId::from(id),
            automation_id: BotAutomationId::from("auto-1"),
            bot_id: BotId::from("bot-1"),
            trigger_type: BotAutomationTriggerType::Scheduled,
            status,
            chat_id: None,
            scheduled_for_ms: 1_000,
            started_at_ms: Some(1_000),
            finished_at_ms: Some(1_100),
            precheck: None,
            item_runs: Vec::new(),
            script_errors: Vec::new(),
            summary_text: None,
            error_text: None,
            created_at_ms: 1_000,
        }
    }

    #[test]
    fn group_automation_runs_collapses_only_consecutive_skipped_spans_of_two_or_more() {
        let runs = vec![
            make_run("r5", BotAutomationRunStatus::SkippedPrecheck),
            make_run("r4", BotAutomationRunStatus::SkippedPrecheck),
            make_run("r3", BotAutomationRunStatus::SkippedPrecheck),
            make_run("r2", BotAutomationRunStatus::Succeeded),
            make_run("r1", BotAutomationRunStatus::SkippedPrecheck),
            make_run("r0", BotAutomationRunStatus::Failed),
        ];

        let grouped = group_automation_runs(&runs);
        assert_eq!(grouped.len(), 4);

        match &grouped[0] {
            AutomationRunListEntry::SkippedGroup {
                anchor_run_id,
                runs,
            } => {
                assert_eq!(anchor_run_id.as_str(), "r3");
                assert_eq!(runs.len(), 3);
                assert_eq!(runs[0].id.as_str(), "r5");
                assert_eq!(runs[2].id.as_str(), "r3");
            }
            other => panic!("expected SkippedGroup, got {other:?}"),
        }

        assert!(matches!(
            &grouped[1],
            AutomationRunListEntry::Single(r) if r.id.as_str() == "r2"
        ));
        assert!(matches!(
            &grouped[2],
            AutomationRunListEntry::Single(r) if r.id.as_str() == "r1"
        ));
        assert!(matches!(
            &grouped[3],
            AutomationRunListEntry::Single(r) if r.id.as_str() == "r0"
        ));
    }

    #[test]
    fn group_automation_runs_anchor_stays_stable_when_new_skip_arrives() {
        let initial = vec![
            make_run("r2", BotAutomationRunStatus::SkippedPrecheck),
            make_run("r1", BotAutomationRunStatus::SkippedPrecheck),
            make_run("r0", BotAutomationRunStatus::Succeeded),
        ];

        let after_new_skip = vec![
            make_run("r3", BotAutomationRunStatus::SkippedPrecheck),
            make_run("r2", BotAutomationRunStatus::SkippedPrecheck),
            make_run("r1", BotAutomationRunStatus::SkippedPrecheck),
            make_run("r0", BotAutomationRunStatus::Succeeded),
        ];

        let g1 = group_automation_runs(&initial);
        let g2 = group_automation_runs(&after_new_skip);

        let anchor1 = match &g1[0] {
            AutomationRunListEntry::SkippedGroup { anchor_run_id, .. } => anchor_run_id.clone(),
            _ => panic!("expected skipped group"),
        };

        let anchor2 = match &g2[0] {
            AutomationRunListEntry::SkippedGroup { anchor_run_id, .. } => anchor_run_id.clone(),
            _ => panic!("expected skipped group"),
        };

        assert_eq!(anchor1, anchor2);
        assert_eq!(anchor1.as_str(), "r1");
    }
}
