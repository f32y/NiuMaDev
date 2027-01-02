//! Independent GPUI modal dialog entity for creating or editing a Bot automation / Fan-out
//! pipeline, with inline Dry-run script preview and composer-aligned Model & Reasoning Effort
//! dropdown selectors.

use std::collections::HashSet;
use std::rc::Rc;

use anyhow::Context as _;
use gpui::prelude::FluentBuilder;
use gpui::{
    App, AppContext, Context, Div, Entity, Focusable, FontWeight, IntoElement, ParentElement,
    Render, SharedString, Styled, Subscription, Window, div, px,
};
use nmd_base::FieldUpdate;
use nmd_base::format::truncate_chars_ascii_ellipsis;
use nmd_base::id::{BotAutomationId, BotId, DeviceId, ProviderId};
use nmd_bot::{
    CreateBotAutomationRequest, ScriptDryRunResult, ScriptEvaluation, UpdateBotAutomationRequest,
    validate_schedule,
};
use nmd_i18n::{UiLocale, tr};
use nmd_protocol::bot::{
    BotAutomationPipeline, BotAutomationPrecheck, BotAutomationRecord, BotAutomationSchedule,
    BotAutomationTargetMode, BotPipelineSummaryConfig, BotPipelineTarget, BotScriptMode,
    BotSummaryMode, DEFAULT_BOT_PIPELINE_MAX_CONCURRENT_ITEMS,
    DEFAULT_BOT_PIPELINE_TASK_TIMEOUT_SECS, DEFAULT_BOT_PRECHECK_TIMEOUT_SECS,
    MAX_BOT_PIPELINE_CONCURRENT_ITEMS, MAX_BOT_PIPELINE_TARGETS,
    MAX_BOT_PIPELINE_TASK_TIMEOUT_SECS, MAX_BOT_PRECHECK_TIMEOUT_SECS,
    MIN_BOT_PIPELINE_TASK_TIMEOUT_SECS,
};
use nmd_remote_core::protocol::RemoteProviderSummary;
use nmd_ui::{
    ActiveTheme, AsyncWeakEntity, Badge, Button, Disableable, FormField, Icon, IconButton,
    IconName, ModalDialog, ModalFooter, OVERLAY_PRIORITY_DIALOG_SELECT, SegmentOption,
    SegmentedControl, Select, SelectAlign, SelectOption, StyledExt, TextAreaView, TextInputView,
    Theme, ToggleSwitch, UiSize, UiTone, dismiss_active_select, h_between_gap, h_stack, h_wrap,
    text_el, tooltip_text, v_stack,
};

use crate::app_runtime::{RemoteBotAutomationUpsertParams, call_tokio, now_ms};
use crate::app_state::AppState;
use crate::views::ShellOverlayState;
use crate::views::bot_panel::model_options::{
    BotModelOptionsCache, defer_ensure_bot_provider_models_loaded,
    ensure_bot_provider_models_loaded, reconcile_thought_override_for_target,
    render_bot_model_select, render_bot_thought_select,
};
use crate::views::bot_panel::{
    bot_card_section, bot_labeled_field, bump_remote_bot_detail_if_ok,
    selectable_bot_providers_for_target, spawn_bot_mutation,
};
use crate::views::shell_overlays::OverlayToastExt;

const MAX_DRY_RUN_OUTPUT_CHARS: usize = 600;
const MAX_DRY_RUN_PROMPT_PREVIEW_CHARS: usize = 300;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AutomationPresetChoice {
    Hourly,
    Daily,
    Weekdays,
    Weekly,
    Cron,
    Once,
}

impl AutomationPresetChoice {
    const ALL: [Self; 6] = [
        Self::Hourly,
        Self::Daily,
        Self::Weekdays,
        Self::Weekly,
        Self::Cron,
        Self::Once,
    ];

    const fn index(self) -> usize {
        match self {
            Self::Hourly => 0,
            Self::Daily => 1,
            Self::Weekdays => 2,
            Self::Weekly => 3,
            Self::Cron => 4,
            Self::Once => 5,
        }
    }

    const fn from_index(idx: usize) -> Self {
        match idx {
            0 => Self::Hourly,
            1 => Self::Daily,
            2 => Self::Weekdays,
            3 => Self::Weekly,
            4 => Self::Cron,
            _ => Self::Once,
        }
    }
}

fn preset_label(preset: AutomationPresetChoice, cx: &App) -> SharedString {
    match preset {
        AutomationPresetChoice::Hourly => tr!(cx, "bot.automation_preset_hourly"),
        AutomationPresetChoice::Daily => tr!(cx, "bot.automation_preset_daily"),
        AutomationPresetChoice::Weekdays => tr!(cx, "bot.automation_preset_weekdays"),
        AutomationPresetChoice::Weekly => tr!(cx, "bot.automation_preset_weekly"),
        AutomationPresetChoice::Cron => tr!(cx, "bot.automation_preset_cron"),
        AutomationPresetChoice::Once => tr!(cx, "bot.automation_preset_once"),
    }
}

struct PipelineTargetDraft {
    id_input: Entity<TextInputView>,
    name_input: Entity<TextInputView>,
    provider_id: Option<ProviderId>,
    model_override: Option<String>,
    thought_level_override: Option<String>,
    model_options_cache: BotModelOptionsCache,
    permission_input: Entity<TextInputView>,
    prompt_input: Entity<TextAreaView>,
    report_path_input: Entity<TextInputView>,
}

impl PipelineTargetDraft {
    fn new_blank(
        ordinal: usize,
        default_provider: Option<ProviderId>,
        cx: &mut Context<BotAutomationFormDialog>,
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
            model_override: None,
            thought_level_override: None,
            model_options_cache: BotModelOptionsCache::default(),
            permission_input,
            prompt_input,
            report_path_input,
        }
    }

    fn from_target(target: &BotPipelineTarget, cx: &mut Context<BotAutomationFormDialog>) -> Self {
        let id_val = target.id.clone();
        let name_val = target.name.clone();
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
            model_override: target
                .model_override
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            thought_level_override: target
                .thought_level_override
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            model_options_cache: BotModelOptionsCache::default(),
            permission_input,
            prompt_input,
            report_path_input,
        }
    }
}

struct AutomationFormState {
    editing_automation_id: Option<BotAutomationId>,
    is_pipeline: bool,
    name: Entity<TextInputView>,
    prompt: Entity<TextAreaView>,
    preset: AutomationPresetChoice,
    hour: Entity<TextInputView>,
    minute: Entity<TextInputView>,
    weekday: Entity<TextInputView>,
    cron: Entity<TextInputView>,
    once_mins: Entity<TextInputView>,
    use_home_chat: bool,
    script_command: Entity<TextInputView>,
    script_cwd: Entity<TextInputView>,
    script_timeout_secs: Entity<TextInputView>,
    script_mode: BotScriptMode,
    pipeline_cwd: Entity<TextInputView>,
    pipeline_max_concurrent: Entity<TextInputView>,
    pipeline_task_timeout_secs: Entity<TextInputView>,
    targets: Vec<PipelineTargetDraft>,
    summary_mode: BotSummaryMode,
    summary_prompt: Entity<TextAreaView>,
    alert_on_script_error: bool,
    dry_running: bool,
    dry_run_result: Option<ScriptDryRunResult>,
}

impl AutomationFormState {
    fn new(
        default_provider: Option<ProviderId>,
        cx: &mut Context<BotAutomationFormDialog>,
    ) -> Self {
        let name = cx.new(|cx| {
            TextInputView::new(cx).placeholder(tr!(cx, "bot.automation_name_placeholder"))
        });

        let prompt = cx.new(|cx| {
            TextAreaView::new(cx)
                .placeholder(tr!(cx, "bot.automation_prompt_placeholder"))
                .min_lines(3)
                .max_lines(6)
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

    fn reset_for_create(
        &mut self,
        default_provider: Option<ProviderId>,
        window: &Window,
        cx: &mut Context<BotAutomationFormDialog>,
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

    fn load_for_edit(
        &mut self,
        auto: &BotAutomationRecord,
        default_provider: Option<ProviderId>,
        window: &Window,
        cx: &mut Context<BotAutomationFormDialog>,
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

    fn build_schedule(&self, cx: &App) -> Option<BotAutomationSchedule> {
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

    fn build_precheck(&self, cx: &App) -> Option<BotAutomationPrecheck> {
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

    fn build_pipeline(
        &self,
        store: &AppState,
        host_id: Option<&DeviceId>,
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

            let model_override = draft
                .model_override
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);

            let thought_level_override = reconcile_thought_override_for_target(
                store,
                host_id,
                Some(&provider_id),
                model_override.as_deref(),
                draft.thought_level_override.as_deref(),
                cx,
            );

            built_targets.push(BotPipelineTarget {
                id,
                name,
                provider_id,
                model_override,
                thought_level_override,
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

pub(crate) struct BotAutomationFormDialog {
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    host_id: Option<DeviceId>,
    bot_id: Option<BotId>,
    form: Option<AutomationFormState>,
    busy: bool,
    open: bool,
    last_providers_revision: u64,
    last_health_refreshing_revision: u64,
    last_remote_peers_revision: u64,
    last_remote_providers: Vec<RemoteProviderSummary>,
    _subscriptions: Vec<Subscription>,
}

impl BotAutomationFormDialog {
    pub(crate) fn new(
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let (last_providers_revision, health_store, remote_peers) = {
            let s = store.read(cx);
            (
                s.providers_revision(),
                s.provider_health_store().clone(),
                s.remote_peers_store().clone(),
            )
        };

        let last_health_refreshing_revision = health_store.read(cx).refreshing_revision();
        let last_remote_peers_revision = remote_peers.read(cx).revision();

        let store_sub = cx.observe(&store, |this, store, cx| {
            let rev = store.read(cx).providers_revision();

            if rev == this.last_providers_revision {
                return;
            }

            this.last_providers_revision = rev;

            if this.open && this.host_id.is_none() {
                cx.notify();
            }
        });

        let health_sub = cx.observe(&health_store, |this, health, cx| {
            let rev = health.read(cx).refreshing_revision();

            if rev == this.last_health_refreshing_revision {
                return;
            }

            this.last_health_refreshing_revision = rev;

            if this.open && this.host_id.is_none() {
                cx.notify();
            }
        });

        let remote_peers_sub = cx.observe(&remote_peers, |this, rp, cx| {
            let rev = rp.read(cx).revision();

            if rev == this.last_remote_peers_revision {
                return;
            }

            this.last_remote_peers_revision = rev;

            if !this.open {
                return;
            }

            let Some(host_id) = this.host_id.as_ref() else {
                return;
            };

            let next_providers = rp
                .read(cx)
                .peer(host_id)
                .map(|p| p.providers.clone())
                .unwrap_or_default();

            if this.last_remote_providers != next_providers {
                this.last_remote_providers = next_providers;
                cx.notify();
            }
        });

        let theme_sub = cx.observe_global::<Theme>(|this, cx| {
            if this.open {
                cx.notify();
            }
        });

        let locale_sub = cx.observe_global::<UiLocale>(|this, cx| {
            if this.open {
                cx.notify();
            }
        });

        Self {
            store,
            overlays,
            host_id: None,
            bot_id: None,
            form: None,
            busy: false,
            open: false,
            last_providers_revision,
            last_health_refreshing_revision,
            last_remote_peers_revision,
            last_remote_providers: Vec::new(),
            _subscriptions: vec![
                store_sub,
                health_sub,
                remote_peers_sub,
                theme_sub,
                locale_sub,
            ],
        }
    }

    pub(crate) fn set_open(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.open != open {
            self.open = open;
            if !open {
                dismiss_active_select(cx);
            }
            cx.notify();
        }
    }

    fn available_providers(&self, cx: &App) -> Vec<(ProviderId, String)> {
        selectable_bot_providers_for_target(self.store.read(cx), self.host_id.as_ref(), cx)
    }

    fn default_provider_id(&self, cx: &App) -> Option<ProviderId> {
        if let Some(ref host_id) = self.host_id {
            let rp_store = self.store.read(cx).remote_peers_store().clone();
            let rp = rp_store.read(cx);

            return self
                .bot_id
                .as_ref()
                .and_then(|id| rp.remote_bot(host_id, id))
                .map(|summary| summary.provider_id.clone())
                .or_else(|| {
                    self.available_providers(cx)
                        .into_iter()
                        .next()
                        .map(|(id, _)| id)
                });
        }

        let store = self.store.read(cx);

        self.bot_id
            .as_ref()
            .and_then(|id| store.bot_summary(id))
            .map(|summary| summary.bot.provider_id.clone())
            .or_else(|| store.default_provider().map(|p| p.id.clone()))
            .or_else(|| store.providers().first().map(|p| p.id.clone()))
    }

    pub(crate) fn open_for_automation_target(
        &mut self,
        host_id: Option<DeviceId>,
        bot_id: BotId,
        automation: Option<BotAutomationRecord>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open = true;
        self.busy = false;
        self.host_id = host_id.clone();

        self.last_remote_providers = host_id
            .as_ref()
            .and_then(|hid| {
                self.store
                    .read(cx)
                    .remote_peers_store()
                    .read(cx)
                    .peer(hid)
                    .map(|p| p.providers.clone())
            })
            .unwrap_or_default();

        self.bot_id = Some(bot_id);
        dismiss_active_select(cx);

        let default_provider = self.default_provider_id(cx);

        let mut form = self
            .form
            .take()
            .unwrap_or_else(|| AutomationFormState::new(default_provider.clone(), cx));

        match automation.as_ref() {
            Some(auto) => form.load_for_edit(auto, default_provider.clone(), window, cx),
            None => form.reset_for_create(default_provider.clone(), window, cx),
        }

        // Kick off silent model discovery for any local target providers without a cached model list.
        let mut providers_to_warm: HashSet<ProviderId> = HashSet::new();

        if host_id.is_none() {
            if let Some(pid) = default_provider {
                providers_to_warm.insert(pid);
            }

            for target in &form.targets {
                if let Some(pid) = &target.provider_id {
                    providers_to_warm.insert(pid.clone());
                }
            }
        }

        let name_focus = form.name.focus_handle(cx);
        self.form = Some(form);

        for pid in providers_to_warm {
            defer_ensure_bot_provider_models_loaded(&self.store, pid, cx);
        }

        window.focus(&name_focus, cx);
        cx.notify();
    }

    fn trigger_dry_run(&mut self, cx: &mut Context<Self>) {
        let Some(bot_id) = self.bot_id.clone() else {
            return;
        };
        let Some(form) = self.form.as_ref() else {
            return;
        };

        if form.dry_running {
            return;
        }

        let Some(precheck) = form.build_precheck(cx) else {
            let msg = tr!(cx, "bot.automation_validation_script_required");
            self.overlays.toast_err(msg, None, cx);
            return;
        };

        let pipeline = if form.is_pipeline {
            let providers = self.available_providers(cx);
            form.build_pipeline(self.store.read(cx), self.host_id.as_ref(), &providers, cx)
        } else {
            None
        };

        if let Some(host_id) = self.host_id.clone() {
            let Some(manager) = self.store.read(cx).runtime().remote_peers() else {
                return;
            };

            if let Some(form) = self.form.as_mut() {
                form.dry_running = true;
            }

            cx.notify();

            let fut = call_tokio(
                cx,
                "remote dry run bot automation script failed",
                async move {
                    manager
                        .dry_run_bot_automation_script(host_id, bot_id, precheck, pipeline)
                        .await
                        .map_err(anyhow::Error::from)
                },
            );

            spawn_bot_mutation(
                &self.overlays,
                fut,
                None,
                |this, res, cx| {
                    if let Some(form) = this.form.as_mut() {
                        form.dry_running = false;

                        if let Ok(preview) = res {
                            form.dry_run_result = Some(preview);
                        }
                    }

                    cx.notify();
                },
                cx,
            );

            return;
        }

        let scheduler = self.store.read(cx).runtime().automation_scheduler();

        if let Some(form) = self.form.as_mut() {
            form.dry_running = true;
        }

        cx.notify();

        let fut = call_tokio(cx, "dry run bot automation script failed", async move {
            let scheduler = scheduler.context("Automation scheduler is still starting")?;
            Ok(scheduler
                .dry_run_precheck(bot_id, precheck, pipeline)
                .await?)
        });

        spawn_bot_mutation(
            &self.overlays,
            fut,
            None,
            |this, res, cx| {
                if let Some(form) = this.form.as_mut() {
                    form.dry_running = false;

                    if let Ok(preview) = res {
                        form.dry_run_result = Some(preview);
                    }
                }

                cx.notify();
            },
            cx,
        );
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }

        let Some(bot_id) = self.bot_id.clone() else {
            return;
        };
        let Some(form) = self.form.as_ref() else {
            return;
        };

        let name = form.name.read(cx).text().trim().to_string();

        if name.is_empty() {
            let msg = tr!(cx, "bot.automation_validation_name_required");
            self.overlays.toast_err(msg, None, cx);
            return;
        }

        let Some(schedule) = form.build_schedule(cx) else {
            let msg = tr!(cx, "bot.automation_invalid_schedule");
            self.overlays.toast_err(msg, None, cx);
            return;
        };

        let precheck = form.build_precheck(cx);

        let pipeline = if form.is_pipeline {
            let providers = self.available_providers(cx);

            let Some(built) =
                form.build_pipeline(self.store.read(cx), self.host_id.as_ref(), &providers, cx)
            else {
                let msg = tr!(cx, "bot.automation_validation_targets_required");
                self.overlays.toast_err(msg, None, cx);
                return;
            };

            Some(built)
        } else {
            None
        };

        let prompt = form.prompt.read(cx).text().trim().to_string();

        if pipeline.is_none() && prompt.is_empty() {
            let msg = tr!(cx, "bot.automation_validation_prompt_required");
            self.overlays.toast_err(msg, None, cx);
            return;
        }

        let target_mode = if form.use_home_chat || pipeline.is_some() {
            BotAutomationTargetMode::HomeChat
        } else {
            BotAutomationTargetMode::NewChat
        };

        let editing_id = form.editing_automation_id.clone();

        if let Some(host_id) = self.host_id.clone() {
            let Some(manager) = self.store.read(cx).runtime().remote_peers() else {
                return;
            };

            self.busy = true;
            dismiss_active_select(cx);
            cx.notify();

            let is_edit = editing_id.is_some();
            let enabled = (!is_edit).then_some(true);
            let clear_precheck = is_edit && precheck.is_none();
            let clear_pipeline = is_edit && pipeline.is_none();

            let params = RemoteBotAutomationUpsertParams {
                automation_id: editing_id,
                bot_id,
                name,
                prompt,
                schedule,
                timezone: None,
                target_mode: Some(target_mode),
                precheck,
                pipeline,
                clear_precheck,
                clear_pipeline,
                enabled,
                missed_run_grace_ms: None,
            };

            let fut = call_tokio(cx, "remote upsert bot automation failed", async move {
                manager
                    .upsert_bot_automation(host_id, params)
                    .await
                    .map_err(anyhow::Error::from)
            });

            let toast = if is_edit {
                tr!(cx, "bot.automation_updated_toast")
            } else {
                tr!(cx, "bot.automation_created_toast")
            };

            spawn_bot_mutation(
                &self.overlays,
                fut,
                Some(toast),
                |this, res, cx| {
                    this.busy = false;

                    if bump_remote_bot_detail_if_ok(&this.store, res, cx) {
                        AsyncWeakEntity::new(this.overlays.downgrade())
                            .defer_update(cx, |overlays, cx| overlays.dismiss_dialogs(cx));
                    }

                    cx.notify();
                },
                cx,
            );

            return;
        }

        let runtime = self.store.read(cx).runtime().clone();

        self.busy = true;
        dismiss_active_select(cx);
        cx.notify();

        if let Some(automation_id) = editing_id {
            let request = UpdateBotAutomationRequest {
                automation_id,
                name: Some(name),
                prompt: Some(prompt),
                schedule: Some(schedule),
                timezone: FieldUpdate::Unchanged,
                target_mode: Some(target_mode),
                precheck: FieldUpdate::from_option(precheck),
                pipeline: FieldUpdate::from_option(pipeline),
                enabled: None,
                missed_run_grace_ms: None,
            };

            let fut = runtime.call_bot_service(cx, move |svc| async move {
                svc.update_automation(request).await
            });

            spawn_bot_mutation(
                &self.overlays,
                fut,
                Some(tr!(cx, "bot.automation_updated_toast")),
                |this, res, cx| {
                    this.busy = false;

                    if res.is_ok() {
                        AsyncWeakEntity::new(this.overlays.downgrade())
                            .defer_update(cx, |overlays, cx| overlays.dismiss_dialogs(cx));
                    }

                    cx.notify();
                },
                cx,
            );
        } else {
            let request = CreateBotAutomationRequest {
                bot_id,
                name,
                prompt,
                schedule,
                timezone: None,
                target_mode,
                precheck,
                pipeline,
                enabled: true,
                missed_run_grace_ms: None,
            };

            let fut = runtime.call_bot_service(cx, move |svc| async move {
                svc.create_automation(request).await
            });

            spawn_bot_mutation(
                &self.overlays,
                fut,
                Some(tr!(cx, "bot.automation_created_toast")),
                |this, res, cx| {
                    this.busy = false;

                    if res.is_ok() {
                        AsyncWeakEntity::new(this.overlays.downgrade())
                            .defer_update(cx, |overlays, cx| overlays.dismiss_dialogs(cx));
                    }

                    cx.notify();
                },
                cx,
            );
        }
    }

    fn render_form_body(&self, form: &mut AutomationFormState, cx: &mut Context<Self>) -> Div {
        let fg_secondary = cx.theme().fg_secondary;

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
                        11.5,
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
                        .priority(OVERLAY_PRIORITY_DIALOG_SELECT)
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
                h_stack(8.0)
                    .child(bot_labeled_field(
                        tr!(cx, "bot.automation_script_cwd_label"),
                        form.script_cwd.clone(),
                        true,
                    ))
                    .child(div().w(px(96.0)).child(bot_labeled_field(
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

        let mut body = v_stack(10.0)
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
                        12.0,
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
                        .priority(OVERLAY_PRIORITY_DIALOG_SELECT)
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
            let providers = self.available_providers(cx);
            body = body.child(self.render_pipeline_section(form, &providers, cx));
        } else {
            let target_label = if form.use_home_chat {
                tr!(cx, "bot.automation_target_home_chat")
            } else {
                tr!(cx, "bot.automation_target_new_chat")
            };

            body = body.child(form.prompt.clone()).child(
                h_stack(6.0)
                    .child(
                        ToggleSwitch::new("bot-auto-target-home-toggle", form.use_home_chat)
                            .on_toggle(cx.listener(|this, &checked, _window, cx| {
                                if let Some(form) = this.form.as_mut()
                                    && form.use_home_chat != checked
                                {
                                    form.use_home_chat = checked;
                                    cx.notify();
                                }
                            })),
                    )
                    .child(text_el(12.0, fg_secondary, target_label)),
            );
        }

        body
    }

    fn render_pipeline_section(
        &self,
        form: &mut AutomationFormState,
        providers: &[(ProviderId, String)],
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = cx.theme();

        let mut section = bot_card_section(tr!(cx, "bot.automation_pipeline_section"), cx)
            .child(bot_labeled_field(
                tr!(cx, "bot.automation_pipeline_cwd_label"),
                form.pipeline_cwd.clone(),
                false,
            ))
            .child(
                h_stack(8.0)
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

        for (idx, draft) in form.targets.iter_mut().enumerate() {
            let selected_provider_idx = draft
                .provider_id
                .as_ref()
                .and_then(|pid| providers.iter().position(|(id, _)| id == pid))
                .unwrap_or(0);

            let effective_provider_id = draft
                .provider_id
                .clone()
                .or_else(|| providers.first().map(|(id, _)| id.clone()));

            let resolved = draft.model_options_cache.get_or_resolve_for_target(
                self.store.read(cx),
                self.host_id.as_ref(),
                effective_provider_id.as_ref(),
                draft.model_override.as_deref(),
                draft.thought_level_override.as_deref(),
                cx,
            );

            let this_provider = cx.entity().clone();
            let this_model = cx.entity().clone();
            let this_thought = cx.entity().clone();
            let providers_for_cb = Rc::clone(&provider_ids);
            let store_for_provider = self.store.clone();
            let provider_for_model_cb = effective_provider_id.clone();

            let model_select = render_bot_model_select(
                SharedString::from(format!("bot-auto-target-model-{idx}")),
                resolved,
                draft.model_override.as_deref(),
                true,
                Some(px(180.0)),
                cx,
                move |next_model, _window, cx| {
                    let pid = provider_for_model_cb.clone();

                    this_model.update(cx, |this, cx| {
                        let next_thought = this.form.as_ref().and_then(|form| {
                            form.targets.get(idx).and_then(|t| {
                                reconcile_thought_override_for_target(
                                    this.store.read(cx),
                                    this.host_id.as_ref(),
                                    pid.as_ref(),
                                    next_model.as_deref(),
                                    t.thought_level_override.as_deref(),
                                    cx,
                                )
                            })
                        });

                        if let Some(form) = this.form.as_mut()
                            && let Some(target) = form.targets.get_mut(idx)
                            && (target.model_override != next_model
                                || target.thought_level_override != next_thought)
                        {
                            target.model_override = next_model;
                            target.thought_level_override = next_thought;
                            cx.notify();
                        }
                    });
                },
            );

            let thought_select = render_bot_thought_select(
                SharedString::from(format!("bot-auto-target-thought-{idx}")),
                resolved,
                draft.thought_level_override.as_deref(),
                true,
                Some(px(120.0)),
                cx,
                move |next_thought, _window, cx| {
                    this_thought.update(cx, |this, cx| {
                        if let Some(form) = this.form.as_mut()
                            && let Some(target) = form.targets.get_mut(idx)
                            && target.thought_level_override != next_thought
                        {
                            target.thought_level_override = next_thought;
                            cx.notify();
                        }
                    });
                },
            );

            let mut model_row = h_stack(8.0).items_end().child(
                div().flex_min_w_0().child(
                    FormField::new(tr!(cx, "bot.automation_target_model_label"), model_select)
                        .compact(),
                ),
            );

            if let Some(thought_el) = thought_select {
                model_row = model_row.child(
                    div().w(px(150.0)).child(
                        FormField::new(tr!(cx, "bot.automation_target_thought_label"), thought_el)
                            .compact(),
                    ),
                );
            }

            model_row = model_row.child(div().w(px(120.0)).child(bot_labeled_field(
                tr!(cx, "bot.automation_target_permission_label"),
                draft.permission_input.clone(),
                false,
            )));

            let target_card = v_stack(8.0)
                .p(px(10.0))
                .surface(8.0, theme.border_subtle, theme.bg_control)
                .child(
                    h_between_gap(8.0)
                        .child(
                            h_stack(8.0)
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
                                11.5,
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
                                .priority(OVERLAY_PRIORITY_DIALOG_SELECT)
                                .on_select(
                                    move |&sel_idx, _window, cx| {
                                        if let Some(next_id) =
                                            providers_for_cb.get(sel_idx).cloned()
                                        {
                                            let mut changed = false;

                                            this_provider.update(cx, |this, cx| {
                                                if let Some(form) = this.form.as_mut()
                                                    && let Some(target) = form.targets.get_mut(idx)
                                                    && target.provider_id.as_ref() != Some(&next_id)
                                                {
                                                    target.provider_id = Some(next_id.clone());
                                                    target.model_override = None;
                                                    target.thought_level_override = None;
                                                    changed = true;
                                                    cx.notify();
                                                }
                                            });

                                            if changed {
                                                ensure_bot_provider_models_loaded(
                                                    &store_for_provider,
                                                    &next_id,
                                                    cx,
                                                );
                                            }
                                        }
                                    },
                                ),
                            ),
                    )
                })
                .child(model_row)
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
                        let draft =
                            PipelineTargetDraft::new_blank(ordinal, default_provider.clone(), cx);

                        if let Some(form) = this.form.as_mut() {
                            form.targets.push(draft);
                            cx.notify();
                        }

                        if let Some(pid) = default_provider {
                            defer_ensure_bot_provider_models_loaded(&this.store, pid, cx);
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
                        11.5,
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
                        .priority(OVERLAY_PRIORITY_DIALOG_SELECT)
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
                        11.5,
                        theme.fg_secondary,
                        tr!(cx, "bot.automation_alert_script_error"),
                    )),
            );

        v_stack(8.0).child(section).child(summary_section)
    }
}

impl Render for BotAutomationFormDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_editing = self
            .form
            .as_ref()
            .is_some_and(|form| form.editing_automation_id.is_some());
        let overlays_close = self.overlays.clone();
        let overlays_cancel = self.overlays.clone();
        let this_submit = cx.entity().clone();

        let title = if is_editing {
            tr!(cx, "bot.automation_dialog_edit_title")
        } else {
            tr!(cx, "bot.automation_dialog_create_title")
        };

        let subtitle = tr!(cx, "bot.automation_dialog_subtitle");

        let confirm_label = if is_editing {
            tr!(cx, "bot.automation_save_btn")
        } else {
            tr!(cx, "bot.automation_create_btn")
        };

        let body = match self.form.take() {
            Some(mut form) => {
                let rendered = self.render_form_body(&mut form, cx);
                self.form = Some(form);
                rendered
            }
            None => div(),
        };

        ModalDialog::new("bot-automation-form-modal")
            .open(self.open)
            .width(px(680.0))
            .title(title)
            .subtitle(subtitle)
            .scrollable_body()
            .body(body)
            .footer(ModalFooter::new(
                Button::new("bot-auto-form-cancel", tr!(cx, "common.cancel"))
                    .secondary()
                    .disabled(self.busy)
                    .on_click(move |_ev, _window, cx| {
                        overlays_cancel.update(cx, |overlays, cx| {
                            overlays.dismiss_dialogs(cx);
                        });
                    }),
                Button::new("bot-auto-form-submit", confirm_label)
                    .primary()
                    .icon(IconName::Clock)
                    .disabled(self.busy)
                    .on_click(move |_ev, _window, cx| {
                        this_submit.update(cx, |this, cx| {
                            this.submit(cx);
                        });
                    }),
            ))
            .on_escape(|_window, cx| dismiss_active_select(cx))
            .on_close(move |_window, cx| {
                overlays_close.update(cx, |overlays, cx| {
                    overlays.dismiss_dialogs(cx);
                });
            })
    }
}

fn render_dry_run_preview(
    preview: &ScriptDryRunResult,
    cx: &mut Context<BotAutomationFormDialog>,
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
