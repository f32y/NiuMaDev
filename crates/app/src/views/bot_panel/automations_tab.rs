//! Automations sub-tab view for `BotPanelView`: schedule CRUD, pause/resume switches,
//! manual `Run Now`, and expandable execution history with precheck and chat links.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use gpui::prelude::FluentBuilder;
use gpui::{
    App, AppContext, Context, Div, Entity, FontWeight, InteractiveElement, IntoElement,
    ParentElement, Render, SharedString, StatefulInteractiveElement, Styled, Subscription, Window,
    div, px,
};
use nmd_base::FieldPatch;
use nmd_base::id::{BotAutomationId, BotId};
use nmd_bot::{
    CreateBotAutomationRequest, UpdateBotAutomationRequest, describe_schedule, validate_schedule,
};
use nmd_chat_ui::format_exact_timestamp;
use nmd_i18n::{UiLocale, tr};
use nmd_protocol::bot::{
    BotAutomationPrecheck, BotAutomationRecord, BotAutomationRunRecord, BotAutomationRunStatus,
    BotAutomationSchedule, BotAutomationTargetMode, DEFAULT_BOT_PRECHECK_TIMEOUT_SECS,
};
use nmd_ui::{
    ActiveTheme, Badge, Button, Disableable, EmptyState, Icon, IconButton, IconName, Select,
    SelectAlign, SelectOption, TextAreaView, TextInputView, Theme, ToggleSwitch, UiSize, UiTone,
    tooltip_text,
};

use super::spawn_bot_mutation;
use crate::app_runtime::now_ms;
use crate::app_state::{AppState, BotAutomationsStore};
use crate::views::ShellOverlayState;
use crate::views::settings_helpers::OverlayToastExt;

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

pub(super) struct BotAutomationsTab {
    bot_id: BotId,
    store: Entity<AppState>,
    bot_automations_store: Entity<BotAutomationsStore>,
    overlays: Entity<ShellOverlayState>,
    active: bool,
    last_automations_revision: u64,
    cached_automations_key: u64,
    cached_automations: Rc<[BotAutomationRecord]>,
    cached_runs_by_auto: HashMap<BotAutomationId, Rc<[BotAutomationRunRecord]>>,
    expanded_keys: HashSet<SharedString>,
    show_new_automation_form: bool,
    new_auto_name: Entity<TextInputView>,
    new_auto_prompt: Entity<TextAreaView>,
    new_auto_preset: AutomationPresetChoice,
    new_auto_hour: Entity<TextInputView>,
    new_auto_minute: Entity<TextInputView>,
    new_auto_weekday: Entity<TextInputView>,
    new_auto_cron: Entity<TextInputView>,
    new_auto_once_mins: Entity<TextInputView>,
    new_auto_precheck: Entity<TextInputView>,
    new_auto_use_home_chat: bool,
    busy: bool,
    _subscriptions: Vec<Subscription>,
}

impl BotAutomationsTab {
    pub(super) fn new(
        bot_id: BotId,
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        active: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        let bot_automations_store = store.read(cx).bot_automations_store().clone();
        let last_automations_revision = bot_automations_store.read(cx).revision();

        let new_auto_name = cx.new(|cx| {
            TextInputView::new(cx).placeholder(tr!(cx, "bot.automation_name_placeholder"))
        });

        let new_auto_prompt = cx.new(|cx| {
            TextAreaView::new(cx)
                .placeholder(tr!(cx, "bot.automation_prompt_placeholder"))
                .min_lines(2)
                .max_lines(5)
        });

        let new_auto_hour = cx.new(|cx| TextInputView::new(cx).placeholder("9"));
        let new_auto_minute = cx.new(|cx| TextInputView::new(cx).placeholder("0"));
        let new_auto_weekday = cx.new(|cx| TextInputView::new(cx).placeholder("1"));
        let new_auto_cron = cx.new(|cx| {
            TextInputView::new(cx).placeholder(tr!(cx, "bot.automation_cron_placeholder"))
        });
        let new_auto_once_mins = cx.new(|cx| TextInputView::new(cx).placeholder("30"));
        let new_auto_precheck = cx.new(|cx| {
            TextInputView::new(cx).placeholder(tr!(cx, "bot.automation_precheck_placeholder"))
        });

        let automations_sub = cx.observe(&bot_automations_store, |this, _autos, cx| {
            if !this.active {
                return;
            }
            if this.sync_from_store(cx) {
                cx.notify();
            }
        });

        let theme_sub = cx.observe_global::<Theme>(|this, cx| {
            if this.active {
                cx.notify();
            }
        });

        let locale_sub = cx.observe_global::<UiLocale>(|this, cx| {
            if this.active {
                cx.notify();
            }
        });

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
            expanded_keys: HashSet::new(),
            show_new_automation_form: false,
            new_auto_name,
            new_auto_prompt,
            new_auto_preset: AutomationPresetChoice::Daily,
            new_auto_hour,
            new_auto_minute,
            new_auto_weekday,
            new_auto_cron,
            new_auto_once_mins,
            new_auto_precheck,
            new_auto_use_home_chat: false,
            busy: false,
            _subscriptions: vec![automations_sub, theme_sub, locale_sub],
        };
        tab.ensure_cache(cx);

        tab
    }

    pub(super) fn set_active(&mut self, active: bool, cx: &mut Context<Self>) {
        if self.active == active {
            return;
        }

        self.active = active;

        if active {
            self.sync_from_store(cx);
            cx.notify();
        }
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

    fn render_new_automation_form(&self, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme();
        let this_select = cx.entity().clone();
        let preset_options: Vec<SelectOption> = AutomationPresetChoice::ALL
            .iter()
            .map(|preset| SelectOption::new(preset_label(*preset, cx)))
            .collect();

        let mut form = div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .p(px(10.0))
            .rounded(px(8.0))
            .bg(theme.bg_panel)
            .border_1()
            .border_color(theme.border_subtle)
            .child(self.new_auto_name.clone())
            .child(self.new_auto_prompt.clone())
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(theme.fg_secondary)
                            .child(tr!(cx, "bot.automation_schedule_label")),
                    )
                    .child(
                        Select::auto(
                            "bot-auto-preset-select",
                            preset_options,
                            self.new_auto_preset.index(),
                        )
                        .compact(true)
                        .align(SelectAlign::Right)
                        .on_select(move |&idx, _window, cx| {
                            this_select.update(cx, |this, cx| {
                                let next = AutomationPresetChoice::from_index(idx);
                                if this.new_auto_preset != next {
                                    this.new_auto_preset = next;
                                    cx.notify();
                                }
                            });
                        }),
                    ),
            );

        let schedule_inputs = match self.new_auto_preset {
            AutomationPresetChoice::Hourly => div()
                .flex()
                .flex_col()
                .gap(px(3.0))
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(theme.fg_muted)
                        .child(tr!(cx, "bot.automation_minute_label")),
                )
                .child(self.new_auto_minute.clone()),
            AutomationPresetChoice::Daily | AutomationPresetChoice::Weekdays => div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .gap(px(3.0))
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(theme.fg_muted)
                                .child(tr!(cx, "bot.automation_hour_label")),
                        )
                        .child(self.new_auto_hour.clone()),
                )
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .gap(px(3.0))
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(theme.fg_muted)
                                .child(tr!(cx, "bot.automation_minute_label")),
                        )
                        .child(self.new_auto_minute.clone()),
                ),
            AutomationPresetChoice::Weekly => div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .gap(px(3.0))
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(theme.fg_muted)
                                .child(tr!(cx, "bot.automation_weekday_label")),
                        )
                        .child(self.new_auto_weekday.clone()),
                )
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .gap(px(3.0))
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(theme.fg_muted)
                                .child(tr!(cx, "bot.automation_hour_label")),
                        )
                        .child(self.new_auto_hour.clone()),
                )
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .gap(px(3.0))
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(theme.fg_muted)
                                .child(tr!(cx, "bot.automation_minute_label")),
                        )
                        .child(self.new_auto_minute.clone()),
                ),
            AutomationPresetChoice::Cron => div().child(self.new_auto_cron.clone()),
            AutomationPresetChoice::Once => div()
                .flex()
                .flex_col()
                .gap(px(3.0))
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(theme.fg_muted)
                        .child(tr!(cx, "bot.automation_once_minutes_label")),
                )
                .child(self.new_auto_once_mins.clone()),
        };

        let target_label = if self.new_auto_use_home_chat {
            tr!(cx, "bot.automation_target_home_chat")
        } else {
            tr!(cx, "bot.automation_target_new_chat")
        };

        form = form
            .child(schedule_inputs)
            .child(self.new_auto_precheck.clone())
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                ToggleSwitch::new(
                                    "bot-auto-target-home-toggle",
                                    self.new_auto_use_home_chat,
                                )
                                .on_toggle(cx.listener(
                                    |this, &checked, _window, cx| {
                                        if this.new_auto_use_home_chat != checked {
                                            this.new_auto_use_home_chat = checked;
                                            cx.notify();
                                        }
                                    },
                                )),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(theme.fg_secondary)
                                    .child(target_label),
                            ),
                    )
                    .child(
                        Button::new(
                            "bot-auto-create-submit",
                            tr!(cx, "bot.automation_create_btn"),
                        )
                        .size(UiSize::Sm)
                        .primary()
                        .disabled(self.busy)
                        .on_click(cx.listener(|this, _ev, window, cx| {
                            this.submit_create_automation(window, cx);
                        })),
                    ),
            );

        form
    }

    fn render_automation_card(&self, auto: &BotAutomationRecord, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme();
        let current_ms = now_ms();
        let expand_key = automation_expand_key(&auto.id);
        let is_expanded = self.expanded_keys.contains(&expand_key);
        let expand_key_click = expand_key;
        let auto_id_toggle = auto.id.clone();
        let auto_id_run = auto.id.clone();
        let auto_id_delete = auto.id.clone();
        let schedule_desc = describe_schedule(&auto.schedule);

        let next_label = auto
            .next_run_at_ms
            .and_then(|ts| format_exact_timestamp(ts, current_ms))
            .map(|time| tr!(cx, "bot.automation_next_run", time = time));

        let last_label = auto
            .last_run_at_ms
            .and_then(|ts| format_exact_timestamp(ts, current_ms))
            .map(|time| tr!(cx, "bot.automation_last_run", time = time));

        let mut card = div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .p(px(10.0))
            .rounded(px(8.0))
            .bg(theme.bg_panel)
            .border_1()
            .border_color(theme.border_subtle)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(6.0))
                    .child(
                        div()
                            .id(SharedString::from(format!(
                                "bot-auto-expand-{}",
                                auto.id.as_str()
                            )))
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .flex_1()
                            .min_w_0()
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _ev, _window, cx| {
                                if !this.expanded_keys.remove(&expand_key_click) {
                                    this.expanded_keys.insert(expand_key_click.clone());
                                }
                                cx.notify();
                            }))
                            .child(Icon::new(IconName::Clock).size(px(13.0)).color(
                                if auto.enabled {
                                    theme.accent
                                } else {
                                    theme.fg_muted
                                },
                            ))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.fg_primary)
                                    .truncate()
                                    .child(SharedString::from(auto.name.clone())),
                            )
                            .when(auto.precheck.is_some(), |el| {
                                el.child(
                                    Badge::new(tr!(cx, "bot.automation_precheck_badge"))
                                        .tone(UiTone::Neutral),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(4.0))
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
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .flex_wrap()
                    .text_size(px(11.0))
                    .text_color(theme.fg_muted)
                    .child(SharedString::from(schedule_desc))
                    .when_some(next_label, |el, label| el.child(label))
                    .when_some(last_label, |el, label| el.child(label)),
            )
            .child(
                div()
                    .text_size(px(11.5))
                    .line_height(px(16.0))
                    .text_color(theme.fg_secondary)
                    .child(SharedString::from(auto.prompt.clone())),
            );

        if is_expanded {
            let runs = self.cached_runs_by_auto.get(&auto.id).cloned();

            let mut run_section = div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .mt(px(4.0))
                .pt(px(6.0))
                .border_t_1()
                .border_color(theme.border_subtle)
                .child(
                    div()
                        .text_size(px(11.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.fg_muted)
                        .child(tr!(cx, "bot.automation_runs_title")),
                );

            let run_slice = runs.as_deref().unwrap_or(&[]);

            if run_slice.is_empty() {
                run_section = run_section.child(
                    div()
                        .text_size(px(11.0))
                        .text_color(theme.fg_muted)
                        .child(tr!(cx, "bot.automation_runs_empty")),
                );
            } else {
                for run in run_slice.iter().take(6) {
                    run_section = run_section.child(self.render_run_row(run, current_ms, cx));
                }
            }

            card = card.child(run_section);
        }

        card
    }

    fn render_run_row(
        &self,
        run: &BotAutomationRunRecord,
        current_ms: u64,
        cx: &Context<Self>,
    ) -> Div {
        let theme = cx.theme();
        let ts = format_exact_timestamp(run.started_at_ms.unwrap_or(run.created_at_ms), current_ms)
            .unwrap_or_default();

        let detail_text = run
            .error_text
            .clone()
            .or_else(|| run.summary_text.clone())
            .or_else(|| {
                run.precheck
                    .as_ref()
                    .map(|pre| format!("precheck exit {:?} ({}ms)", pre.exit_code, pre.duration_ms))
            });

        div()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .py(px(3.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                Badge::new(run_status_label(run.status, cx))
                                    .tone(run_status_tone(run.status)),
                            )
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(theme.fg_muted)
                                    .child(ts),
                            ),
                    )
                    .when_some(run.chat_id.clone(), |el, chat_id| {
                        let store_open = self.store.clone();

                        el.child(
                            Button::new(
                                SharedString::from(format!("bot-run-chat-{}", run.id.as_str())),
                                tr!(cx, "bot.item_open_chat"),
                            )
                            .size(UiSize::Xs)
                            .ghost()
                            .on_click(move |_ev, _window, cx| {
                                store_open.update(cx, |store, cx| {
                                    store.select_chat(&chat_id, cx);
                                });
                            }),
                        )
                    }),
            )
            .when_some(detail_text, |el, detail| {
                el.child(
                    div()
                        .text_size(px(11.0))
                        .text_color(theme.fg_secondary)
                        .truncate()
                        .child(SharedString::from(detail)),
                )
            })
    }

    fn build_schedule_from_form(&self, cx: &Context<Self>) -> Option<BotAutomationSchedule> {
        let parse_u8 = |input: &Entity<TextInputView>, default: u8| -> Option<u8> {
            let raw = input.read(cx).text().trim().to_string();

            if raw.is_empty() {
                Some(default)
            } else {
                raw.parse::<u8>().ok()
            }
        };

        let schedule = match self.new_auto_preset {
            AutomationPresetChoice::Hourly => BotAutomationSchedule::Hourly {
                minute: parse_u8(&self.new_auto_minute, 0)?,
            },
            AutomationPresetChoice::Daily => BotAutomationSchedule::Daily {
                hour: parse_u8(&self.new_auto_hour, 9)?,
                minute: parse_u8(&self.new_auto_minute, 0)?,
            },
            AutomationPresetChoice::Weekdays => BotAutomationSchedule::Weekdays {
                hour: parse_u8(&self.new_auto_hour, 9)?,
                minute: parse_u8(&self.new_auto_minute, 0)?,
            },
            AutomationPresetChoice::Weekly => BotAutomationSchedule::Weekly {
                day_of_week: parse_u8(&self.new_auto_weekday, 1)?,
                hour: parse_u8(&self.new_auto_hour, 9)?,
                minute: parse_u8(&self.new_auto_minute, 0)?,
            },
            AutomationPresetChoice::Cron => BotAutomationSchedule::Cron {
                expression: self.new_auto_cron.read(cx).text().trim().to_string(),
            },
            AutomationPresetChoice::Once => {
                let raw = self.new_auto_once_mins.read(cx).text().trim().to_string();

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

    fn submit_create_automation(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }

        let name = self.new_auto_name.read(cx).text().trim().to_string();
        let prompt = self.new_auto_prompt.read(cx).text().trim().to_string();

        if name.is_empty() || prompt.is_empty() {
            return;
        }
        let Some(schedule) = self.build_schedule_from_form(cx) else {
            let msg = tr!(cx, "bot.automation_invalid_schedule");
            self.overlays.toast_err(msg, None, cx);
            return;
        };

        let precheck_raw = self.new_auto_precheck.read(cx).text().trim().to_string();
        let precheck = (!precheck_raw.is_empty()).then_some(BotAutomationPrecheck {
            command: precheck_raw,
            timeout_secs: DEFAULT_BOT_PRECHECK_TIMEOUT_SECS,
        });

        let target_mode = if self.new_auto_use_home_chat {
            BotAutomationTargetMode::HomeChat
        } else {
            BotAutomationTargetMode::NewChat
        };

        let request = CreateBotAutomationRequest {
            bot_id: self.bot_id.clone(),
            name,
            prompt,
            schedule,
            timezone: None,
            target_mode,
            precheck,
            enabled: true,
            missed_run_grace_ms: None,
        };

        let runtime = self.store.read(cx).runtime().clone();
        self.busy = true;
        self.show_new_automation_form = false;
        self.new_auto_name
            .update(cx, |input, cx| input.clear(window, cx));
        self.new_auto_prompt
            .update(cx, |input, cx| input.clear(window, cx));
        self.new_auto_precheck
            .update(cx, |input, cx| input.clear(window, cx));
        cx.notify();

        let fut = runtime.create_bot_automation(request, cx);

        spawn_bot_mutation(
            &self.overlays,
            fut,
            Some(tr!(cx, "bot.automation_created_toast")),
            |this, _res, cx| {
                this.busy = false;
                cx.notify();
            },
            cx,
        );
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
            enabled: Some(enabled),
            missed_run_grace_ms: None,
        };
        let fut = runtime.update_bot_automation(request, cx);

        spawn_bot_mutation(&self.overlays, fut, None, |_this, _res, _cx| {}, cx);
    }

    fn run_automation_now(&self, automation_id: BotAutomationId, cx: &mut Context<Self>) {
        let runtime = self.store.read(cx).runtime().clone();
        let fut = runtime.run_bot_automation_now(automation_id, cx);

        spawn_bot_mutation(
            &self.overlays,
            fut,
            Some(tr!(cx, "bot.automation_run_started_toast")),
            |_this, _res, _cx| {},
            cx,
        );
    }

    fn delete_automation(&self, automation_id: BotAutomationId, cx: &mut Context<Self>) {
        let runtime = self.store.read(cx).runtime().clone();
        let fut = runtime.delete_bot_automation(automation_id, cx);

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

        let mut container = div().flex().flex_col().gap(px(12.0)).w_full();

        container = container.child(
            div().flex().items_center().justify_end().child(
                Button::new("bot-auto-toggle-new", tr!(cx, "bot.automation_new"))
                    .size(UiSize::Xs)
                    .secondary()
                    .icon(if self.show_new_automation_form {
                        IconName::X
                    } else {
                        IconName::Plus
                    })
                    .on_click(cx.listener(|this, _ev, _window, cx| {
                        this.show_new_automation_form = !this.show_new_automation_form;
                        cx.notify();
                    })),
            ),
        );

        if self.show_new_automation_form {
            container = container.child(self.render_new_automation_form(cx));
        }

        let automations = Rc::clone(&self.cached_automations);

        if automations.is_empty() {
            container = container.child(div().py(px(24.0)).child(EmptyState::new(
                IconName::Clock,
                tr!(cx, "bot.automations_empty"),
            )));
        } else {
            let mut list = div().flex().flex_col().gap(px(8.0)).w_full();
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

fn run_status_label(status: BotAutomationRunStatus, cx: &App) -> SharedString {
    match status {
        BotAutomationRunStatus::Pending => tr!(cx, "bot.automation_status_pending"),
        BotAutomationRunStatus::Prechecking => tr!(cx, "bot.automation_status_prechecking"),
        BotAutomationRunStatus::SkippedPrecheck => {
            tr!(cx, "bot.automation_status_skipped_precheck")
        }
        BotAutomationRunStatus::Running => tr!(cx, "bot.automation_status_running"),
        BotAutomationRunStatus::Succeeded => tr!(cx, "bot.automation_status_succeeded"),
        BotAutomationRunStatus::Failed => tr!(cx, "bot.automation_status_failed"),
        BotAutomationRunStatus::Cancelled => tr!(cx, "bot.automation_status_cancelled"),
        BotAutomationRunStatus::SkippedUnavailable => {
            tr!(cx, "bot.automation_status_skipped_unavailable")
        }
    }
}

fn run_status_tone(status: BotAutomationRunStatus) -> UiTone {
    match status {
        BotAutomationRunStatus::Pending | BotAutomationRunStatus::Prechecking => UiTone::Neutral,
        BotAutomationRunStatus::Running => UiTone::Accent,
        BotAutomationRunStatus::Succeeded => UiTone::Ok,
        BotAutomationRunStatus::Failed => UiTone::Danger,
        BotAutomationRunStatus::SkippedPrecheck
        | BotAutomationRunStatus::Cancelled
        | BotAutomationRunStatus::SkippedUnavailable => UiTone::Warn,
    }
}
