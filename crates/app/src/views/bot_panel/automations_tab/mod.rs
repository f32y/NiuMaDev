//! Automations sub-tab view for `BotPanelView`: schedule & Fan-out pipeline CRUD,
//! inline Dry-run script preview, pause/resume switches, manual `Run Now`, active run
//! cancellation, and expandable execution history with script logs and worker chat links.

mod form;
mod run_row;

use std::collections::HashMap;
use std::rc::Rc;

use anyhow::Context as _;
use gpui::prelude::FluentBuilder;
use gpui::{
    App, Context, Div, Entity, FontWeight, InteractiveElement, IntoElement, ParentElement, Render,
    SharedString, StatefulInteractiveElement, Styled, Subscription, Window, px,
};
use nmd_base::FieldPatch;
use nmd_base::id::{BotAutomationId, BotAutomationRunId, BotId, ProviderId};
use nmd_bot::{CreateBotAutomationRequest, UpdateBotAutomationRequest, describe_schedule};
use nmd_chat_ui::format_exact_timestamp;
use nmd_i18n::tr;
use nmd_protocol::bot::{
    BotAutomationRecord, BotAutomationRunRecord, BotAutomationTargetMode, BotScriptMode,
};
use nmd_ui::{
    ActiveTheme, AnimatedDisclosureSet, Badge, CollapsibleReveal, Icon, IconButton, IconName,
    StyledExt, ToggleSwitch, UiSize, UiTone, h_between_gap, h_flex, h_stack, h_wrap,
    render_rotating_chevron, text_el, tooltip_text, v_stack,
};

use self::form::{AutomationFormState, render_automation_form};
use self::run_row::render_run_row;
use crate::app_runtime::{call_tokio, now_ms};
use crate::app_state::{AppState, BotAutomationsStore};
use crate::views::ShellOverlayState;
use crate::views::bot_panel::{
    bot_card, bot_card_section, bot_empty_state, bot_new_toggle_button, observe_active_bot_store,
    selectable_bot_providers, spawn_bot_mutation,
};
use crate::views::shell_overlays::OverlayToastExt;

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

pub(crate) struct BotAutomationsTab {
    bot_id: BotId,
    store: Entity<AppState>,
    bot_automations_store: Entity<BotAutomationsStore>,
    overlays: Entity<ShellOverlayState>,
    active: bool,
    last_automations_revision: u64,
    cached_automations_key: u64,
    cached_automations: Rc<[BotAutomationRecord]>,
    cached_runs_by_auto: HashMap<BotAutomationId, Rc<[BotAutomationRunRecord]>>,
    disclosures: AnimatedDisclosureSet,
    show_form: bool,
    form: Option<AutomationFormState>,
    busy: bool,
    _subscriptions: Vec<Subscription>,
}

impl BotAutomationsTab {
    pub(crate) fn new(
        bot_id: BotId,
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        active: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        let bot_automations_store = store.read(cx).bot_automations_store().clone();
        let last_automations_revision = bot_automations_store.read(cx).revision();

        let subscriptions = observe_active_bot_store(
            &bot_automations_store,
            |this: &Self| this.active,
            Self::sync_from_store,
            cx,
        );

        let mut tab = Self {
            bot_id,
            store,
            bot_automations_store,
            overlays,
            active,
            last_automations_revision,
            cached_automations_key: u64::MAX,
            cached_automations: Rc::from([]),
            cached_runs_by_auto: HashMap::new(),
            disclosures: AnimatedDisclosureSet::new(),
            show_form: false,
            form: None,
            busy: false,
            _subscriptions: subscriptions,
        };
        tab.ensure_cache(cx);

        tab
    }

    pub(crate) fn set_active(&mut self, active: bool, cx: &mut Context<Self>) {
        if self.active == active {
            return;
        }

        self.active = active;

        if active {
            self.sync_from_store(cx);
            cx.notify();
        }
    }

    fn available_providers(&self, cx: &App) -> Vec<(ProviderId, String)> {
        selectable_bot_providers(self.store.read(cx))
    }

    fn default_provider_id(&self, cx: &App) -> Option<ProviderId> {
        let store = self.store.read(cx);

        store
            .bot_summary(&self.bot_id)
            .map(|summary| summary.bot.provider_id.clone())
            .or_else(|| store.default_provider().map(|p| p.id.clone()))
            .or_else(|| store.providers().first().map(|p| p.id.clone()))
    }

    fn sync_from_store(&mut self, cx: &Context<Self>) -> bool {
        let rev = self.bot_automations_store.read(cx).revision();

        if rev == self.last_automations_revision {
            return false;
        }

        self.last_automations_revision = rev;
        self.ensure_cache(cx)
    }

    fn ensure_cache(&mut self, cx: &Context<Self>) -> bool {
        if self.cached_automations_key == self.last_automations_revision {
            return false;
        }

        self.cached_automations_key = self.last_automations_revision;
        let snapshot = self.bot_automations_store.read(cx).snapshot();

        let next_automations: Vec<BotAutomationRecord> = snapshot
            .automations
            .iter()
            .filter(|auto| auto.bot_id == self.bot_id)
            .cloned()
            .collect();

        let mut grouped_runs: HashMap<BotAutomationId, Vec<BotAutomationRunRecord>> =
            HashMap::new();

        for run in &snapshot.recent_runs {
            if run.bot_id == self.bot_id {
                grouped_runs
                    .entry(run.automation_id.clone())
                    .or_default()
                    .push(run.clone());
            }
        }

        let next_runs: HashMap<BotAutomationId, Rc<[BotAutomationRunRecord]>> = grouped_runs
            .into_iter()
            .map(|(id, runs)| (id, Rc::from(runs)))
            .collect();

        let changed = self.cached_automations.as_ref() != next_automations.as_slice()
            || self.cached_runs_by_auto != next_runs;

        if changed {
            self.cached_automations = Rc::from(next_automations);
            self.cached_runs_by_auto = next_runs;
        }

        changed
    }

    fn ensure_form(&mut self, cx: &mut Context<Self>) -> &mut AutomationFormState {
        if self.form.is_none() {
            let default_provider = self.default_provider_id(cx);
            self.form = Some(AutomationFormState::new(default_provider, cx));
        }

        self.form.as_mut().expect("form initialized")
    }

    fn open_create_form(&mut self, window: &Window, cx: &mut Context<Self>) {
        let default_provider = self.default_provider_id(cx);
        let mut form = self
            .form
            .take()
            .unwrap_or_else(|| AutomationFormState::new(default_provider.clone(), cx));
        form.reset_for_create(default_provider, window, cx);
        self.form = Some(form);
        self.show_form = true;
        cx.notify();
    }

    fn open_edit_form(
        &mut self,
        auto: &BotAutomationRecord,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let default_provider = self.default_provider_id(cx);
        let mut form = self
            .form
            .take()
            .unwrap_or_else(|| AutomationFormState::new(default_provider.clone(), cx));
        form.load_for_edit(auto, default_provider, window, cx);
        self.form = Some(form);
        self.show_form = true;
        cx.notify();
    }

    fn render_automation_card(&self, auto: &BotAutomationRecord, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme();
        let current_ms = now_ms();
        let expand_key = automation_expand_key(&auto.id);
        let is_open = self.disclosures.is_open(&expand_key);
        let is_mounted = self.disclosures.is_mounted(&expand_key);
        let initial_open = self.disclosures.initial_open(&expand_key);
        let expand_key_click = expand_key;
        let auto_id_toggle = auto.id.clone();
        let auto_id_run = auto.id.clone();
        let auto_id_delete = auto.id.clone();
        let auto_for_edit = auto.clone();
        let schedule_desc = describe_schedule(&auto.schedule);

        let next_label = auto
            .next_run_at_ms
            .and_then(|ts| format_exact_timestamp(ts, current_ms))
            .map(|time| tr!(cx, "bot.automation_next_run", time = time));

        let last_label = auto
            .last_run_at_ms
            .and_then(|ts| format_exact_timestamp(ts, current_ms))
            .map(|time| tr!(cx, "bot.automation_last_run", time = time));

        let pipeline_targets_line = auto.pipeline.as_ref().map(|pipe| {
            let names: Vec<&str> = pipe.targets.iter().map(|t| t.name.as_str()).collect();
            let mut summary = names.join(" / ");

            if let Some(cwd) = pipe.cwd.as_deref() {
                summary.push_str(&format!(" ({cwd})"));
            }

            SharedString::from(summary)
        });

        let script_badge_label = auto.precheck.as_ref().map(|pre| match pre.mode {
            BotScriptMode::JsonFanOut => tr!(cx, "bot.automation_json_script_badge"),
            BotScriptMode::ExitCode => tr!(cx, "bot.automation_precheck_badge"),
        });

        let mut card = bot_card(6.0, cx)
            .child(
                h_between_gap(6.0)
                    .child(
                        h_stack(6.0)
                            .id(SharedString::from(format!(
                                "bot-auto-expand-{}",
                                auto.id.as_str()
                            )))
                            .flex_min_w_0()
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _ev, _window, cx| {
                                this.disclosures.toggle(
                                    expand_key_click.clone(),
                                    |this: &mut Self| &mut this.disclosures,
                                    |_this, _key, cx| cx.notify(),
                                    cx,
                                );

                                cx.notify();
                            }))
                            .child(render_rotating_chevron(
                                SharedString::from(format!(
                                    "bot-auto-chevron-{}",
                                    auto.id.as_str()
                                )),
                                is_open,
                                px(12.0),
                                theme.fg_muted,
                            ))
                            .child(
                                Icon::new(if auto.pipeline.is_some() {
                                    IconName::Layers
                                } else {
                                    IconName::Clock
                                })
                                .size(px(13.0))
                                .color(if auto.enabled {
                                    theme.accent
                                } else {
                                    theme.fg_muted
                                }),
                            )
                            .child(
                                text_el(
                                    12.5,
                                    theme.fg_primary,
                                    SharedString::from(auto.name.clone()),
                                )
                                .ellipsis()
                                .font_weight(FontWeight::MEDIUM),
                            )
                            .when_some(auto.pipeline.as_ref(), |el, pipe| {
                                el.child(
                                    Badge::new(tr!(
                                        cx,
                                        "bot.automation_pipeline_badge",
                                        count = pipe.targets.len()
                                    ))
                                    .tone(UiTone::Accent),
                                )
                            })
                            .when_some(script_badge_label, |el, label| {
                                el.child(Badge::new(label).tone(UiTone::Neutral))
                            }),
                    )
                    .child(
                        h_stack(4.0)
                            .flex_shrink_0()
                            .child(
                                IconButton::new(
                                    SharedString::from(format!(
                                        "bot-auto-run-now-{}",
                                        auto.id.as_str()
                                    )),
                                    IconName::Play,
                                )
                                .size(UiSize::Xs)
                                .ghost()
                                .tooltip(tooltip_text(tr!(cx, "bot.automation_run_now")))
                                .on_click(cx.listener(
                                    move |this, _ev, _window, cx| {
                                        this.run_automation_now(auto_id_run.clone(), cx);
                                    },
                                )),
                            )
                            .child(
                                IconButton::new(
                                    SharedString::from(format!(
                                        "bot-auto-edit-{}",
                                        auto.id.as_str()
                                    )),
                                    IconName::Pencil,
                                )
                                .size(UiSize::Xs)
                                .ghost()
                                .tooltip(tooltip_text(tr!(cx, "bot.automation_edit")))
                                .on_click(cx.listener(
                                    move |this, _ev, window, cx| {
                                        this.open_edit_form(&auto_for_edit, window, cx);
                                    },
                                )),
                            )
                            .child(
                                ToggleSwitch::new(
                                    SharedString::from(format!(
                                        "bot-auto-enabled-{}",
                                        auto.id.as_str()
                                    )),
                                    auto.enabled,
                                )
                                .on_toggle(cx.listener(
                                    move |this, &enabled, _window, cx| {
                                        this.set_automation_enabled(
                                            auto_id_toggle.clone(),
                                            enabled,
                                            cx,
                                        );
                                    },
                                )),
                            )
                            .child(
                                IconButton::new(
                                    SharedString::from(format!(
                                        "bot-auto-delete-{}",
                                        auto.id.as_str()
                                    )),
                                    IconName::Trash,
                                )
                                .size(UiSize::Xs)
                                .ghost()
                                .tooltip(tooltip_text(tr!(cx, "common.delete")))
                                .on_click(cx.listener(
                                    move |this, _ev, _window, cx| {
                                        this.delete_automation(auto_id_delete.clone(), cx);
                                    },
                                )),
                            ),
                    ),
            )
            .child(
                h_wrap(8.0)
                    .text_size(px(11.0))
                    .text_color(theme.fg_muted)
                    .child(SharedString::from(schedule_desc))
                    .when_some(next_label, |el, label| el.child(label))
                    .when_some(last_label, |el, label| el.child(label)),
            )
            .when(!auto.prompt.trim().is_empty(), |el| {
                el.child(
                    text_el(
                        11.5,
                        theme.fg_secondary,
                        SharedString::from(auto.prompt.clone()),
                    )
                    .line_height(px(16.0)),
                )
            })
            .when_some(pipeline_targets_line, |el, line| {
                el.child(text_el(11.0, theme.fg_secondary, line))
            });

        if is_mounted {
            let runs = self.cached_runs_by_auto.get(&auto.id).cloned();
            let mut run_section = bot_card_section(tr!(cx, "bot.automation_runs_title"), cx);

            let run_slice = runs.as_deref().unwrap_or(&[]);

            if run_slice.is_empty() {
                run_section = run_section.child(text_el(
                    11.0,
                    theme.fg_muted,
                    tr!(cx, "bot.automation_runs_empty"),
                ));
            } else {
                for run in run_slice.iter().take(10) {
                    run_section = run_section.child(render_run_row(self, run, current_ms, cx));
                }
            }

            card = card.child(
                CollapsibleReveal::new(
                    SharedString::from(format!("bot-auto-reveal-{}", auto.id.as_str())),
                    is_open,
                    run_section,
                )
                .initial_open(initial_open),
            );
        }

        card
    }

    fn trigger_dry_run(&mut self, cx: &mut Context<Self>) {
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
            form.build_pipeline(&providers, cx)
        } else {
            None
        };

        let bot_id = self.bot_id.clone();
        let scheduler = self.store.read(cx).runtime().automation_scheduler();

        self.ensure_form(cx).dry_running = true;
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

    fn submit_form(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }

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

            let Some(built) = form.build_pipeline(&providers, cx) else {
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

        let runtime = self.store.read(cx).runtime().clone();
        let editing_id = form.editing_automation_id.clone();

        self.busy = true;
        cx.notify();

        if let Some(automation_id) = editing_id {
            let request = UpdateBotAutomationRequest {
                automation_id,
                name: Some(name),
                prompt: Some(prompt),
                schedule: Some(schedule),
                timezone: FieldPatch::Unchanged,
                target_mode: Some(target_mode),
                precheck: FieldPatch::from_option(precheck),
                pipeline: FieldPatch::from_option(pipeline),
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
                        this.show_form = false;
                        this.form = None;
                    }

                    cx.notify();
                },
                cx,
            );
        } else {
            let request = CreateBotAutomationRequest {
                bot_id: self.bot_id.clone(),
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
                        this.show_form = false;
                        this.form = None;
                    }

                    cx.notify();
                },
                cx,
            );
        }
    }

    fn set_automation_enabled(
        &self,
        automation_id: BotAutomationId,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        let runtime = self.store.read(cx).runtime().clone();

        let request = UpdateBotAutomationRequest {
            automation_id,
            name: None,
            prompt: None,
            schedule: None,
            timezone: FieldPatch::Unchanged,
            target_mode: None,
            precheck: FieldPatch::Unchanged,
            pipeline: FieldPatch::Unchanged,
            enabled: Some(enabled),
            missed_run_grace_ms: None,
        };

        let fut = runtime.call_bot_service(cx, move |svc| async move {
            svc.update_automation(request).await
        });

        spawn_bot_mutation(&self.overlays, fut, None, |_this, _res, _cx| {}, cx);
    }

    fn run_automation_now(&self, automation_id: BotAutomationId, cx: &mut Context<Self>) {
        let scheduler = self.store.read(cx).runtime().automation_scheduler();

        let fut = call_tokio(cx, "run bot automation now task failed", async move {
            let scheduler = scheduler.context("Automation scheduler is still starting")?;
            Ok(scheduler.run_now(automation_id).await?)
        });

        spawn_bot_mutation(
            &self.overlays,
            fut,
            Some(tr!(cx, "bot.automation_run_started_toast")),
            |_this, _res, _cx| {},
            cx,
        );
    }

    fn cancel_automation_run(&self, run_id: BotAutomationRunId, cx: &mut Context<Self>) {
        let scheduler = self.store.read(cx).runtime().automation_scheduler();

        let fut = call_tokio(cx, "cancel bot automation run task failed", async move {
            let scheduler = scheduler.context("Automation scheduler is still starting")?;
            Ok(scheduler.cancel_run(run_id).await?)
        });

        spawn_bot_mutation(
            &self.overlays,
            fut,
            Some(tr!(cx, "bot.automation_cancel_requested_toast")),
            |_this, _res, _cx| {},
            cx,
        );
    }

    fn delete_automation(&self, automation_id: BotAutomationId, cx: &mut Context<Self>) {
        let runtime = self.store.read(cx).runtime().clone();

        let fut = runtime.call_bot_service(cx, move |svc| async move {
            svc.delete_automation(automation_id).await
        });

        spawn_bot_mutation(
            &self.overlays,
            fut,
            Some(tr!(cx, "bot.automation_deleted_toast")),
            |_this, _res, _cx| {},
            cx,
        );
    }
}

impl Render for BotAutomationsTab {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_cache(cx);

        let mut container = v_stack(12.0).w_full();

        container = container.child(
            h_flex().justify_end().child(
                bot_new_toggle_button(
                    "bot-auto-toggle-new",
                    tr!(cx, "bot.automation_new"),
                    self.show_form,
                )
                .on_click(cx.listener(|this, _ev, window, cx| {
                    if this.show_form {
                        this.show_form = false;

                        if let Some(form) = this.form.as_mut() {
                            form.editing_automation_id = None;
                            form.dry_run_result = None;
                        }

                        cx.notify();
                    } else {
                        this.open_create_form(window, cx);
                    }
                })),
            ),
        );

        if self.show_form
            && let Some(form) = self.form.as_ref()
        {
            container = container.child(render_automation_form(self, form, cx));
        }

        let automations = Rc::clone(&self.cached_automations);

        if automations.is_empty() {
            container = container.child(bot_empty_state(
                IconName::Clock,
                tr!(cx, "bot.automations_empty"),
            ));
        } else {
            let mut list = v_stack(8.0).w_full();

            for auto in automations.iter() {
                list = list.child(self.render_automation_card(auto, cx));
            }

            container = container.child(list);
        }

        container
    }
}

fn automation_expand_key(automation_id: &BotAutomationId) -> SharedString {
    SharedString::from(format!("auto:{}", automation_id.as_str()))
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
