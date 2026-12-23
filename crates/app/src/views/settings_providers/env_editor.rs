//! Per-provider and global environment variable table editor and `.env` paste modal.

use std::collections::{HashMap, HashSet};

use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, App, AppContext, Context, Entity, FontWeight, InteractiveElement, IntoElement,
    ParentElement, SharedString, Styled, Subscription, Task, div, px,
};
use nmd_chat::provider_ops::{is_sensitive_env_name, parse_dotenv};
use nmd_i18n::tr;
use nmd_storage::provider::{ProviderEnvVar, is_valid_provider_env_name};
use nmd_ui::{
    ActiveTheme, Badge, Banner, Button, Checkbox, Disableable, Icon, IconButton, IconName,
    ModalDialog, Select, SelectAlign, SelectOption, Selectable, TextAreaView, TextInputEvent,
    TextInputView, ToastTone, UiSize, UiTone,
};
use uuid::Uuid;

use super::helpers::quick_add_env_presets;
use super::{
    ActiveSelectMenu, PROVIDERS_SELECT_PRIORITY, PROVIDERS_SUBMODAL_PRIORITY,
    ProvidersSettingsPanel, ProvidersSubmodal,
};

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
        let name_placeholder = tr!(cx, "providers_page.env_name_placeholder");

        let value_placeholder = if unset {
            tr!(cx, "providers_page.env_unset_placeholder")
        } else if redacted {
            tr!(cx, "providers_page.env_redacted_placeholder")
        } else {
            tr!(cx, "providers_page.env_value_placeholder")
        };

        let name_input = cx.new(|cx| {
            TextInputView::new(cx)
                .rounded_rect()
                .placeholder(name_placeholder)
                .value(&entry.name)
        });

        let value_input = cx.new(|cx| {
            TextInputView::new(cx)
                .rounded_rect()
                .placeholder(value_placeholder)
                .value(&entry.value)
                .masked(entry.sensitive && !unset)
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

                    let masked = !row.revealed;
                    let val_entity = row.value_input.clone();

                    val_entity.update(cx, |input, cx| input.set_masked(masked, cx));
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
            sensitive: entry.sensitive && !unset,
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

                let redacted = if row.sensitive && !row.unset && value.is_empty() && row.redacted {
                    Some(true)
                } else {
                    None
                };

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
        let placeholder_redacted = tr!(cx, "providers_page.env_redacted_placeholder");

        for row in rows {
            let Some(saved_entry) = saved.iter().find(|entry| entry.id == row.id) else {
                continue;
            };

            if saved_entry.redacted == Some(true) {
                row.redacted = true;
                row.revealed = false;

                let val_input = row.value_input.clone();

                val_input.update(cx, |input, cx| {
                    input.set_value("", cx);
                    input.set_masked(true, cx);
                    input.set_placeholder(placeholder_redacted.clone(), cx);
                });
            }
        }
    }

    pub(super) fn persist_global_env_in_app(
        &mut self,
        panel: Option<gpui::WeakEntity<Self>>,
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
            Err(error) => {
                if show_errors {
                    overlays.update(cx, |overlays, cx| {
                        let title = tr!(cx, "providers_page.toast_error");
                        let detail = Some(SharedString::from(error.to_string()));

                        overlays.push_toast(ToastTone::Error, title, detail, cx);
                    });
                }
            }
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

        let weak = cx.weak_entity();

        match target {
            EnvEditorTarget::Provider => {
                let Some(mut config) = self.provider_draft.as_ref().map(|draft| draft.base.clone())
                else {
                    return;
                };

                if let Some(draft) = &self.provider_draft {
                    config.env = self.materialize_env_rows(&draft.env.rows, cx);
                }

                if let Some(draft) = &mut self.provider_draft {
                    draft.env.dirty = false;

                    draft.bump_preview_rev();
                }

                self.persist_provider_config_in_app(Some(weak), config, true, true, cx);
            }
            EnvEditorTarget::Global => {
                let entries = self.materialize_env_rows(&self.global_env_draft.env.rows, cx);

                self.global_env_draft.env.dirty = false;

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
        let sensitive = is_sensitive_env_name(&name);

        if !name.is_empty()
            && self.env_list(target).is_some_and(|list| {
                list.rows
                    .iter()
                    .any(|row| row.name_input.read(cx).text().trim() == name)
            })
        {
            return;
        }

        let entry = ProviderEnvVar {
            id: format!("env-{}", Uuid::new_v4()),
            name,
            value: String::new(),
            enabled: true,
            sensitive,
            unset: None,
            redacted: None,
        };

        let row = self.create_env_row_draft(&entry, target, cx);

        if let Some(list) = self.env_list_mut(target) {
            list.rows.push(row);

            if preset_name.is_some() {
                list.dirty = true;
            }
        }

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
        let Some(selected_index) = self.env_list(target).map(|l| l.selected_preset_index) else {
            return;
        };

        let presets = match target {
            EnvEditorTarget::Provider => {
                let Some(draft) = &self.provider_draft else {
                    return;
                };

                quick_add_env_presets(Some(draft.base.kind()))
            }
            EnvEditorTarget::Global => quick_add_env_presets(None),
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

    pub(super) fn remove_env_row(
        &mut self,
        target: EnvEditorTarget,
        row_id: &str,
        cx: &mut Context<Self>,
    ) {
        if self.active_select == Some(ActiveSelectMenu::EnvRowType(target, row_id.to_string())) {
            self.active_select = None;
        }

        if let Some(list) = self.env_list_mut(target) {
            list.rows.retain(|row| row.id != row_id);
        }

        self.save_discrete_env_change(target, cx);
    }

    pub(super) fn toggle_env_row_enabled(
        &mut self,
        target: EnvEditorTarget,
        row_id: &str,
        checked: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some(row) = self.find_env_row_mut(target, row_id) {
            row.enabled = checked;

            self.save_discrete_env_change(target, cx);
        }
    }

    pub(super) fn set_env_row_unset(
        &mut self,
        target: EnvEditorTarget,
        row_id: &str,
        unset: bool,
        cx: &mut Context<Self>,
    ) {
        let placeholder_unset = tr!(cx, "providers_page.env_unset_placeholder");
        let placeholder_value = tr!(cx, "providers_page.env_value_placeholder");

        if let Some(row) = self.find_env_row_mut(target, row_id) {
            if row.unset == unset {
                return;
            }

            row.unset = unset;

            if row.unset {
                row.sensitive = false;
                row.redacted = false;
                row.revealed = false;
            }

            let is_unset = row.unset;
            let is_masked = row.sensitive && !row.unset && !row.revealed;
            let val_input = row.value_input.clone();

            val_input.update(cx, |input, cx| {
                input.set_disabled(is_unset, cx);
                input.set_masked(is_masked, cx);

                input.set_placeholder(
                    if is_unset {
                        placeholder_unset
                    } else {
                        placeholder_value
                    },
                    cx,
                );
            });

            self.save_discrete_env_change(target, cx);
        }
    }

    pub(super) fn toggle_env_row_sensitive(
        &mut self,
        target: EnvEditorTarget,
        row_id: &str,
        cx: &mut Context<Self>,
    ) {
        let placeholder_redacted = tr!(cx, "providers_page.env_redacted_placeholder");
        let placeholder_value = tr!(cx, "providers_page.env_value_placeholder");

        if let Some(row) = self.find_env_row_mut(target, row_id) {
            if row.unset {
                return;
            }

            row.sensitive = !row.sensitive;

            if !row.sensitive {
                row.redacted = false;
                row.revealed = false;
            }

            let is_masked = row.sensitive && !row.revealed;
            let show_redacted_ph = row.sensitive && row.redacted;
            let val_input = row.value_input.clone();

            val_input.update(cx, |input, cx| {
                input.set_masked(is_masked, cx);

                input.set_placeholder(
                    if show_redacted_ph {
                        placeholder_redacted
                    } else {
                        placeholder_value
                    },
                    cx,
                );
            });

            self.save_discrete_env_change(target, cx);
        }
    }

    pub(super) fn toggle_env_row_reveal(
        &mut self,
        target: EnvEditorTarget,
        row_id: &str,
        cx: &mut Context<Self>,
    ) {
        if let Some(row) = self.find_env_row_mut(target, row_id) {
            if !row.sensitive || row.unset {
                return;
            }

            row.revealed = !row.revealed;

            let is_masked = !row.revealed;
            let val_input = row.value_input.clone();

            val_input.update(cx, |input, cx| input.set_masked(is_masked, cx));

            cx.notify();
        }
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
                .background_executor()
                .spawn(async move {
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

            let existing_input = self.env_list_mut(target).and_then(|list| {
                list.rows
                    .iter_mut()
                    .find(|row| row.name_input.read(cx).text().trim() == name)
                    .map(|row| {
                        row.enabled = true;
                        row.unset = false;
                        row.sensitive = row.sensitive || sensitive;
                        row.redacted = false;

                        (row.value_input.clone(), row.sensitive && !row.revealed)
                    })
            });

            if let Some((val_input, is_masked)) = existing_input {
                val_input.update(cx, |input, cx| {
                    input.set_disabled(false, cx);
                    input.set_masked(is_masked, cx);
                    input.set_value(value, cx);
                });
            } else {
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
                }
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

        let (rows, presets, selected_preset_index): (&[EnvRowDraft], &[&str], usize) = match target
        {
            EnvEditorTarget::Provider => {
                let Some(draft) = &self.provider_draft else {
                    return div().into_any_element();
                };

                (
                    draft.env.rows.as_slice(),
                    quick_add_env_presets(Some(draft.base.kind())),
                    draft.env.selected_preset_index,
                )
            }
            EnvEditorTarget::Global => (
                self.global_env_draft.env.rows.as_slice(),
                quick_add_env_presets(None),
                self.global_env_draft.env.selected_preset_index,
            ),
        };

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
            let trimmed = row.name_input.read(cx).text().trim().to_string();

            if !trimmed.is_empty() {
                *name_counts.entry(trimmed).or_insert(0) += 1;
            }
        }

        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .w_full()
            .child(
                div()
                    .text_size(px(12.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.fg_primary)
                    .child(tr!(cx, "providers_page.section_env")),
            )
            .child(
                div()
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
                        .on_click(cx.listener(
                            move |this, _event, _window, cx| {
                                this.open_paste_env_modal(target, cx);
                            },
                        )),
                    )
                    .child(
                        Button::new(
                            format!("env-add-btn-{target:?}"),
                            tr!(cx, "providers_page.env_add"),
                        )
                        .size(UiSize::Xs)
                        .secondary()
                        .icon(IconName::Plus)
                        .on_click(cx.listener(
                            move |this, _event, _window, cx| {
                                this.add_env_row(target, None, cx);
                            },
                        )),
                    ),
            );

        let presets_row: Option<AnyElement> = if presets.is_empty() {
            None
        } else {
            let clamped_preset_index = selected_preset_index.min(presets.len().saturating_sub(1));
            let selected_preset_key = presets[clamped_preset_index];
            let selected_already_added = name_counts.contains_key(selected_preset_key);
            let added_label = tr!(cx, "providers_page.env_preset_added");

            let preset_options: Vec<SelectOption> = presets
                .iter()
                .map(|&preset_key| {
                    let opt = SelectOption::new(preset_key);

                    if name_counts.contains_key(preset_key) {
                        opt.trailing_mono(added_label.clone())
                    } else {
                        opt
                    }
                })
                .collect();

            let preset_select_open =
                self.active_select == Some(ActiveSelectMenu::EnvPreset(target));

            let preset_add_debug = format!("env-preset-add-{target:?}");

            Some(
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
                        Select::new(
                            format!("env-preset-select-{target:?}"),
                            preset_options,
                            clamped_preset_index,
                            preset_select_open,
                        )
                        .align(SelectAlign::Left)
                        .min_width(px(240.0))
                        .menu_width(px(300.0))
                        .priority(PROVIDERS_SELECT_PRIORITY)
                        .on_open_change(cx.listener(move |this, &open: &bool, _window, cx| {
                            this.set_active_select(
                                open.then_some(ActiveSelectMenu::EnvPreset(target)),
                                cx,
                            );
                        }))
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
                                        this.active_select = None;

                                        this.add_selected_env_preset(target, cx);
                                    },
                                )),
                            ),
                    )
                    .into_any_element(),
            )
        };

        let table: AnyElement = if rows.is_empty() {
            div()
                .w_full()
                .px(px(14.0))
                .py(px(14.0))
                .rounded(px(10.0))
                .border_1()
                .border_color(theme.border_subtle)
                .bg(theme.bg_canvas)
                .text_size(px(12.0))
                .text_color(theme.fg_muted)
                .child(tr!(cx, "providers_page.env_empty"))
                .into_any_element()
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

            let mut list = div()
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

                let id_enable = row_id.clone();
                let id_type_open = row_id.clone();
                let id_type_select = row_id.clone();
                let id_secret = row_id.clone();
                let id_reveal = row_id.clone();
                let id_remove = row_id.clone();

                let type_select_open = self.active_select
                    == Some(ActiveSelectMenu::EnvRowType(target, row_id.clone()));

                let type_options = vec![
                    SelectOption::with_description(set_label.clone(), set_desc.clone()),
                    SelectOption::with_description(unset_label.clone(), unset_desc.clone()),
                ];

                let mut meta_badges = div().flex().items_center().gap(px(6.0));
                let mut has_meta = false;

                if invalid_name {
                    has_meta = true;

                    meta_badges = meta_badges.child(
                        Badge::new(tr!(cx, "providers_page.env_invalid_name")).tone(UiTone::Danger),
                    );
                }

                if duplicate_name {
                    has_meta = true;

                    meta_badges = meta_badges.child(
                        Badge::new(tr!(cx, "providers_page.env_duplicate_name")).tone(UiTone::Warn),
                    );
                }

                if overrides_global {
                    has_meta = true;

                    meta_badges = meta_badges.child(
                        Badge::new(tr!(cx, "providers_page.env_overrides_global"))
                            .tone(UiTone::Accent),
                    );
                }

                let id_checkbox_debug = format!("env-checkbox-row-{index}");
                let id_type_debug = format!("env-type-row-{index}");
                let id_name_debug = format!("env-name-row-{index}");

                let mut controls_row = div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .w_full()
                    .child(
                        div()
                            .debug_selector(move || id_checkbox_debug.clone())
                            .flex_shrink_0()
                            .child(
                                Checkbox::new(
                                    SharedString::from(format!("env-enabled-{row_id}")),
                                    row.enabled,
                                )
                                .on_toggle(cx.listener(
                                    move |this, &checked: &bool, _window, cx| {
                                        this.toggle_env_row_enabled(
                                            target, &id_enable, checked, cx,
                                        );
                                    },
                                )),
                            ),
                    )
                    .child(
                        div()
                            .debug_selector(move || id_type_debug.clone())
                            .w(px(92.0))
                            .flex_shrink_0()
                            .child(
                                Select::new(
                                    SharedString::from(format!("env-type-{row_id}")),
                                    type_options,
                                    usize::from(row.unset),
                                    type_select_open,
                                )
                                .align(SelectAlign::Left)
                                .min_width(px(92.0))
                                .menu_width(px(236.0))
                                .priority(PROVIDERS_SELECT_PRIORITY)
                                .on_open_change(cx.listener(
                                    move |this, &open: &bool, _window, cx| {
                                        this.set_active_select(
                                            open.then(|| {
                                                ActiveSelectMenu::EnvRowType(
                                                    target,
                                                    id_type_open.clone(),
                                                )
                                            }),
                                            cx,
                                        );
                                    },
                                ))
                                .on_select(cx.listener(
                                    move |this, &selected: &usize, _window, cx| {
                                        this.set_env_row_unset(
                                            target,
                                            &id_type_select,
                                            selected == 1,
                                            cx,
                                        );
                                    },
                                )),
                            ),
                    )
                    .child(
                        div()
                            .debug_selector(move || id_name_debug.clone())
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
                                this.toggle_env_row_sensitive(target, &id_secret, cx);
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
                                this.toggle_env_row_reveal(target, &id_reveal, cx);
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
                        this.remove_env_row(target, &id_remove, cx);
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

                list = list.child(row_container);
            }

            list.into_any_element()
        };

        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .w_full()
            .child(header)
            .when_some(presets_row, |el, row| el.child(row))
            .child(table)
            .into_any_element()
    }

    pub(super) fn render_paste_env_modal(
        &self,
        dialog: &PasteEnvDialog,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let total = dialog.parsed.len();
        let secrets = dialog.secret_count;
        let parse_pending = dialog.parsed_seq != dialog.parse_seq;

        let entity_close = cx.entity().clone();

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
                        secrets = secrets
                    )),
            );

        ModalDialog::new("paste-dotenv-modal")
            .width(px(520.0))
            .priority(PROVIDERS_SUBMODAL_PRIORITY)
            .title(tr!(cx, "providers_page.paste_env_title"))
            .subtitle(tr!(cx, "providers_page.paste_env_subtitle"))
            .body(body)
            .footer(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        Button::new("paste-env-cancel", tr!(cx, "common.cancel"))
                            .size(UiSize::Md)
                            .ghost()
                            .on_click(cx.listener(|this, _event, _window, cx| {
                                this.submodal = None;

                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new(
                            "paste-env-import",
                            tr!(cx, "providers_page.paste_env_import"),
                        )
                        .size(UiSize::Md)
                        .primary()
                        .disabled(total == 0 || parse_pending)
                        .on_click(cx.listener(
                            |this, _event, _window, cx| {
                                this.import_pasted_env(cx);
                            },
                        )),
                    ),
            )
            .on_close(move |_window, cx| {
                entity_close.update(cx, |this, cx| {
                    this.submodal = None;

                    cx.notify();
                });
            })
            .into_any_element()
    }
}
