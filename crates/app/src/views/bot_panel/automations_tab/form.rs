//! Unified Create / Edit form and inline Dry-run script preview for `BotAutomationsTab`.

use std::rc::Rc;

use gpui::prelude::FluentBuilder;
use gpui::{
    App, AppContext, Context, Div, Entity, FontWeight, ParentElement, SharedString, Styled, Window,
    div, px,
};
use nmd_base::format::truncate_chars_ascii_ellipsis;
use nmd_base::id::{BotAutomationId, ProviderId};
use nmd_bot::{ScriptDryRunResult, ScriptEvaluation, validate_schedule};
use nmd_i18n::tr;
use nmd_protocol::bot::{
    BotAutomationPipeline, BotAutomationPrecheck, BotAutomationRecord, BotAutomationSchedule,
    BotAutomationTargetMode, BotPipelineSummaryConfig, BotPipelineTarget, BotScriptMode,
    BotSummaryMode, DEFAULT_BOT_PIPELINE_MAX_CONCURRENT_ITEMS,
    DEFAULT_BOT_PIPELINE_TASK_TIMEOUT_SECS, DEFAULT_BOT_PRECHECK_TIMEOUT_SECS,
    MAX_BOT_PIPELINE_CONCURRENT_ITEMS, MAX_BOT_PIPELINE_TARGETS,
    MAX_BOT_PIPELINE_TASK_TIMEOUT_SECS, MAX_BOT_PRECHECK_TIMEOUT_SECS,
    MIN_BOT_PIPELINE_TASK_TIMEOUT_SECS,
};
use nmd_ui::{
    ActiveTheme, Badge, Button, Disableable, Icon, IconButton, IconName, SegmentOption,
    SegmentedControl, Select, SelectAlign, SelectOption, StyledExt, TextAreaView, TextInputView,
    ToggleSwitch, UiSize, UiTone, h_between_gap, h_stack, h_wrap, text_el, tooltip_text, v_stack,
};

use crate::app_runtime::now_ms;
use crate::views::bot_panel::automations_tab::{
    AutomationPresetChoice, BotAutomationsTab, preset_label,
};
use crate::views::bot_panel::{bot_card, bot_card_section, bot_labeled_field};

const MAX_DRY_RUN_OUTPUT_CHARS: usize = 600;
const MAX_DRY_RUN_PROMPT_PREVIEW_CHARS: usize = 300;

pub(super) struct PipelineTargetDraft {
    pub(super) id_input: Entity<TextInputView>,
    pub(super) name_input: Entity<TextInputView>,
    pub(super) provider_id: Option<ProviderId>,
    pub(super) model_input: Entity<TextInputView>,
    pub(super) thought_input: Entity<TextInputView>,
    pub(super) permission_input: Entity<TextInputView>,
    pub(super) prompt_input: Entity<TextAreaView>,
    pub(super) report_path_input: Entity<TextInputView>,
}

impl PipelineTargetDraft {
    pub(super) fn new_blank(
        ordinal: usize,
        default_provider: Option<ProviderId>,
        cx: &mut Context<BotAutomationsTab>,
    ) -> Self {
        let default_id = format!("target-{ordinal}");
        let default_name = format!("Target {ordinal}");

        let id_input = cx.new(|cx| {
            let mut input = TextInputView::new(cx).placeholder("neon");
            input.set_value(default_id, cx);
            input
        });

        let name_input = cx.new(|cx| {
            let mut input = TextInputView::new(cx).placeholder("Neon");
            input.set_value(default_name, cx);
            input
        });

        let model_input = cx.new(|cx| TextInputView::new(cx).placeholder("gemini-4-neon"));
        let thought_input = cx.new(|cx| TextInputView::new(cx).placeholder("xhigh"));
        let permission_input = cx.new(|cx| TextInputView::new(cx).placeholder("full-access"));

        let prompt_input = cx.new(|cx| {
            TextAreaView::new(cx)
                .placeholder(tr!(cx, "bot.automation_target_prompt_placeholder"))
                .min_lines(2)
                .max_lines(5)
        });

        let report_path_input = cx.new(|cx| {
            TextInputView::new(cx).placeholder(tr!(cx, "bot.automation_target_report_placeholder"))
        });

        Self {
            id_input,
            name_input,
            provider_id: default_provider,
            model_input,
            thought_input,
            permission_input,
            prompt_input,
            report_path_input,
        }
    }

    pub(super) fn from_target(
        target: &BotPipelineTarget,
        cx: &mut Context<BotAutomationsTab>,
    ) -> Self {
        let id_val = target.id.clone();
        let name_val = target.name.clone();
        let model_val = target.model_override.clone().unwrap_or_default();
        let thought_val = target.thought_level_override.clone().unwrap_or_default();
        let perm_val = target.permission_mode.clone().unwrap_or_default();
        let prompt_val = target.prompt_template.clone();
        let report_val = target.report_path_template.clone().unwrap_or_default();

        let id_input = cx.new(|cx| {
            let mut input = TextInputView::new(cx).placeholder("neon");
            input.set_value(id_val, cx);
            input
        });

        let name_input = cx.new(|cx| {
            let mut input = TextInputView::new(cx).placeholder("Neon");
            input.set_value(name_val, cx);
            input
        });

        let model_input = cx.new(|cx| {
            let mut input = TextInputView::new(cx).placeholder("gemini-4-neon");
            input.set_value(model_val, cx);
            input
        });

        let thought_input = cx.new(|cx| {
            let mut input = TextInputView::new(cx).placeholder("xhigh");
            input.set_value(thought_val, cx);
            input
        });

        let permission_input = cx.new(|cx| {
            let mut input = TextInputView::new(cx).placeholder("full-access");
            input.set_value(perm_val, cx);
            input
        });

        let prompt_input = cx.new(|cx| {
            let mut area = TextAreaView::new(cx)
                .placeholder(tr!(cx, "bot.automation_target_prompt_placeholder"))
                .min_lines(2)
                .max_lines(5);
            area.set_value(prompt_val, cx);
            area
        });

        let report_path_input = cx.new(|cx| {
            let mut input = TextInputView::new(cx)
                .placeholder(tr!(cx, "bot.automation_target_report_placeholder"));
            input.set_value(report_val, cx);
            input
        });

        Self {
            id_input,
            name_input,
            provider_id: Some(target.provider_id.clone()),
            model_input,
            thought_input,
            permission_input,
            prompt_input,
            report_path_input,
        }
    }
}

pub(super) struct AutomationFormState {
    pub(super) editing_automation_id: Option<BotAutomationId>,
    pub(super) is_pipeline: bool,
    pub(super) name: Entity<TextInputView>,
    pub(super) prompt: Entity<TextAreaView>,
    pub(super) preset: AutomationPresetChoice,
    pub(super) hour: Entity<TextInputView>,
    pub(super) minute: Entity<TextInputView>,
    pub(super) weekday: Entity<TextInputView>,
    pub(super) cron: Entity<TextInputView>,
    pub(super) once_mins: Entity<TextInputView>,
    pub(super) use_home_chat: bool,
    pub(super) script_command: Entity<TextInputView>,
    pub(super) script_cwd: Entity<TextInputView>,
    pub(super) script_timeout_secs: Entity<TextInputView>,
    pub(super) script_mode: BotScriptMode,
    pub(super) pipeline_cwd: Entity<TextInputView>,
    pub(super) pipeline_max_concurrent: Entity<TextInputView>,
    pub(super) pipeline_task_timeout_secs: Entity<TextInputView>,
    pub(super) targets: Vec<PipelineTargetDraft>,
    pub(super) summary_mode: BotSummaryMode,
    pub(super) summary_prompt: Entity<TextAreaView>,
    pub(super) alert_on_script_error: bool,
    pub(super) dry_running: bool,
    pub(super) dry_run_result: Option<ScriptDryRunResult>,
}

impl AutomationFormState {
    pub(super) fn new(
        default_provider: Option<ProviderId>,
        cx: &mut Context<BotAutomationsTab>,
    ) -> Self {
        let name = cx.new(|cx| {
            TextInputView::new(cx).placeholder(tr!(cx, "bot.automation_name_placeholder"))
        });

        let prompt = cx.new(|cx| {
            TextAreaView::new(cx)
                .placeholder(tr!(cx, "bot.automation_prompt_placeholder"))
                .min_lines(2)
                .max_lines(5)
        });

        let hour = cx.new(|cx| TextInputView::new(cx).placeholder("9"));
        let minute = cx.new(|cx| TextInputView::new(cx).placeholder("0"));
        let weekday = cx.new(|cx| TextInputView::new(cx).placeholder("1"));
        let cron = cx.new(|cx| {
            TextInputView::new(cx).placeholder(tr!(cx, "bot.automation_cron_placeholder"))
        });
        let once_mins = cx.new(|cx| TextInputView::new(cx).placeholder("30"));

        let script_command = cx.new(|cx| {
            TextInputView::new(cx).placeholder(tr!(cx, "bot.automation_precheck_placeholder"))
        });

        let script_cwd = cx.new(|cx| {
            TextInputView::new(cx).placeholder(tr!(cx, "bot.automation_script_cwd_placeholder"))
        });

        let script_timeout_secs = cx.new(|cx| {
            let mut input =
                TextInputView::new(cx).placeholder(DEFAULT_BOT_PRECHECK_TIMEOUT_SECS.to_string());
            input.set_value(DEFAULT_BOT_PRECHECK_TIMEOUT_SECS.to_string(), cx);
            input
        });

        let pipeline_cwd = cx.new(|cx| {
            TextInputView::new(cx).placeholder(tr!(cx, "bot.automation_pipeline_cwd_placeholder"))
        });

        let pipeline_max_concurrent = cx.new(|cx| {
            let mut input = TextInputView::new(cx)
                .placeholder(DEFAULT_BOT_PIPELINE_MAX_CONCURRENT_ITEMS.to_string());
            input.set_value(DEFAULT_BOT_PIPELINE_MAX_CONCURRENT_ITEMS.to_string(), cx);
            input
        });

        let pipeline_task_timeout_secs = cx.new(|cx| {
            let mut input = TextInputView::new(cx)
                .placeholder(DEFAULT_BOT_PIPELINE_TASK_TIMEOUT_SECS.to_string());
            input.set_value(DEFAULT_BOT_PIPELINE_TASK_TIMEOUT_SECS.to_string(), cx);
            input
        });

        let summary_prompt = cx.new(|cx| {
            TextAreaView::new(cx)
                .placeholder(tr!(cx, "bot.automation_summary_prompt_placeholder"))
                .min_lines(2)
                .max_lines(4)
        });

        let initial_target = PipelineTargetDraft::new_blank(1, default_provider, cx);

        Self {
            editing_automation_id: None,
            is_pipeline: false,
            name,
            prompt,
            preset: AutomationPresetChoice::Daily,
            hour,
            minute,
            weekday,
            cron,
            once_mins,
            use_home_chat: false,
            script_command,
            script_cwd,
            script_timeout_secs,
            script_mode: BotScriptMode::ExitCode,
            pipeline_cwd,
            pipeline_max_concurrent,
            pipeline_task_timeout_secs,
            targets: vec![initial_target],
            summary_mode: BotSummaryMode::LlmToHomeChat,
            summary_prompt,
            alert_on_script_error: true,
            dry_running: false,
            dry_run_result: None,
        }
    }

    pub(super) fn reset_for_create(
        &mut self,
        default_provider: Option<ProviderId>,
        window: &Window,
        cx: &mut Context<BotAutomationsTab>,
    ) {
        self.editing_automation_id = None;
        self.is_pipeline = false;
        self.preset = AutomationPresetChoice::Daily;
        self.use_home_chat = false;
        self.script_mode = BotScriptMode::ExitCode;
        self.summary_mode = BotSummaryMode::LlmToHomeChat;
        self.alert_on_script_error = true;
        self.dry_running = false;
        self.dry_run_result = None;

        self.name.update(cx, |input, cx| input.clear(window, cx));
        self.prompt.update(cx, |area, cx| area.clear(window, cx));
        self.hour.update(cx, |input, cx| input.clear(window, cx));
        self.minute.update(cx, |input, cx| input.clear(window, cx));
        self.weekday.update(cx, |input, cx| input.clear(window, cx));

        self.cron.update(cx, |input, cx| input.clear(window, cx));
        self.once_mins
            .update(cx, |input, cx| input.clear(window, cx));
        self.script_command
            .update(cx, |input, cx| input.clear(window, cx));
        self.script_cwd
            .update(cx, |input, cx| input.clear(window, cx));
        self.script_timeout_secs.update(cx, |input, cx| {
            input.set_text(DEFAULT_BOT_PRECHECK_TIMEOUT_SECS.to_string(), window, cx);
        });

        self.pipeline_cwd
            .update(cx, |input, cx| input.clear(window, cx));

        self.pipeline_max_concurrent.update(cx, |input, cx| {
            input.set_text(
                DEFAULT_BOT_PIPELINE_MAX_CONCURRENT_ITEMS.to_string(),
                window,
                cx,
            );
        });

        self.pipeline_task_timeout_secs.update(cx, |input, cx| {
            input.set_text(
                DEFAULT_BOT_PIPELINE_TASK_TIMEOUT_SECS.to_string(),
                window,
                cx,
            );
        });

        self.summary_prompt
            .update(cx, |area, cx| area.clear(window, cx));

        self.targets = vec![PipelineTargetDraft::new_blank(1, default_provider, cx)];
    }

    pub(super) fn load_for_edit(
        &mut self,
        auto: &BotAutomationRecord,
        default_provider: Option<ProviderId>,
        window: &Window,
        cx: &mut Context<BotAutomationsTab>,
    ) {
        self.editing_automation_id = Some(auto.id.clone());
        self.is_pipeline = auto.pipeline.is_some();
        self.use_home_chat = matches!(auto.target_mode, BotAutomationTargetMode::HomeChat);
        self.dry_running = false;
        self.dry_run_result = None;

        self.name.update(cx, |input, cx| {
            input.set_text(auto.name.clone(), window, cx)
        });
        self.prompt.update(cx, |area, cx| {
            area.set_text(auto.prompt.clone(), window, cx)
        });

        match &auto.schedule {
            BotAutomationSchedule::Hourly { minute } => {
                self.preset = AutomationPresetChoice::Hourly;
                self.minute
                    .update(cx, |i, cx| i.set_text(minute.to_string(), window, cx));
            }
            BotAutomationSchedule::Daily { hour, minute } => {
                self.preset = AutomationPresetChoice::Daily;
                self.hour
                    .update(cx, |i, cx| i.set_text(hour.to_string(), window, cx));
                self.minute
                    .update(cx, |i, cx| i.set_text(minute.to_string(), window, cx));
            }
            BotAutomationSchedule::Weekdays { hour, minute } => {
                self.preset = AutomationPresetChoice::Weekdays;
                self.hour
                    .update(cx, |i, cx| i.set_text(hour.to_string(), window, cx));
                self.minute
                    .update(cx, |i, cx| i.set_text(minute.to_string(), window, cx));
            }
            BotAutomationSchedule::Weekly {
                day_of_week,
                hour,
                minute,
            } => {
                self.preset = AutomationPresetChoice::Weekly;
                self.weekday
                    .update(cx, |i, cx| i.set_text(day_of_week.to_string(), window, cx));
                self.hour
                    .update(cx, |i, cx| i.set_text(hour.to_string(), window, cx));
                self.minute
                    .update(cx, |i, cx| i.set_text(minute.to_string(), window, cx));
            }
            BotAutomationSchedule::Cron { expression } => {
                self.preset = AutomationPresetChoice::Cron;
                self.cron
                    .update(cx, |i, cx| i.set_text(expression.clone(), window, cx));
            }
            BotAutomationSchedule::Once { run_at_ms } => {
                self.preset = AutomationPresetChoice::Once;
                let mins = run_at_ms.saturating_sub(now_ms()).div_ceil(60_000).max(1);
                self.once_mins
                    .update(cx, |i, cx| i.set_text(mins.to_string(), window, cx));
            }
        }

        if let Some(pre) = auto.precheck.as_ref() {
            self.script_command
                .update(cx, |i, cx| i.set_text(pre.command.clone(), window, cx));
            self.script_cwd.update(cx, |i, cx| {
                i.set_text(pre.cwd.clone().unwrap_or_default(), window, cx);
            });
            self.script_timeout_secs.update(cx, |i, cx| {
                i.set_text(pre.timeout_secs.to_string(), window, cx)
            });
            self.script_mode = pre.mode;
        } else {
            self.script_command.update(cx, |i, cx| i.clear(window, cx));
            self.script_cwd.update(cx, |i, cx| i.clear(window, cx));
            self.script_timeout_secs.update(cx, |i, cx| {
                i.set_text(DEFAULT_BOT_PRECHECK_TIMEOUT_SECS.to_string(), window, cx);
            });
            self.script_mode = BotScriptMode::ExitCode;
        }

        if let Some(pipe) = auto.pipeline.as_ref() {
            self.pipeline_cwd.update(cx, |i, cx| {
                i.set_text(pipe.cwd.clone().unwrap_or_default(), window, cx);
            });
            self.pipeline_max_concurrent.update(cx, |i, cx| {
                i.set_text(pipe.max_concurrent_items.to_string(), window, cx);
            });

            self.pipeline_task_timeout_secs.update(cx, |i, cx| {
                i.set_text(pipe.task_timeout_secs.to_string(), window, cx);
            });
            self.summary_mode = pipe.summary.mode;
            self.summary_prompt.update(cx, |a, cx| {
                a.set_text(pipe.summary.prompt_template.clone(), window, cx);
            });
            self.alert_on_script_error = pipe.summary.alert_on_script_error;

            self.targets = if pipe.targets.is_empty() {
                vec![PipelineTargetDraft::new_blank(1, default_provider, cx)]
            } else {
                pipe.targets
                    .iter()
                    .map(|target| PipelineTargetDraft::from_target(target, cx))
                    .collect()
            };
        } else {
            self.pipeline_cwd.update(cx, |i, cx| i.clear(window, cx));

            self.pipeline_max_concurrent.update(cx, |i, cx| {
                i.set_text(
                    DEFAULT_BOT_PIPELINE_MAX_CONCURRENT_ITEMS.to_string(),
                    window,
                    cx,
                );
            });

            self.pipeline_task_timeout_secs.update(cx, |i, cx| {
                i.set_text(
                    DEFAULT_BOT_PIPELINE_TASK_TIMEOUT_SECS.to_string(),
                    window,
                    cx,
                );
            });

            self.summary_mode = BotSummaryMode::LlmToHomeChat;
            self.summary_prompt.update(cx, |a, cx| a.clear(window, cx));
            self.alert_on_script_error = true;
            self.targets = vec![PipelineTargetDraft::new_blank(1, default_provider, cx)];
        }
    }

    pub(super) fn build_schedule(&self, cx: &App) -> Option<BotAutomationSchedule> {
        let parse_u8 = |input: &Entity<TextInputView>, default: u8| -> Option<u8> {
            let raw = input.read(cx).text().trim().to_string();

            if raw.is_empty() {
                Some(default)
            } else {
                raw.parse::<u8>().ok()
            }
        };

        let schedule = match self.preset {
            AutomationPresetChoice::Hourly => BotAutomationSchedule::Hourly {
                minute: parse_u8(&self.minute, 0)?,
            },
            AutomationPresetChoice::Daily => BotAutomationSchedule::Daily {
                hour: parse_u8(&self.hour, 9)?,
                minute: parse_u8(&self.minute, 0)?,
            },
            AutomationPresetChoice::Weekdays => BotAutomationSchedule::Weekdays {
                hour: parse_u8(&self.hour, 9)?,
                minute: parse_u8(&self.minute, 0)?,
            },
            AutomationPresetChoice::Weekly => BotAutomationSchedule::Weekly {
                day_of_week: parse_u8(&self.weekday, 1)?,
                hour: parse_u8(&self.hour, 9)?,
                minute: parse_u8(&self.minute, 0)?,
            },
            AutomationPresetChoice::Cron => BotAutomationSchedule::Cron {
                expression: self.cron.read(cx).text().trim().to_string(),
            },
            AutomationPresetChoice::Once => {
                let raw = self.once_mins.read(cx).text().trim().to_string();

                let mins = if raw.is_empty() {
                    30
                } else {
                    raw.parse::<u64>().ok()?
                };

                BotAutomationSchedule::Once {
                    run_at_ms: now_ms().saturating_add(mins.max(1).saturating_mul(60_000)),
                }
            }
        };

        validate_schedule(&schedule, None).ok()?;

        Some(schedule)
    }

    pub(super) fn build_precheck(&self, cx: &App) -> Option<BotAutomationPrecheck> {
        let command = self.script_command.read(cx).text().trim().to_string();

        if command.is_empty() {
            return None;
        }

        let timeout_secs = self
            .script_timeout_secs
            .read(cx)
            .text()
            .trim()
            .parse::<u32>()
            .unwrap_or(DEFAULT_BOT_PRECHECK_TIMEOUT_SECS)
            .clamp(1, MAX_BOT_PRECHECK_TIMEOUT_SECS);

        let cwd_raw = self.script_cwd.read(cx).text().trim().to_string();
        let cwd = (!cwd_raw.is_empty()).then_some(cwd_raw);

        Some(BotAutomationPrecheck {
            command,
            timeout_secs,
            cwd,
            mode: self.script_mode,
        })
    }

    pub(super) fn build_pipeline(
        &self,
        providers: &[(ProviderId, String)],
        cx: &App,
    ) -> Option<BotAutomationPipeline> {
        if !self.is_pipeline {
            return None;
        }

        let fallback_provider = providers.first().map(|(id, _)| id.clone());
        let mut built_targets = Vec::with_capacity(self.targets.len());

        for draft in &self.targets {
            let id = draft.id_input.read(cx).text().trim().to_string();
            let name = draft.name_input.read(cx).text().trim().to_string();
            let prompt_template = draft.prompt_input.read(cx).text().trim().to_string();

            let provider_id = draft
                .provider_id
                .clone()
                .or_else(|| fallback_provider.clone())?;

            if id.is_empty() || name.is_empty() || prompt_template.is_empty() {
                return None;
            }

            let opt_str = |input: &Entity<TextInputView>| -> Option<String> {
                let raw = input.read(cx).text().trim().to_string();
                (!raw.is_empty()).then_some(raw)
            };

            built_targets.push(BotPipelineTarget {
                id,
                name,
                provider_id,
                model_override: opt_str(&draft.model_input),
                thought_level_override: opt_str(&draft.thought_input),
                permission_mode: opt_str(&draft.permission_input),
                prompt_template,
                report_path_template: opt_str(&draft.report_path_input),
            });
        }

        if built_targets.is_empty() {
            return None;
        }

        let cwd_raw = self.pipeline_cwd.read(cx).text().trim().to_string();
        let cwd = (!cwd_raw.is_empty()).then_some(cwd_raw);

        let max_concurrent_items = self
            .pipeline_max_concurrent
            .read(cx)
            .text()
            .trim()
            .parse::<u32>()
            .unwrap_or(DEFAULT_BOT_PIPELINE_MAX_CONCURRENT_ITEMS)
            .clamp(1, MAX_BOT_PIPELINE_CONCURRENT_ITEMS);

        let task_timeout_secs = self
            .pipeline_task_timeout_secs
            .read(cx)
            .text()
            .trim()
            .parse::<u32>()
            .unwrap_or(DEFAULT_BOT_PIPELINE_TASK_TIMEOUT_SECS)
            .clamp(
                MIN_BOT_PIPELINE_TASK_TIMEOUT_SECS,
                MAX_BOT_PIPELINE_TASK_TIMEOUT_SECS,
            );

        let summary_prompt = self.summary_prompt.read(cx).text().trim().to_string();

        Some(BotAutomationPipeline {
            workspace_id: None,
            cwd,
            max_concurrent_items,
            task_timeout_secs,
            targets: built_targets,
            summary: BotPipelineSummaryConfig {
                mode: self.summary_mode,
                prompt_template: summary_prompt,
                alert_on_script_error: self.alert_on_script_error,
            },
        })
    }
}

pub(super) fn render_automation_form(
    tab: &BotAutomationsTab,
    form: &AutomationFormState,
    cx: &mut Context<BotAutomationsTab>,
) -> Div {
    let fg_secondary = cx.theme().fg_secondary;
    let is_editing = form.editing_automation_id.is_some();

    let mode_options = vec![
        SegmentOption::with_icon(IconName::Clock, tr!(cx, "bot.automation_mode_prompt")),
        SegmentOption::with_icon(IconName::Layers, tr!(cx, "bot.automation_mode_pipeline")),
    ];

    let this_mode = cx.entity().clone();
    let this_preset = cx.entity().clone();
    let this_script_mode = cx.entity().clone();

    let preset_options: Vec<SelectOption> = AutomationPresetChoice::ALL
        .iter()
        .map(|preset| SelectOption::new(preset_label(*preset, cx)))
        .collect();

    let script_mode_options = vec![
        SelectOption::new(tr!(cx, "bot.automation_script_mode_exit_code")),
        SelectOption::new(tr!(cx, "bot.automation_script_mode_json")),
    ];

    let script_mode_idx = match form.script_mode {
        BotScriptMode::ExitCode => 0,
        BotScriptMode::JsonFanOut => 1,
    };

    let schedule_inputs = match form.preset {
        AutomationPresetChoice::Hourly => bot_labeled_field(
            tr!(cx, "bot.automation_minute_label"),
            form.minute.clone(),
            false,
        ),
        AutomationPresetChoice::Daily | AutomationPresetChoice::Weekdays => h_stack(8.0)
            .child(bot_labeled_field(
                tr!(cx, "bot.automation_hour_label"),
                form.hour.clone(),
                true,
            ))
            .child(bot_labeled_field(
                tr!(cx, "bot.automation_minute_label"),
                form.minute.clone(),
                true,
            )),
        AutomationPresetChoice::Weekly => h_stack(6.0)
            .child(bot_labeled_field(
                tr!(cx, "bot.automation_weekday_label"),
                form.weekday.clone(),
                true,
            ))
            .child(bot_labeled_field(
                tr!(cx, "bot.automation_hour_label"),
                form.hour.clone(),
                true,
            ))
            .child(bot_labeled_field(
                tr!(cx, "bot.automation_minute_label"),
                form.minute.clone(),
                true,
            )),
        AutomationPresetChoice::Cron => div().child(form.cron.clone()),
        AutomationPresetChoice::Once => bot_labeled_field(
            tr!(cx, "bot.automation_once_minutes_label"),
            form.once_mins.clone(),
            false,
        ),
    };

    let mut script_section = bot_card_section(tr!(cx, "bot.automation_script_section"), cx)
        .child(form.script_command.clone())
        .child(
            h_between_gap(8.0)
                .child(text_el(
                    11.0,
                    fg_secondary,
                    tr!(cx, "bot.automation_script_mode_label"),
                ))
                .child(
                    Select::auto(
                        "bot-auto-script-mode-select",
                        script_mode_options,
                        script_mode_idx,
                    )
                    .compact(true)
                    .align(SelectAlign::Right)
                    .on_select(move |&idx, _window, cx| {
                        this_script_mode.update(cx, |this, cx| {
                            let next = if idx == 1 {
                                BotScriptMode::JsonFanOut
                            } else {
                                BotScriptMode::ExitCode
                            };

                            if let Some(form) = this.form.as_mut()
                                && form.script_mode != next
                            {
                                form.script_mode = next;
                                cx.notify();
                            }
                        });
                    }),
                ),
        )
        .child(
            h_stack(6.0)
                .child(bot_labeled_field(
                    tr!(cx, "bot.automation_script_cwd_label"),
                    form.script_cwd.clone(),
                    true,
                ))
                .child(div().w(px(78.0)).child(bot_labeled_field(
                    tr!(cx, "bot.automation_script_timeout_label"),
                    form.script_timeout_secs.clone(),
                    false,
                ))),
        )
        .child(
            h_between_gap(6.0).child(
                Button::new(
                    "bot-auto-dry-run-btn",
                    if form.dry_running {
                        tr!(cx, "bot.automation_dry_run_running")
                    } else {
                        tr!(cx, "bot.automation_dry_run_btn")
                    },
                )
                .size(UiSize::Xs)
                .secondary()
                .icon(IconName::Terminal)
                .disabled(form.dry_running)
                .on_click(cx.listener(|this, _ev, _window, cx| {
                    this.trigger_dry_run(cx);
                })),
            ),
        );

    if let Some(preview) = form.dry_run_result.as_ref() {
        script_section = script_section.child(render_dry_run_preview(preview, cx));
    }

    let mut card = bot_card(8.0, cx)
        .child(
            SegmentedControl::new(
                "bot-auto-exec-mode",
                mode_options,
                usize::from(form.is_pipeline),
            )
            .compact(true)
            .on_select(move |&idx, _window, cx| {
                this_mode.update(cx, |this, cx| {
                    let next_pipeline = idx == 1;

                    if let Some(form) = this.form.as_mut()
                        && form.is_pipeline != next_pipeline
                    {
                        form.is_pipeline = next_pipeline;

                        if next_pipeline && form.script_mode == BotScriptMode::ExitCode {
                            form.script_mode = BotScriptMode::JsonFanOut;
                        }

                        cx.notify();
                    }
                });
            }),
        )
        .child(form.name.clone())
        .child(
            h_between_gap(8.0)
                .child(text_el(
                    11.5,
                    fg_secondary,
                    tr!(cx, "bot.automation_schedule_label"),
                ))
                .child(
                    Select::auto(
                        "bot-auto-preset-select",
                        preset_options,
                        form.preset.index(),
                    )
                    .compact(true)
                    .align(SelectAlign::Right)
                    .on_select(move |&idx, _window, cx| {
                        this_preset.update(cx, |this, cx| {
                            let next = AutomationPresetChoice::from_index(idx);

                            if let Some(form) = this.form.as_mut()
                                && form.preset != next
                            {
                                form.preset = next;
                                cx.notify();
                            }
                        });
                    }),
                ),
        )
        .child(schedule_inputs)
        .child(script_section);

    if form.is_pipeline {
        let providers = tab.available_providers(cx);
        card = card.child(render_pipeline_section(form, &providers, cx));
    } else {
        let target_label = if form.use_home_chat {
            tr!(cx, "bot.automation_target_home_chat")
        } else {
            tr!(cx, "bot.automation_target_new_chat")
        };

        card = card.child(form.prompt.clone()).child(
            h_stack(6.0)
                .child(
                    ToggleSwitch::new("bot-auto-target-home-toggle", form.use_home_chat).on_toggle(
                        cx.listener(|this, &checked, _window, cx| {
                            if let Some(form) = this.form.as_mut()
                                && form.use_home_chat != checked
                            {
                                form.use_home_chat = checked;
                                cx.notify();
                            }
                        }),
                    ),
                )
                .child(text_el(11.5, fg_secondary, target_label)),
        );
    }

    let submit_label = if is_editing {
        tr!(cx, "bot.automation_save_btn")
    } else {
        tr!(cx, "bot.automation_create_btn")
    };

    card.child(
        h_between_gap(8.0).child(div()).child(
            h_stack(6.0)
                .child(
                    Button::new("bot-auto-form-cancel", tr!(cx, "common.cancel"))
                        .size(UiSize::Sm)
                        .ghost()
                        .on_click(cx.listener(|this, _ev, _window, cx| {
                            if this.show_form {
                                this.show_form = false;

                                if let Some(form) = this.form.as_mut() {
                                    form.editing_automation_id = None;
                                    form.dry_run_result = None;
                                }

                                cx.notify();
                            }
                        })),
                )
                .child(
                    Button::new("bot-auto-form-submit", submit_label)
                        .size(UiSize::Sm)
                        .primary()
                        .disabled(tab.busy)
                        .on_click(cx.listener(|this, _ev, _window, cx| {
                            this.submit_form(cx);
                        })),
                ),
        ),
    )
}

fn render_pipeline_section(
    form: &AutomationFormState,
    providers: &[(ProviderId, String)],
    cx: &mut Context<BotAutomationsTab>,
) -> Div {
    let theme = cx.theme();

    let mut section = bot_card_section(tr!(cx, "bot.automation_pipeline_section"), cx)
        .child(bot_labeled_field(
            tr!(cx, "bot.automation_pipeline_cwd_label"),
            form.pipeline_cwd.clone(),
            false,
        ))
        .child(
            h_stack(6.0)
                .child(bot_labeled_field(
                    tr!(cx, "bot.automation_pipeline_concurrency_label"),
                    form.pipeline_max_concurrent.clone(),
                    true,
                ))
                .child(bot_labeled_field(
                    tr!(cx, "bot.automation_pipeline_timeout_label"),
                    form.pipeline_task_timeout_secs.clone(),
                    true,
                )),
        );

    let can_remove = form.targets.len() > 1;
    let provider_options: Vec<SelectOption> = providers
        .iter()
        .map(|(_, name)| SelectOption::new(SharedString::from(name.clone())))
        .collect();
    let provider_ids: Rc<[ProviderId]> = providers.iter().map(|(id, _)| id.clone()).collect();

    for (idx, draft) in form.targets.iter().enumerate() {
        let selected_provider_idx = draft
            .provider_id
            .as_ref()
            .and_then(|pid| providers.iter().position(|(id, _)| id == pid))
            .unwrap_or(0);

        let this_provider = cx.entity().clone();
        let providers_for_cb = Rc::clone(&provider_ids);

        let target_card = v_stack(6.0)
            .p(px(8.0))
            .surface(6.0, theme.border_subtle, theme.bg_control)
            .child(
                h_between_gap(6.0)
                    .child(
                        h_stack(6.0)
                            .flex_1()
                            .child(bot_labeled_field(
                                tr!(cx, "bot.automation_target_id_label"),
                                draft.id_input.clone(),
                                true,
                            ))
                            .child(bot_labeled_field(
                                tr!(cx, "bot.automation_target_name_label"),
                                draft.name_input.clone(),
                                true,
                            )),
                    )
                    .when(can_remove, |el| {
                        el.child(
                            IconButton::new(
                                SharedString::from(format!("bot-auto-target-del-{idx}")),
                                IconName::Trash,
                            )
                            .size(UiSize::Xs)
                            .ghost()
                            .tooltip(tooltip_text(tr!(cx, "common.delete")))
                            .on_click(cx.listener(
                                move |this, _ev, _window, cx| {
                                    if let Some(form) = this.form.as_mut()
                                        && form.targets.len() > 1
                                        && idx < form.targets.len()
                                    {
                                        form.targets.remove(idx);
                                        cx.notify();
                                    }
                                },
                            )),
                        )
                    }),
            )
            .when(!provider_options.is_empty(), |el| {
                el.child(
                    h_between_gap(8.0)
                        .child(text_el(
                            11.0,
                            theme.fg_secondary,
                            tr!(cx, "bot.automation_target_provider_label"),
                        ))
                        .child(
                            Select::auto(
                                SharedString::from(format!("bot-auto-target-provider-{idx}")),
                                provider_options.clone(),
                                selected_provider_idx,
                            )
                            .compact(true)
                            .align(SelectAlign::Right)
                            .on_select(move |&sel_idx, _window, cx| {
                                if let Some(next_id) = providers_for_cb.get(sel_idx).cloned() {
                                    this_provider.update(cx, |this, cx| {
                                        if let Some(form) = this.form.as_mut()
                                            && let Some(target) = form.targets.get_mut(idx)
                                            && target.provider_id.as_ref() != Some(&next_id)
                                        {
                                            target.provider_id = Some(next_id);
                                            cx.notify();
                                        }
                                    });
                                }
                            }),
                        ),
                )
            })
            .child(
                h_stack(6.0)
                    .child(bot_labeled_field(
                        tr!(cx, "bot.automation_target_model_label"),
                        draft.model_input.clone(),
                        true,
                    ))
                    .child(div().w(px(74.0)).child(bot_labeled_field(
                        tr!(cx, "bot.automation_target_thought_label"),
                        draft.thought_input.clone(),
                        false,
                    )))
                    .child(div().w(px(86.0)).child(bot_labeled_field(
                        tr!(cx, "bot.automation_target_permission_label"),
                        draft.permission_input.clone(),
                        false,
                    ))),
            )
            .child(draft.prompt_input.clone())
            .child(draft.report_path_input.clone());

        section = section.child(target_card);
    }

    if form.targets.len() < MAX_BOT_PIPELINE_TARGETS {
        section = section.child(
            Button::new(
                "bot-auto-add-target",
                tr!(cx, "bot.automation_pipeline_add_target"),
            )
            .size(UiSize::Xs)
            .secondary()
            .icon(IconName::Plus)
            .on_click(cx.listener(|this, _ev, _window, cx| {
                let default_provider = this.default_provider_id(cx);

                let next_ordinal = this
                    .form
                    .as_ref()
                    .filter(|form| form.targets.len() < MAX_BOT_PIPELINE_TARGETS)
                    .map(|form| form.targets.len() + 1);

                if let Some(ordinal) = next_ordinal {
                    let draft = PipelineTargetDraft::new_blank(ordinal, default_provider, cx);

                    if let Some(form) = this.form.as_mut() {
                        form.targets.push(draft);
                        cx.notify();
                    }
                }
            })),
        );
    }

    let summary_mode_options = vec![
        SelectOption::new(tr!(cx, "bot.automation_summary_mode_llm")),
        SelectOption::new(tr!(cx, "bot.automation_summary_mode_direct")),
        SelectOption::new(tr!(cx, "bot.automation_summary_mode_none")),
    ];

    let summary_mode_idx = match form.summary_mode {
        BotSummaryMode::LlmToHomeChat => 0,
        BotSummaryMode::DirectToHomeChat => 1,
        BotSummaryMode::None => 2,
    };

    let this_summary = cx.entity().clone();

    let summary_section = bot_card_section(tr!(cx, "bot.automation_summary_section"), cx)
        .child(
            h_between_gap(8.0)
                .child(text_el(
                    11.0,
                    theme.fg_secondary,
                    tr!(cx, "bot.automation_summary_mode_label"),
                ))
                .child(
                    Select::auto(
                        "bot-auto-summary-mode-select",
                        summary_mode_options,
                        summary_mode_idx,
                    )
                    .compact(true)
                    .align(SelectAlign::Right)
                    .on_select(move |&idx, _window, cx| {
                        this_summary.update(cx, |this, cx| {
                            let next = match idx {
                                1 => BotSummaryMode::DirectToHomeChat,
                                2 => BotSummaryMode::None,
                                _ => BotSummaryMode::LlmToHomeChat,
                            };

                            if let Some(form) = this.form.as_mut()
                                && form.summary_mode != next
                            {
                                form.summary_mode = next;
                                cx.notify();
                            }
                        });
                    }),
                ),
        )
        .when(form.summary_mode != BotSummaryMode::None, |el| {
            el.child(form.summary_prompt.clone())
        })
        .child(
            h_stack(6.0)
                .child(
                    ToggleSwitch::new("bot-auto-alert-script-err", form.alert_on_script_error)
                        .on_toggle(cx.listener(|this, &checked, _window, cx| {
                            if let Some(form) = this.form.as_mut()
                                && form.alert_on_script_error != checked
                            {
                                form.alert_on_script_error = checked;
                                cx.notify();
                            }
                        })),
                )
                .child(text_el(
                    11.0,
                    theme.fg_secondary,
                    tr!(cx, "bot.automation_alert_script_error"),
                )),
        );

    v_stack(6.0).child(section).child(summary_section)
}

fn render_dry_run_preview(
    preview: &ScriptDryRunResult,
    cx: &mut Context<BotAutomationsTab>,
) -> Div {
    let theme = cx.theme();
    let mono = theme.mono_font_family.clone();

    let (status_label, status_tone, detail_msg) = match &preview.evaluation {
        ScriptEvaluation::Dispatch {
            items,
            script_errors,
            ..
        } => {
            let err_note = (!script_errors.is_empty()).then(|| script_errors.join("; "));
            (
                tr!(cx, "bot.automation_dry_run_dispatch", count = items.len()),
                UiTone::Ok,
                err_note,
            )
        }
        ScriptEvaluation::Noop { reason, .. } => (
            tr!(cx, "bot.automation_dry_run_noop"),
            UiTone::Warn,
            reason.clone(),
        ),
        ScriptEvaluation::Error { message, .. } => (
            tr!(cx, "bot.automation_dry_run_error"),
            UiTone::Danger,
            Some(message.clone()),
        ),
    };

    let code_text = preview
        .precheck
        .exit_code
        .map_or_else(|| "none".to_string(), |c| c.to_string());

    let mut box_el = v_stack(4.0)
        .p(px(8.0))
        .surface(6.0, theme.border_subtle, theme.bg_canvas)
        .child(
            h_between_gap(6.0)
                .child(
                    h_wrap(6.0)
                        .child(
                            Icon::new(IconName::Terminal)
                                .size(px(12.0))
                                .color(theme.fg_muted),
                        )
                        .child(
                            text_el(
                                11.0,
                                theme.fg_primary,
                                tr!(cx, "bot.automation_dry_run_title"),
                            )
                            .font_weight(FontWeight::MEDIUM),
                        )
                        .child(Badge::new(status_label).tone(status_tone))
                        .child(text_el(
                            10.5,
                            theme.fg_muted,
                            tr!(
                                cx,
                                "bot.automation_precheck_detail",
                                code = code_text,
                                ms = preview.precheck.duration_ms
                            ),
                        )),
                )
                .child(
                    IconButton::new("bot-auto-dry-run-dismiss", IconName::X)
                        .size(UiSize::Xs)
                        .ghost()
                        .on_click(cx.listener(|this, _ev, _window, cx| {
                            if let Some(form) = this.form.as_mut()
                                && form.dry_run_result.is_some()
                            {
                                form.dry_run_result = None;
                                cx.notify();
                            }
                        })),
                ),
        )
        .when_some(detail_msg, |el, msg| {
            el.child(text_el(11.0, theme.fg_secondary, SharedString::from(msg)))
        });

    let stdout_trimmed = preview.precheck.stdout.trim();

    if matches!(preview.evaluation, ScriptEvaluation::Error { .. }) && !stdout_trimmed.is_empty() {
        let snippet = truncate_chars_ascii_ellipsis(stdout_trimmed, MAX_DRY_RUN_OUTPUT_CHARS);

        box_el = box_el.child(
            div()
                .p(px(6.0))
                .rounded(px(4.0))
                .bg(theme.bg_panel)
                .font_family(mono.clone())
                .text_size(px(10.5))
                .text_color(theme.fg_secondary)
                .child(SharedString::from(format!("stdout: {snippet}"))),
        );
    }

    let stderr_trimmed = preview.precheck.stderr.trim();

    if !stderr_trimmed.is_empty() {
        let snippet = truncate_chars_ascii_ellipsis(stderr_trimmed, MAX_DRY_RUN_OUTPUT_CHARS);

        box_el = box_el.child(
            div()
                .p(px(6.0))
                .rounded(px(4.0))
                .bg(theme.bg_panel)
                .font_family(mono.clone())
                .text_size(px(10.5))
                .text_color(theme.fg_secondary)
                .child(SharedString::from(format!("stderr: {snippet}"))),
        );
    }

    for item in preview.items.iter().take(4) {
        let mut item_box = v_stack(3.0)
            .pt(px(4.0))
            .border_t_1()
            .border_color(theme.border_subtle)
            .child(
                h_wrap(6.0)
                    .child(Badge::new(SharedString::from(item.item_key.clone())).mono())
                    .when_some(item.label.clone(), |el, lbl| {
                        el.child(text_el(10.5, theme.fg_muted, SharedString::from(lbl)))
                    }),
            );

        for target in &item.targets {
            let prompt_preview = truncate_chars_ascii_ellipsis(
                &target.rendered_prompt,
                MAX_DRY_RUN_PROMPT_PREVIEW_CHARS,
            );

            let mut unresolved = target.unresolved_prompt_vars.clone();
            unresolved.extend(target.unresolved_report_vars.iter().cloned());

            item_box = item_box.child(
                v_stack(2.0)
                    .pl(px(8.0))
                    .child(
                        h_wrap(4.0)
                            .child(
                                text_el(
                                    10.5,
                                    theme.fg_primary,
                                    SharedString::from(format!(
                                        "{} ({})",
                                        target.target_name, target.provider_id
                                    )),
                                )
                                .font_weight(FontWeight::MEDIUM),
                            )
                            .when(!unresolved.is_empty(), |el| {
                                el.child(
                                    Badge::new(tr!(
                                        cx,
                                        "bot.automation_dry_run_unresolved",
                                        vars = unresolved.join(", ")
                                    ))
                                    .tone(UiTone::Warn),
                                )
                            }),
                    )
                    .child(text_el(
                        10.5,
                        theme.fg_secondary,
                        SharedString::from(prompt_preview),
                    ))
                    .when_some(target.rendered_report_path.clone(), |el, path| {
                        el.child(
                            div()
                                .font_family(mono.clone())
                                .text_size(px(10.0))
                                .text_color(theme.fg_muted)
                                .child(SharedString::from(path)),
                        )
                    }),
            );
        }

        box_el = box_el.child(item_box);
    }

    box_el
}
