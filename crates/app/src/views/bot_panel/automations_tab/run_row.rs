//! Expandable execution history row renderer for `BotAutomationsTab`, showing status badges,
//! active-run cancel action, script stdout/stderr, script errors, and per-item / per-target links.

use gpui::prelude::FluentBuilder;
use gpui::{
    App, Context, Div, FontWeight, InteractiveElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div, px,
};
use nmd_base::format::truncate_chars_ascii_ellipsis;
use nmd_base::id::BotAutomationRunId;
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
use crate::views::bot_panel::bot_open_chat_button;

const MAX_UI_LOG_PREVIEW_CHARS: usize = 800;

pub(super) fn run_expand_key(run_id: &BotAutomationRunId) -> SharedString {
    SharedString::from(format!("run:{}", run_id.as_str()))
}

pub(super) fn render_run_row(
    tab: &BotAutomationsTab,
    run: &BotAutomationRunRecord,
    current_ms: u64,
    cx: &mut Context<BotAutomationsTab>,
) -> Div {
    let theme = cx.theme();
    let ts = format_exact_timestamp(run.started_at_ms.unwrap_or(run.created_at_ms), current_ms)
        .unwrap_or_default();

    let has_details =
        run.precheck.is_some() || !run.item_runs.is_empty() || !run.script_errors.is_empty();

    let expand_key = run_expand_key(&run.id);
    let is_open = has_details && tab.disclosures.is_open(&expand_key);
    let is_mounted = has_details && tab.disclosures.is_mounted(&expand_key);
    let initial_open = tab.disclosures.initial_open(&expand_key);
    let expand_key_click = expand_key;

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
                    this.disclosures.toggle(
                        expand_key_click.clone(),
                        |this: &mut BotAutomationsTab| &mut this.disclosures,
                        |_this, _key, cx| cx.notify(),
                        cx,
                    );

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
                    .when_some(run.chat_id.clone(), |el, chat_id| {
                        el.child(bot_open_chat_button(
                            SharedString::from(format!("bot-run-chat-{}", run.id.as_str())),
                            chat_id,
                            tab.store.clone(),
                            cx,
                        ))
                    }),
            ),
        )
        .when_some(detail_text, |el, detail| {
            el.child(text_el(11.0, theme.fg_secondary, detail).truncate())
        });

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
                        chat_id,
                        tab.store.clone(),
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
                        chat_id,
                        tab.store.clone(),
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
