//! Per-provider and global environment variable table editor and `.env` paste modal.

use std::collections::{HashMap, HashSet};

use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, App, AppContext, Context, Entity, FontWeight, InteractiveElement, IntoElement,
    ParentElement, SharedString, Styled, Subscription, Task, WeakEntity, div, px,
};
use nmd_chat::provider_ops::{is_sensitive_env_name, parse_dotenv};
use nmd_i18n::tr;
use nmd_storage::provider::{ProviderEnvVar, is_valid_provider_env_name};
use nmd_ui::{
    ActiveTheme, Badge, Banner, Button, Checkbox, Disableable, Icon, IconButton, IconName,
    ModalFooter, Select, SelectAlign, SelectOption, Selectable, TextAreaView, TextInputEvent,
    TextInputView, UiSize, UiTone, dismiss_active_select,
};
use uuid::Uuid;

use super::helpers::{note_box, push_provider_error_async, quick_add_env_presets, section_block};
use super::{PROVIDERS_SELECT_PRIORITY, ProvidersSettingsPanel, ProvidersSubmodal};
use crate::views::settings_helpers::rounded_text_input;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EnvEditorTarget {
    Provider,
    Global,
}

pub(super) struct EnvRowDraft {
    pub(super) id: String,
    pub(super) name_input: Entity<TextInputView>,
    pub(super) value_input: Entity<TextInputView>,
    pub(super) enabled: bool,
    pub(super) sensitive: bool,
    pub(super) unset: bool,
    redacted: bool,
    pub(super) revealed: bool,
    pub(super) _subs: Vec<Subscription>,
}

fn env_value_placeholder(unset: bool, redacted: bool, cx: &App) -> SharedString {
    if unset {
        tr!(cx, "providers_page.env_unset_placeholder")
    } else if redacted {
        tr!(cx, "providers_page.env_redacted_placeholder")
    } else {
        tr!(cx, "providers_page.env_value_placeholder")
    }
}

impl EnvRowDraft {
    fn sync_value_input(&self, new_value: Option<&str>, cx: &mut App) {
        let is_unset = self.unset;
        let is_masked = self.sensitive && !is_unset && !self.revealed;
        let placeholder = env_value_placeholder(is_unset, self.sensitive && self.redacted, cx);
        let input = self.value_input.clone();

        input.update(cx, |view, cx| {
            if let Some(val) = new_value {
                view.set_value(val, cx);
            }
            view.set_disabled(is_unset, cx);
            view.set_masked(is_masked, cx);
            view.set_placeholder(placeholder, cx);
        });
    }
}

pub(super) struct EnvDraftList {
    pub(super) rows: Vec<EnvRowDraft>,
    pub(super) selected_preset_index: usize,
    pub(super) dirty: bool,
}

impl EnvDraftList {
    pub(super) fn new(rows: Vec<EnvRowDraft>) -> Self {
        Self {
            rows,
            selected_preset_index: 0,
            dirty: false,
        }
    }
}

pub(super) struct GlobalEnvDraft {
    pub(super) env: EnvDraftList,
    pub(super) last_saved: Vec<ProviderEnvVar>,
}

pub(super) struct PasteEnvDialog {
    pub(super) target: EnvEditorTarget,
    pub(super) textarea: Entity<TextAreaView>,
    pub(super) parse_seq: u64,
    pub(super) parsed_seq: u64,
    pub(super) parsed: Vec<(String, String)>,
    pub(super) secret_count: usize,
    pub(super) parse_task: Option<Task<()>>,
    pub(super) _sub: Subscription,
}

impl ProvidersSettingsPanel {
    pub(super) fn build_env_rows(
        &self,
        entries: &[ProviderEnvVar],
        target: EnvEditorTarget,
        cx: &mut Context<Self>,
    ) -> Vec<EnvRowDraft> {
        entries
            .iter()
            .map(|entry| self.create_env_row_draft(entry, target, cx))
            .collect()
    }

    pub(super) fn create_env_row_draft(
        &self,
        entry: &ProviderEnvVar,
        target: EnvEditorTarget,
        cx: &mut Context<Self>,
    ) -> EnvRowDraft {
        let unset = entry.unset == Some(true);
        let redacted = entry.redacted == Some(true) && entry.value.is_empty();
        let sensitive = entry.sensitive && !unset;
        let value_placeholder = env_value_placeholder(unset, redacted, cx);

        let name_input = rounded_text_input(
            tr!(cx, "providers_page.env_name_placeholder"),
            &entry.name,
            cx,
        );

        let value_input = cx.new(|cx| {
            TextInputView::new(cx)
                .rounded_rect()
                .placeholder(value_placeholder)
                .value(&entry.value)
                .masked(sensitive)
                .disabled(unset)
        });

        let row_id = if entry.id.trim().is_empty() {
            format!("env-{}", Uuid::new_v4())
        } else {
            entry.id.clone()
        };

        let row_id_name = row_id.clone();

        let sub_name = cx.subscribe(&name_input, move |this, _input, event, cx| {
            if let TextInputEvent::Changed(next_name) = event {
                this.mark_env_dirty(target);

                // Auto-enable secret masking when the user types a credential-like env var name.
                if let Some(row) = this.find_env_row_mut(target, &row_id_name)
                    && !row.unset
                    && !row.sensitive
                    && is_sensitive_env_name(next_name.as_ref())
                {
                    row.sensitive = true;
                    row.sync_value_input(None, cx);
                }

                cx.notify();
            }
        });

        let sub_value = cx.subscribe(&value_input, move |this, _input, event, cx| {
            if matches!(event, TextInputEvent::Changed(_)) {
                this.mark_env_dirty(target);
                cx.notify();
            }
        });

        EnvRowDraft {
            id: row_id,
            name_input,
            value_input,
            enabled: entry.enabled,
            sensitive,
            unset,
            redacted,
            revealed: false,
            _subs: vec![sub_name, sub_value],
        }
    }

    pub(super) fn env_list(&self, target: EnvEditorTarget) -> Option<&EnvDraftList> {
        match target {
            EnvEditorTarget::Provider => self.provider_draft.as_ref().map(|d| &d.env),
            EnvEditorTarget::Global => Some(&self.global_env_draft.env),
        }
    }

    pub(super) fn env_list_mut(&mut self, target: EnvEditorTarget) -> Option<&mut EnvDraftList> {
        match target {
            EnvEditorTarget::Provider => self.provider_draft.as_mut().map(|d| &mut d.env),
            EnvEditorTarget::Global => Some(&mut self.global_env_draft.env),
        }
    }

    fn env_presets(&self, target: EnvEditorTarget) -> Option<&'static [&'static str]> {
        match target {
            EnvEditorTarget::Provider => Some(quick_add_env_presets(Some(
                self.provider_draft.as_ref()?.base.ty(),
            ))),
            EnvEditorTarget::Global => Some(quick_add_env_presets(None)),
        }
    }

    pub(super) fn mark_env_dirty(&mut self, target: EnvEditorTarget) {
        if let Some(list) = self.env_list_mut(target) {
            list.dirty = true;
        }

        if target == EnvEditorTarget::Provider
            && let Some(draft) = &mut self.provider_draft
        {
            draft.bump_preview_rev();
        }
    }

    pub(super) fn find_env_row_mut(
        &mut self,
        target: EnvEditorTarget,
        row_id: &str,
    ) -> Option<&mut EnvRowDraft> {
        self.env_list_mut(target)?
            .rows
            .iter_mut()
            .find(|row| row.id == row_id)
    }

    fn push_new_env_row(
        &mut self,
        target: EnvEditorTarget,
        name: String,
        value: String,
        mark_dirty: bool,
        cx: &mut Context<Self>,
    ) {
        let sensitive = is_sensitive_env_name(&name);

        let entry = ProviderEnvVar {
            id: format!("env-{}", Uuid::new_v4()),
            name,
            value,
            enabled: true,
            sensitive,
            unset: None,
            redacted: None,
        };
        let row = self.create_env_row_draft(&entry, target, cx);

        if let Some(list) = self.env_list_mut(target) {
            list.rows.push(row);
            if mark_dirty {
                list.dirty = true;
            }
        }
    }

    pub(super) fn materialize_env_rows(
        &self,
        rows: &[EnvRowDraft],
        cx: &App,
    ) -> Vec<ProviderEnvVar> {
        rows.iter()
            .filter_map(|row| {
                let name = row.name_input.read(cx).text().trim().to_string();

                if name.is_empty() {
                    return None;
                }

                let value = if row.unset {
                    String::new()
                } else {
                    row.value_input.read(cx).text().to_string()
                };

                let redacted = (row.sensitive && !row.unset && value.is_empty() && row.redacted)
                    .then_some(true);

                Some(ProviderEnvVar {
                    id: row.id.clone(),
                    name,
                    value,
                    enabled: row.enabled,
                    sensitive: row.sensitive && !row.unset,
                    unset: row.unset.then_some(true),
                    redacted,
                })
            })
            .collect()
    }

    pub(super) fn sync_redacted_env_rows_in_app(
        rows: &mut [EnvRowDraft],
        saved: &[ProviderEnvVar],
        cx: &mut App,
    ) {
        for row in rows {
            if saved
                .iter()
                .find(|entry| entry.id == row.id)
                .is_some_and(|entry| entry.redacted == Some(true))
            {
                row.redacted = true;
                row.revealed = false;
                row.sync_value_input(Some(""), cx);
            }
        }
    }

    pub(super) fn persist_global_env_in_app(
        &mut self,
        panel: Option<WeakEntity<Self>>,
        entries: Vec<ProviderEnvVar>,
        show_errors: bool,
        cx: &mut App,
    ) {
        let task = self
            .store
            .update(cx, |store, cx| store.set_global_env(entries, cx));
        let overlays = self.overlays.clone();

        cx.spawn(async move |cx| match task.await {
            Ok(saved) => {
                if let Some(panel) = panel {
                    let _ = panel.update(cx, |this, cx| {
                        Self::sync_redacted_env_rows_in_app(
                            &mut this.global_env_draft.env.rows,
                            &saved,
                            cx,
                        );

                        this.global_env_draft.last_saved = saved;
                        cx.notify();
                    });
                }
            }
            Err(error) if show_errors => push_provider_error_async(&overlays, error, cx),
            Err(_) => {}
        })
        .detach();
    }

    /// Persists an immediate discrete environment-row change when all variable names are valid;
    /// otherwise keeps the env draft marked dirty until the user fixes the name or leaves.
    pub(super) fn save_discrete_env_change(
        &mut self,
        target: EnvEditorTarget,
        cx: &mut Context<Self>,
    ) {
        if self.has_invalid_env_names(target, cx) {
            self.mark_env_dirty(target);
            cx.notify();
            return;
        }

        let Some(entries) = self
            .env_list(target)
            .map(|list| self.materialize_env_rows(&list.rows, cx))
        else {
            return;
        };

        if let Some(list) = self.env_list_mut(target) {
            list.dirty = false;
        }

        let weak = cx.weak_entity();

        match target {
            EnvEditorTarget::Provider => {
                let Some(draft) = &mut self.provider_draft else {
                    return;
                };

                draft.bump_preview_rev();
                let mut config = draft.base.clone();
                config.env = entries;
                self.persist_provider_config_in_app(Some(weak), config, true, true, cx);
            }
            EnvEditorTarget::Global => {
                self.persist_global_env_in_app(Some(weak), entries, true, cx);
            }
        }

        cx.notify();
    }

    pub(super) fn has_invalid_env_names(&self, target: EnvEditorTarget, cx: &App) -> bool {
        let rows = self
            .env_list(target)
            .map_or(&[][..], |list| list.rows.as_slice());

        rows.iter().any(|row| {
            let trimmed = row.name_input.read(cx).text().trim();
            !trimmed.is_empty() && !is_valid_provider_env_name(trimmed)
        })
    }

    pub(super) fn add_env_row(
        &mut self,
        target: EnvEditorTarget,
        preset_name: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        let name = preset_name.unwrap_or("").to_string();

        if !name.is_empty()
            && self.env_list(target).is_some_and(|list| {
                list.rows
                    .iter()
                    .any(|row| row.name_input.read(cx).text().trim() == name)
            })
        {
            return;
        }

        self.push_new_env_row(target, name, String::new(), preset_name.is_some(), cx);
        cx.notify();
    }

    pub(super) fn set_selected_env_preset_index(
        &mut self,
        target: EnvEditorTarget,
        index: usize,
        cx: &mut Context<Self>,
    ) {
        if let Some(list) = self.env_list_mut(target)
            && list.selected_preset_index != index
        {
            list.selected_preset_index = index;
            cx.notify();
        }
    }

    pub(super) fn add_selected_env_preset(
        &mut self,
        target: EnvEditorTarget,
        cx: &mut Context<Self>,
    ) {
        let (Some(selected_index), Some(presets)) = (
            self.env_list(target).map(|l| l.selected_preset_index),
            self.env_presets(target),
        ) else {
            return;
        };

        let Some(&preset_key) = presets.get(selected_index).or_else(|| presets.first()) else {
            return;
        };

        self.add_env_row(target, Some(preset_key), cx);

        let existing_names: HashSet<String> = self
            .env_list(target)
            .map(|list| {
                list.rows
                    .iter()
                    .map(|row| row.name_input.read(cx).text().trim().to_string())
                    .collect()
            })
            .unwrap_or_default();

        let next_index = (1..=presets.len())
            .map(|offset| (selected_index + offset) % presets.len())
            .find(|&idx| !existing_names.contains(presets[idx]))
            .unwrap_or(selected_index);
        self.set_selected_env_preset_index(target, next_index, cx);
    }

    fn mutate_env_row(
        &mut self,
        target: EnvEditorTarget,
        row_id: &str,
        save: bool,
        cx: &mut Context<Self>,
        mutate: impl FnOnce(&mut EnvRowDraft, &mut App) -> bool,
    ) {
        if let Some(row) = self.find_env_row_mut(target, row_id)
            && mutate(row, cx)
        {
            if save {
                self.save_discrete_env_change(target, cx);
            } else {
                cx.notify();
            }
        }
    }

    pub(super) fn set_env_row_unset(
        &mut self,
        target: EnvEditorTarget,
        row_id: &str,
        unset: bool,
        cx: &mut Context<Self>,
    ) {
        self.mutate_env_row(target, row_id, true, cx, |row, cx| {
            if row.unset == unset {
                return false;
            }

            row.unset = unset;

            if unset {
                row.sensitive = false;
                row.redacted = false;
                row.revealed = false;
            }

            row.sync_value_input(None, cx);

            true
        });
    }

    pub(super) fn open_paste_env_modal(&mut self, target: EnvEditorTarget, cx: &mut Context<Self>) {
        let placeholder = tr!(cx, "providers_page.paste_env_placeholder");

        let textarea = cx.new(|cx| {
            TextAreaView::new(cx)
                .min_lines(6)
                .max_lines(12)
                .placeholder(placeholder)
        });

        let sub = cx.subscribe(&textarea, |this, _area, event, cx| {
            if let TextInputEvent::Changed(text) = event {
                this.schedule_paste_env_parse(text.to_string(), cx);
            }
        });

        self.submodal = Some(ProvidersSubmodal::PasteEnv(PasteEnvDialog {
            target,
            textarea,
            parse_seq: 0,
            parsed_seq: 0,
            parsed: Vec::new(),
            secret_count: 0,
            parse_task: None,
            _sub: sub,
        }));

        cx.notify();
    }

    fn schedule_paste_env_parse(&mut self, raw: String, cx: &mut Context<Self>) {
        let Some(ProvidersSubmodal::PasteEnv(dialog)) = &mut self.submodal else {
            return;
        };

        dialog.parse_seq = dialog.parse_seq.wrapping_add(1);
        let seq = dialog.parse_seq;

        if raw.trim().is_empty() {
            let changed = !dialog.parsed.is_empty()
                || dialog.secret_count != 0
                || dialog.parsed_seq != seq
                || dialog.parse_task.is_some();
            dialog.parsed.clear();
            dialog.secret_count = 0;
            dialog.parsed_seq = seq;
            dialog.parse_task = None;

            if changed {
                cx.notify();
            }

            return;
        }

        let task = cx.spawn(async move |this, cx| {
            let (parsed, secret_count) = cx
                .background_spawn(async move {
                    let parsed = parse_dotenv(&raw);
                    let secret_count = parsed
                        .iter()
                        .filter(|(name, _)| is_sensitive_env_name(name))
                        .count();
                    (parsed, secret_count)
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                let Some(ProvidersSubmodal::PasteEnv(dialog)) = &mut this.submodal else {
                    return;
                };
                if dialog.parse_seq != seq {
                    return;
                }

                dialog.parsed = parsed;
                dialog.secret_count = secret_count;
                dialog.parsed_seq = seq;
                dialog.parse_task = None;
                cx.notify();
            });
        });
        dialog.parse_task = Some(task);
    }

    pub(super) fn import_pasted_env(&mut self, cx: &mut Context<Self>) {
        let Some(ProvidersSubmodal::PasteEnv(dialog)) = self.submodal.take() else {
            return;
        };

        let target = dialog.target;

        if dialog.parsed_seq == dialog.parse_seq {
            self.apply_parsed_dotenv_entries(target, dialog.parsed, cx);
        } else {
            let raw = dialog.textarea.read(cx).text().to_string();
            self.apply_dotenv_text(target, &raw, cx);
        }
    }

    pub(super) fn apply_dotenv_text(
        &mut self,
        target: EnvEditorTarget,
        raw: &str,
        cx: &mut Context<Self>,
    ) {
        self.apply_parsed_dotenv_entries(target, parse_dotenv(raw), cx);
    }

    fn apply_parsed_dotenv_entries(
        &mut self,
        target: EnvEditorTarget,
        parsed: Vec<(String, String)>,
        cx: &mut Context<Self>,
    ) {
        if parsed.is_empty() {
            cx.notify();
            return;
        }

        for (name, value) in parsed {
            let sensitive = is_sensitive_env_name(&name);

            let updated_existing = self
                .env_list_mut(target)
                .and_then(|list| {
                    list.rows
                        .iter_mut()
                        .find(|row| row.name_input.read(cx).text().trim() == name)
                })
                .map(|row| {
                    row.enabled = true;
                    row.unset = false;
                    row.sensitive = row.sensitive || sensitive;
                    row.redacted = false;
                    row.sync_value_input(Some(&value), cx);
                })
                .is_some();

            if !updated_existing {
                self.push_new_env_row(target, name, value, false, cx);
            }
        }

        self.save_discrete_env_change(target, cx);
    }

    pub(super) fn render_global_env_detail(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();

        let header = div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .w_full()
            .pb(px(14.0))
            .border_b_1()
            .border_color(theme.border_subtle)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .min_w_0()
                    .child(
                        Icon::new(IconName::KeyRound)
                            .size(px(18.0))
                            .color(theme.accent),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(px(16.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.fg_primary)
                            .child(tr!(cx, "providers_page.global_env")),
                    ),
            );

        div()
            .flex()
            .flex_col()
            .gap(px(16.0))
            .w_full()
            .child(header)
            .child(Banner::new(
                UiTone::Neutral,
                tr!(cx, "providers_page.global_env_precedence"),
            ))
            .child(self.render_env_section(EnvEditorTarget::Global, cx))
            .into_any_element()
    }

    pub(super) fn render_env_section(
        &self,
        target: EnvEditorTarget,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();

        let (Some(list), Some(presets)) = (self.env_list(target), self.env_presets(target)) else {
            return div().into_any_element();
        };

        let rows = list.rows.as_slice();
        let selected_preset_index = list.selected_preset_index;

        let active_global_names: HashSet<String> = if target == EnvEditorTarget::Provider {
            self.store
                .read(cx)
                .global_env()
                .iter()
                .filter(|entry| entry.enabled && !entry.name.trim().is_empty())
                .map(|entry| entry.name.trim().to_string())
                .collect()
        } else {
            HashSet::new()
        };

        let mut name_counts: HashMap<String, usize> = HashMap::new();

        for row in rows {
            let trimmed = row.name_input.read(cx).text().trim();
            if !trimmed.is_empty() {
                *name_counts.entry(trimmed.to_string()).or_insert(0) += 1;
            }
        }

        let header_actions = div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .child(
                Button::new(
                    format!("env-paste-btn-{target:?}"),
                    tr!(cx, "providers_page.env_paste"),
                )
                .size(UiSize::Xs)
                .secondary()
                .icon(IconName::FileText)
                .on_click(cx.listener(move |this, _event, _window, cx| {
                    this.open_paste_env_modal(target, cx);
                })),
            )
            .child(
                Button::new(
                    format!("env-add-btn-{target:?}"),
                    tr!(cx, "providers_page.env_add"),
                )
                .size(UiSize::Xs)
                .secondary()
                .icon(IconName::Plus)
                .on_click(cx.listener(move |this, _event, _window, cx| {
                    this.add_env_row(target, None, cx);
                })),
            )
            .into_any_element();

        let presets_row = (!presets.is_empty()).then(|| {
            let clamped = selected_preset_index.min(presets.len().saturating_sub(1));
            let selected_already_added = name_counts.contains_key(presets[clamped]);
            let added_label = tr!(cx, "providers_page.env_preset_added");

            let preset_options: Vec<SelectOption> = presets
                .iter()
                .map(|&key| {
                    let opt = SelectOption::new(key);

                    if name_counts.contains_key(key) {
                        opt.trailing_mono(added_label.clone())
                    } else {
                        opt
                    }
                })
                .collect();

            let preset_add_debug = format!("env-preset-add-{target:?}");

            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(theme.fg_muted)
                        .child(tr!(cx, "providers_page.env_quick_add")),
                )
                .child(
                    Select::auto(
                        format!("env-preset-select-{target:?}"),
                        preset_options,
                        clamped,
                    )
                    .align(SelectAlign::Left)
                    .min_width(px(240.0))
                    .menu_width(px(300.0))
                    .priority(PROVIDERS_SELECT_PRIORITY)
                    .on_select(cx.listener(
                        move |this, &index: &usize, _window, cx| {
                            this.set_selected_env_preset_index(target, index, cx);
                        },
                    )),
                )
                .child(
                    div()
                        .debug_selector(move || preset_add_debug.clone())
                        .child(
                            IconButton::new(
                                SharedString::from(format!("env-preset-add-btn-{target:?}")),
                                IconName::Plus,
                            )
                            .size(UiSize::Md)
                            .secondary()
                            .rounded_full()
                            .disabled(selected_already_added)
                            .on_click(cx.listener(
                                move |this, _event, _window, cx| {
                                    dismiss_active_select(cx);
                                    this.add_selected_env_preset(target, cx);
                                },
                            )),
                        ),
                )
                .into_any_element()
        });

        let table: AnyElement = if rows.is_empty() {
            note_box(tr!(cx, "providers_page.env_empty"), false, false, theme)
        } else {
            let header_debug = format!("env-table-header-{target:?}");

            let table_header = div()
                .debug_selector(move || header_debug.clone())
                .flex()
                .items_center()
                .gap(px(6.0))
                .w_full()
                .px(px(10.0))
                .py(px(6.0))
                .rounded_t(px(9.0))
                .bg(theme.bg_canvas)
                .border_b_1()
                .border_color(theme.border_subtle)
                .text_size(px(11.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.fg_muted)
                .child(div().w(px(16.0)).flex_shrink_0())
                .child(
                    div()
                        .w(px(92.0))
                        .flex_shrink_0()
                        .child(tr!(cx, "providers_page.env_col_type")),
                )
                .child(
                    div()
                        .w(px(164.0))
                        .flex_shrink_0()
                        .child(tr!(cx, "providers_page.env_col_name")),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(tr!(cx, "providers_page.env_col_value")),
                )
                .child(div().w(px(54.0)).flex_shrink_0());

            let mut list_el = div()
                .flex()
                .flex_col()
                .w_full()
                .rounded(px(10.0))
                .border_1()
                .border_color(theme.border_subtle)
                .bg(theme.bg_panel)
                .child(table_header);

            let set_label = tr!(cx, "providers_page.env_mode_set");
            let unset_label = tr!(cx, "providers_page.env_mode_unset");
            let set_desc = tr!(cx, "providers_page.env_mode_set_desc");
            let unset_desc = tr!(cx, "providers_page.env_mode_unset_desc");

            for (index, row) in rows.iter().enumerate() {
                let row_id = row.id.clone();
                let name_text = row.name_input.read(cx).text().trim().to_string();
                let invalid_name = !name_text.is_empty() && !is_valid_provider_env_name(&name_text);
                let duplicate_name =
                    !name_text.is_empty() && name_counts.get(&name_text).copied().unwrap_or(0) > 1;
                let overrides_global = target == EnvEditorTarget::Provider
                    && !name_text.is_empty()
                    && active_global_names.contains(&name_text);
                let has_typed_value = !row.value_input.read(cx).text().is_empty();

                let mut meta_badges = div().flex().items_center().gap(px(6.0));
                let mut has_meta = false;

                for (active, label, tone) in [
                    (
                        invalid_name,
                        tr!(cx, "providers_page.env_invalid_name"),
                        UiTone::Danger,
                    ),
                    (
                        duplicate_name,
                        tr!(cx, "providers_page.env_duplicate_name"),
                        UiTone::Warn,
                    ),
                    (
                        overrides_global,
                        tr!(cx, "providers_page.env_overrides_global"),
                        UiTone::Accent,
                    ),
                ] {
                    if active {
                        has_meta = true;
                        meta_badges = meta_badges.child(Badge::new(label).tone(tone));
                    }
                }

                let type_options = vec![
                    SelectOption::with_description(set_label.clone(), set_desc.clone()),
                    SelectOption::with_description(unset_label.clone(), unset_desc.clone()),
                ];
                let id_enable = row_id.clone();
                let id_type = row_id.clone();
                let id_secret = row_id.clone();
                let id_reveal = row_id.clone();
                let id_remove = row_id.clone();
                let dbg_checkbox = format!("env-checkbox-row-{index}");
                let dbg_type = format!("env-type-row-{index}");
                let dbg_name = format!("env-name-row-{index}");

                let mut controls_row = div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .w_full()
                    .child(
                        div()
                            .debug_selector(move || dbg_checkbox.clone())
                            .flex_shrink_0()
                            .child(
                                Checkbox::new(
                                    SharedString::from(format!("env-enabled-{row_id}")),
                                    row.enabled,
                                )
                                .on_toggle(cx.listener(
                                    move |this, &checked: &bool, _window, cx| {
                                        this.mutate_env_row(
                                            target,
                                            &id_enable,
                                            true,
                                            cx,
                                            |row, _| {
                                                row.enabled = checked;
                                                true
                                            },
                                        );
                                    },
                                )),
                            ),
                    )
                    .child(
                        div()
                            .debug_selector(move || dbg_type.clone())
                            .w(px(92.0))
                            .flex_shrink_0()
                            .child(
                                Select::auto(
                                    SharedString::from(format!("env-type-{row_id}")),
                                    type_options,
                                    usize::from(row.unset),
                                )
                                .align(SelectAlign::Left)
                                .min_width(px(92.0))
                                .menu_width(px(236.0))
                                .priority(PROVIDERS_SELECT_PRIORITY)
                                .on_select(cx.listener(
                                    move |this, &selected: &usize, _window, cx| {
                                        this.set_env_row_unset(target, &id_type, selected == 1, cx);
                                    },
                                )),
                            ),
                    )
                    .child(
                        div()
                            .debug_selector(move || dbg_name.clone())
                            .w(px(164.0))
                            .flex_shrink_0()
                            .child(row.name_input.clone()),
                    )
                    .child(div().flex_1().min_w_0().child(row.value_input.clone()))
                    .child(
                        IconButton::new(
                            SharedString::from(format!("env-secret-{row_id}")),
                            IconName::Lock,
                        )
                        .size(UiSize::Xs)
                        .ghost()
                        .selected(row.sensitive)
                        .disabled(row.unset)
                        .on_click(cx.listener(
                            move |this, _event, _window, cx| {
                                this.mutate_env_row(target, &id_secret, true, cx, |row, cx| {
                                    if row.unset {
                                        return false;
                                    }

                                    row.sensitive = !row.sensitive;

                                    if !row.sensitive {
                                        row.redacted = false;
                                        row.revealed = false;
                                    }

                                    row.sync_value_input(None, cx);

                                    true
                                });
                            },
                        )),
                    );

                if row.sensitive && !row.unset && has_typed_value {
                    controls_row = controls_row.child(
                        IconButton::new(
                            SharedString::from(format!("env-reveal-{row_id}")),
                            if row.revealed {
                                IconName::EyeOff
                            } else {
                                IconName::Eye
                            },
                        )
                        .size(UiSize::Xs)
                        .ghost()
                        .on_click(cx.listener(
                            move |this, _event, _window, cx| {
                                this.mutate_env_row(target, &id_reveal, false, cx, |row, cx| {
                                    if !row.sensitive || row.unset {
                                        return false;
                                    }
                                    row.revealed = !row.revealed;
                                    row.sync_value_input(None, cx);
                                    true
                                });
                            },
                        )),
                    );
                }

                controls_row = controls_row.child(
                    IconButton::new(
                        SharedString::from(format!("env-delete-{row_id}")),
                        IconName::Trash,
                    )
                    .size(UiSize::Xs)
                    .ghost()
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        dismiss_active_select(cx);
                        if let Some(list) = this.env_list_mut(target) {
                            list.rows.retain(|row| row.id != id_remove);
                        }
                        this.save_discrete_env_change(target, cx);
                    })),
                );

                let mut row_container = div()
                    .flex()
                    .flex_col()
                    .gap(px(5.0))
                    .px(px(10.0))
                    .py(px(8.0))
                    .child(controls_row);

                if has_meta {
                    row_container = row_container.child(div().pl(px(22.0)).child(meta_badges));
                }
                if index > 0 {
                    row_container = row_container.border_t_1().border_color(theme.border_subtle);
                }

                list_el = list_el.child(row_container);
            }

            list_el.into_any_element()
        };

        section_block(
            tr!(cx, "providers_page.section_env"),
            Some(header_actions),
            div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .w_full()
                .when_some(presets_row, |el, row| el.child(row))
                .child(table),
            theme,
        )
    }

    pub(super) fn render_paste_env_modal(
        &self,
        dialog: &PasteEnvDialog,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let total = dialog.parsed.len();
        let parse_pending = dialog.parsed_seq != dialog.parse_seq;

        let body = div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .w_full()
            .child(dialog.textarea.clone())
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(theme.fg_muted)
                    .child(tr!(
                        cx,
                        "providers_page.paste_env_detected",
                        count = total,
                        secrets = dialog.secret_count
                    )),
            );

        self.submodal_dialog(
            "paste-dotenv-modal",
            px(520.0),
            tr!(cx, "providers_page.paste_env_title"),
            cx,
        )
        .subtitle(tr!(cx, "providers_page.paste_env_subtitle"))
        .body(body)
        .footer(ModalFooter::new(
            self.submodal_cancel_button("paste-env-cancel", cx),
            Button::new(
                "paste-env-import",
                tr!(cx, "providers_page.paste_env_import"),
            )
            .size(UiSize::Md)
            .primary()
            .disabled(total == 0 || parse_pending)
            .on_click(cx.listener(|this, _event, _window, cx| {
                this.import_pasted_env(cx);
            })),
        ))
        .into_any_element()
    }
}
