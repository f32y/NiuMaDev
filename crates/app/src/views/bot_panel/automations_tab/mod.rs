//! Automations sub-tab view for `BotPanelView`: schedule & Fan-out pipeline list,
//! pause/resume switches, manual `Run Now`, active run cancellation, and expandable execution
//! history with consecutive-skipped grouping and named worker chat links.
//!
//! Creating and editing automations is hosted in the standalone `BotAutomationFormDialog`.

mod run_row;

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use anyhow::Context as _;
use gpui::prelude::FluentBuilder;
use gpui::{
    Context, Div, Entity, FontWeight, InteractiveElement, IntoElement, ParentElement, Render,
    SharedString, StatefulInteractiveElement, Styled, Subscription, Window, px,
};
use nmd_base::FieldUpdate;
use nmd_base::id::{BotAutomationId, BotAutomationRunId, BotId, DeviceId};
use nmd_bot::{UpdateBotAutomationRequest, describe_schedule};
use nmd_chat_ui::format_exact_timestamp;
use nmd_i18n::tr;
use nmd_protocol::bot::{BotAutomationRecord, BotAutomationRunRecord, BotScriptMode};
use nmd_ui::{
    ActiveTheme, AnimatedDisclosureSet, Badge, Button, CollapsibleReveal, Icon, IconButton,
    IconName, StyledExt, ToggleSwitch, UiSize, UiTone, h_between_gap, h_flex, h_stack, h_wrap,
    render_rotating_chevron, text_el, tooltip_text, v_stack,
};

use self::run_row::{
    AutomationRunListEntry, group_automation_runs, render_run_entry, run_expand_key,
    skip_group_expand_key,
};
use crate::app_runtime::{call_tokio, now_ms};
use crate::app_state::{AppState, BotAutomationsStore};
use crate::views::ShellOverlayState;
use crate::views::bot_panel::{
    bot_card, bot_card_section, bot_empty_state, bump_remote_bot_detail_if_ok,
    observe_active_bot_store, remote_automation_to_record, remote_run_to_record,
    spawn_bot_mutation,
};
use crate::views::view_helpers::observe_active_theme_locale;

const MAX_VISIBLE_RUN_ENTRIES: usize = 10;

pub(crate) struct BotAutomationsTab {
    pub(super) host_id: Option<DeviceId>,
    pub(super) bot_id: BotId,
    pub(super) store: Entity<AppState>,
    bot_automations_store: Entity<BotAutomationsStore>,
    pub(super) overlays: Entity<ShellOverlayState>,
    active: bool,
    last_automations_revision: u64,
    remote_automations: Vec<BotAutomationRecord>,
    remote_runs: Vec<BotAutomationRunRecord>,
    remote_omitted_automations: HashSet<BotAutomationId>,
    remote_omitted_runs: HashSet<BotAutomationRunId>,
    loading_runs: HashSet<BotAutomationRunId>,
    remote_version: u64,
    cached_automations_key: u64,
    cached_automations: Rc<[BotAutomationRecord]>,
    cached_run_entries_by_auto: HashMap<BotAutomationId, Rc<[AutomationRunListEntry]>>,
    pub(super) disclosures: AnimatedDisclosureSet,
    _subscriptions: Vec<Subscription>,
}

impl BotAutomationsTab {
    pub(crate) fn new(
        host_id: Option<DeviceId>,
        bot_id: BotId,
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        active: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        let bot_automations_store = store.read(cx).bot_automations_store().clone();
        let last_automations_revision = bot_automations_store.read(cx).revision();

        let subscriptions = if host_id.is_some() {
            let [theme_sub, locale_sub] =
                observe_active_theme_locale(cx, |this: &Self| this.active);
            vec![theme_sub, locale_sub]
        } else {
            observe_active_bot_store(
                &bot_automations_store,
                |this: &Self| this.active,
                Self::sync_from_store,
                cx,
            )
        };

        let mut tab = Self {
            host_id,
            bot_id,
            store,
            bot_automations_store,
            overlays,
            active,
            last_automations_revision,
            remote_automations: Vec::new(),
            remote_runs: Vec::new(),
            remote_omitted_automations: HashSet::new(),
            remote_omitted_runs: HashSet::new(),
            loading_runs: HashSet::new(),
            remote_version: 0,
            cached_automations_key: u64::MAX,
            cached_automations: Rc::from([]),
            cached_run_entries_by_auto: HashMap::new(),
            disclosures: AnimatedDisclosureSet::new(),
            _subscriptions: subscriptions,
        };
        tab.ensure_cache(cx);

        tab
    }

    pub(super) fn set_remote_data(
        &mut self,
        automations: Vec<BotAutomationRecord>,
        runs: Vec<BotAutomationRunRecord>,
        omitted_automations: HashSet<BotAutomationId>,
        omitted_runs: HashSet<BotAutomationRunId>,
        cx: &mut Context<Self>,
    ) {
        if self.remote_automations == automations
            && self.remote_runs == runs
            && self.remote_omitted_automations == omitted_automations
            && self.remote_omitted_runs == omitted_runs
        {
            return;
        }

        self.remote_automations = automations;
        self.remote_runs = runs;
        self.remote_omitted_automations = omitted_automations;
        self.remote_omitted_runs = omitted_runs;
        self.remote_version = self.remote_version.wrapping_add(1);
        self.ensure_cache(cx);

        if self.active {
            cx.notify();
        }
    }

    pub(super) fn is_remote_run_detail_omitted(&self, run_id: &BotAutomationRunId) -> bool {
        self.remote_omitted_runs.contains(run_id)
    }

    pub(super) fn load_remote_run_if_needed(
        &mut self,
        run_id: BotAutomationRunId,
        cx: &mut Context<Self>,
    ) {
        let Some(host_id) = self.host_id.clone() else {
            return;
        };

        if !self.remote_omitted_runs.contains(&run_id) || !self.loading_runs.insert(run_id.clone())
        {
            return;
        }

        let Some(manager) = self.store.read(cx).runtime().remote_peers() else {
            self.loading_runs.remove(&run_id);
            return;
        };

        let fetch_id = run_id.clone();

        let fut = call_tokio(cx, "remote get bot run detail failed", async move {
            manager
                .get_bot_run_detail(host_id, fetch_id)
                .await
                .map_err(anyhow::Error::from)
        });

        cx.spawn(async move |this, cx| {
            let res = fut.await;

            let _ = this.update(cx, |this, cx| {
                this.loading_runs.remove(&run_id);

                if let Ok(full) = res {
                    let record = remote_run_to_record(&full);
                    this.remote_omitted_runs.remove(&run_id);

                    if let Some(existing) =
                        this.remote_runs.iter_mut().find(|entry| entry.id == run_id)
                    {
                        *existing = record;
                        this.remote_version = this.remote_version.wrapping_add(1);
                        this.ensure_cache(cx);
                        if this.active {
                            cx.notify();
                        }
                    }
                }
            });
        })
        .detach();
    }

    fn open_edit_automation_dialog(&mut self, auto: BotAutomationRecord, cx: &mut Context<Self>) {
        let Some(host_id) = self.host_id.clone() else {
            let bot_id = self.bot_id.clone();

            self.overlays.update(cx, |overlays, cx| {
                overlays.open_edit_bot_automation(bot_id, auto, cx);
            });

            return;
        };

        let bot_id = self.bot_id.clone();

        if !self.remote_omitted_automations.contains(&auto.id) {
            self.overlays.update(cx, |overlays, cx| {
                overlays.open_edit_remote_bot_automation(host_id, bot_id, auto, cx);
            });

            return;
        }

        let Some(manager) = self.store.read(cx).runtime().remote_peers() else {
            return;
        };

        let auto_id = auto.id.clone();
        let host_for_rpc = host_id.clone();
        let id_for_rpc = auto_id.clone();

        let fut = call_tokio(cx, "remote get bot automation detail failed", async move {
            manager
                .get_bot_automation_detail(host_for_rpc, id_for_rpc)
                .await
                .map_err(anyhow::Error::from)
        });

        let overlays = self.overlays.clone();

        cx.spawn(async move |this, cx| {
            let res = fut.await;

            let resolved = this
                .update(cx, |this, cx| match res {
                    Ok(full) => {
                        let record = remote_automation_to_record(&full);
                        this.remote_omitted_automations.remove(&auto_id);

                        if let Some(existing) = this
                            .remote_automations
                            .iter_mut()
                            .find(|entry| entry.id == auto_id)
                        {
                            *existing = record.clone();
                            this.remote_version = this.remote_version.wrapping_add(1);
                            this.ensure_cache(cx);
                        }

                        record
                    }
                    Err(_) => auto,
                })
                .ok();

            if let Some(record) = resolved {
                overlays.update(cx, |overlays, cx| {
                    overlays.open_edit_remote_bot_automation(host_id, bot_id, record, cx);
                });
            }
        })
        .detach();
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

    fn sync_from_store(&mut self, cx: &Context<Self>) -> bool {
        if self.host_id.is_some() {
            return self.ensure_cache(cx);
        }

        let rev = self.bot_automations_store.read(cx).revision();

        if rev == self.last_automations_revision {
            return false;
        }

        self.last_automations_revision = rev;

        self.ensure_cache(cx)
    }

    fn ensure_cache(&mut self, cx: &Context<Self>) -> bool {
        let key = if self.host_id.is_some() {
            self.remote_version
        } else {
            self.last_automations_revision
        };

        if self.cached_automations_key == key {
            return false;
        }

        self.cached_automations_key = key;

        let (next_automations, mut grouped_runs): (
            Vec<BotAutomationRecord>,
            HashMap<BotAutomationId, Vec<BotAutomationRunRecord>>,
        ) = if self.host_id.is_some() {
            let mut runs_map: HashMap<BotAutomationId, Vec<BotAutomationRunRecord>> =
                HashMap::new();

            for run in &self.remote_runs {
                runs_map
                    .entry(run.automation_id.clone())
                    .or_default()
                    .push(run.clone());
            }

            (self.remote_automations.clone(), runs_map)
        } else {
            let snapshot = self.bot_automations_store.read(cx).snapshot();

            let autos = snapshot
                .automations
                .iter()
                .filter(|auto| auto.bot_id == self.bot_id)
                .cloned()
                .collect();

            let mut runs_map: HashMap<BotAutomationId, Vec<BotAutomationRunRecord>> =
                HashMap::new();

            for run in &snapshot.recent_runs {
                if run.bot_id == self.bot_id {
                    runs_map
                        .entry(run.automation_id.clone())
                        .or_default()
                        .push(run.clone());
                }
            }

            (autos, runs_map)
        };

        let _ = &mut grouped_runs;

        let next_entries: HashMap<BotAutomationId, Rc<[AutomationRunListEntry]>> = grouped_runs
            .into_iter()
            .map(|(id, runs)| {
                let mut entries = group_automation_runs(&runs);
                entries.truncate(MAX_VISIBLE_RUN_ENTRIES);
                (id, Rc::from(entries))
            })
            .collect();

        let changed = self.cached_automations.as_ref() != next_automations.as_slice()
            || self.cached_run_entries_by_auto != next_entries;

        if changed {
            let mut valid_keys: HashSet<SharedString> = HashSet::new();

            for auto in &next_automations {
                valid_keys.insert(automation_expand_key(&auto.id));
            }

            for (auto_id, entries) in &next_entries {
                for entry in entries.iter() {
                    match entry {
                        AutomationRunListEntry::Single(run) => {
                            valid_keys.insert(run_expand_key(&run.id));
                        }
                        AutomationRunListEntry::SkippedGroup {
                            anchor_run_id,
                            runs,
                        } => {
                            valid_keys.insert(skip_group_expand_key(auto_id, anchor_run_id));
                            for run in runs.iter() {
                                valid_keys.insert(run_expand_key(&run.id));
                            }
                        }
                    }
                }
            }

            self.disclosures.retain(|key| valid_keys.contains(key));
            self.cached_automations = Rc::from(next_automations);
            self.cached_run_entries_by_auto = next_entries;
        }

        changed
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
                                    move |this, _ev, _window, cx| {
                                        this.open_edit_automation_dialog(auto_for_edit.clone(), cx);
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
            let entries = self.cached_run_entries_by_auto.get(&auto.id).cloned();
            let mut run_section = bot_card_section(tr!(cx, "bot.automation_runs_title"), cx);

            let entry_slice = entries.as_deref().unwrap_or(&[]);

            if entry_slice.is_empty() {
                run_section = run_section.child(text_el(
                    11.0,
                    theme.fg_muted,
                    tr!(cx, "bot.automation_runs_empty"),
                ));
            } else {
                for entry in entry_slice {
                    run_section = run_section.child(render_run_entry(
                        self, &auto.id, &auto.name, entry, current_ms, cx,
                    ));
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

    fn set_automation_enabled(
        &self,
        automation_id: BotAutomationId,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some(host_id) = self.host_id.clone() {
            let Some(manager) = self.store.read(cx).runtime().remote_peers() else {
                return;
            };

            let fut = call_tokio(cx, "remote set bot automation enabled failed", async move {
                manager
                    .set_bot_automation_enabled(host_id, automation_id, enabled)
                    .await
                    .map_err(anyhow::Error::from)
            });

            spawn_bot_mutation(
                &self.overlays,
                fut,
                None,
                |this, res, cx| {
                    bump_remote_bot_detail_if_ok(&this.store, res, cx);
                },
                cx,
            );

            return;
        }

        let runtime = self.store.read(cx).runtime().clone();

        let request = UpdateBotAutomationRequest {
            automation_id,
            name: None,
            prompt: None,
            schedule: None,
            timezone: FieldUpdate::Unchanged,
            target_mode: None,
            precheck: FieldUpdate::Unchanged,
            pipeline: FieldUpdate::Unchanged,
            enabled: Some(enabled),
            missed_run_grace_ms: None,
        };

        let fut = runtime.call_bot_service(cx, move |svc| async move {
            svc.update_automation(request).await
        });

        spawn_bot_mutation(&self.overlays, fut, None, |_this, _res, _cx| {}, cx);
    }

    fn run_automation_now(&self, automation_id: BotAutomationId, cx: &mut Context<Self>) {
        if let Some(host_id) = self.host_id.clone() {
            let Some(manager) = self.store.read(cx).runtime().remote_peers() else {
                return;
            };

            let fut = call_tokio(cx, "remote run bot automation now failed", async move {
                manager
                    .run_bot_automation_now(host_id, automation_id)
                    .await
                    .map_err(anyhow::Error::from)
            });

            spawn_bot_mutation(
                &self.overlays,
                fut,
                Some(tr!(cx, "bot.automation_run_started_toast")),
                |this, res, cx| {
                    bump_remote_bot_detail_if_ok(&this.store, res, cx);
                },
                cx,
            );

            return;
        }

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
        if let Some(host_id) = self.host_id.clone() {
            let Some(manager) = self.store.read(cx).runtime().remote_peers() else {
                return;
            };

            let fut = call_tokio(cx, "remote cancel bot automation run failed", async move {
                manager
                    .cancel_bot_automation_run(host_id, run_id)
                    .await
                    .map_err(anyhow::Error::from)
            });

            spawn_bot_mutation(
                &self.overlays,
                fut,
                Some(tr!(cx, "bot.automation_cancel_requested_toast")),
                |this, res, cx| {
                    bump_remote_bot_detail_if_ok(&this.store, res, cx);
                },
                cx,
            );

            return;
        }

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
        if let Some(host_id) = self.host_id.clone() {
            let Some(manager) = self.store.read(cx).runtime().remote_peers() else {
                return;
            };

            let fut = call_tokio(cx, "remote delete bot automation failed", async move {
                manager
                    .delete_bot_automation(host_id, automation_id)
                    .await
                    .map_err(anyhow::Error::from)
            });

            spawn_bot_mutation(
                &self.overlays,
                fut,
                Some(tr!(cx, "bot.automation_deleted_toast")),
                |this, res, cx| {
                    bump_remote_bot_detail_if_ok(&this.store, res, cx);
                },
                cx,
            );

            return;
        }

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
                Button::new("bot-auto-toggle-new", tr!(cx, "bot.automation_new"))
                    .size(UiSize::Xs)
                    .secondary()
                    .icon(IconName::Plus)
                    .on_click(cx.listener(|this, _ev, _window, cx| {
                        let host_id = this.host_id.clone();
                        let bot_id = this.bot_id.clone();

                        this.overlays.update(cx, |overlays, cx| {
                            if let Some(host_id) = host_id {
                                overlays.open_create_remote_bot_automation(host_id, bot_id, cx);
                            } else {
                                overlays.open_create_bot_automation(bot_id, cx);
                            }
                        });
                    })),
            ),
        );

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
