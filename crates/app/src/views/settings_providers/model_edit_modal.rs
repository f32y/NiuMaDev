//! Model configuration and thought-level policy edit modal.

use gpui::{
    AnyElement, AppContext, Context, Entity, FontWeight, InteractiveElement, IntoElement,
    ParentElement, ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Subscription,
    div, px,
};
use nmd_i18n::tr;
use nmd_protocol::provider::ModelOptionDescriptor;
use nmd_storage::provider::{
    CustomModelEntry, ModelThoughtLevelSpec, ModelThoughtLevelsPolicy, ProviderModelSettings,
    STANDARD_THOUGHT_LEVELS, ThoughtLevelOption, format_thought_level_label,
};
use nmd_ui::{
    ActiveTheme, Button, Disableable, Divider, IconButton, IconName, ModalDialog, SegmentOption,
    SegmentedControl, Select, SelectAlign, SelectOption, TextInputEvent, TextInputView, UiSize,
};

use super::helpers::{extract_discovered_thought_levels, labeled_field, replace_slug_in_vec};
use super::models_section::ResolvedModelRow;
use super::{PROVIDERS_SUBMODAL_PRIORITY, ProvidersSettingsPanel, ProvidersSubmodal};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ModelThoughtPolicyMode {
    Inherit,
    Custom,
    Disabled,
}

impl ModelThoughtPolicyMode {
    const ALL: [Self; 3] = [Self::Inherit, Self::Custom, Self::Disabled];

    fn index(self) -> usize {
        match self {
            Self::Inherit => 0,
            Self::Custom => 1,
            Self::Disabled => 2,
        }
    }

    fn from_index(index: usize) -> Self {
        Self::ALL.get(index).copied().unwrap_or(Self::Inherit)
    }
}

pub(super) struct ModelEditDialog {
    editing_slug: Option<String>,
    pub(super) is_discovered: bool,
    preserved_options: Option<Vec<ModelOptionDescriptor>>,
    discovered_efforts: Vec<ThoughtLevelOption>,
    pub(super) name_input: Entity<TextInputView>,
    pub(super) slug_input: Entity<TextInputView>,
    thought_mode: ModelThoughtPolicyMode,
    pub(super) custom_levels: Vec<ThoughtLevelOption>,
    default_level: Option<String>,
    default_level_select_open: bool,
    custom_value_input: Entity<TextInputView>,
    custom_label_input: Entity<TextInputView>,
    custom_add_error: Option<SharedString>,
    pub(super) scroll_handle: ScrollHandle,
    pub(super) _subs: Vec<Subscription>,
}

impl ProvidersSettingsPanel {
    pub(super) fn open_model_edit_modal(
        &mut self,
        row: Option<&ResolvedModelRow>,
        cx: &mut Context<Self>,
    ) {
        let name_ph = tr!(cx, "providers_page.custom_model_name");
        let slug_ph = tr!(cx, "providers_page.custom_model_slug");
        let value_ph = tr!(cx, "providers_page.thought_custom_value_placeholder");
        let label_ph = tr!(cx, "providers_page.thought_custom_label_placeholder");

        let (editing_slug, is_discovered, preserved_options, name_val, slug_val) = match row {
            Some(existing) => (
                Some(existing.slug.clone()),
                existing.is_discovered,
                existing.options.clone(),
                existing.name.clone(),
                existing.slug.clone(),
            ),
            None => (None, false, None, String::new(), String::new()),
        };

        let discovered_efforts = extract_discovered_thought_levels(preserved_options.as_deref());

        let existing_spec = editing_slug.as_deref().and_then(|slug| {
            self.provider_draft
                .as_ref()
                .and_then(|draft| draft.base.models.as_ref())
                .and_then(|settings| settings.thought_level_spec(slug))
                .cloned()
        });

        let (thought_mode, custom_levels, default_level) = match existing_spec {
            Some(spec) => match spec.supported {
                ModelThoughtLevelsPolicy::Inherit => (
                    ModelThoughtPolicyMode::Inherit,
                    Vec::new(),
                    spec.default_level,
                ),
                ModelThoughtLevelsPolicy::Disabled => {
                    (ModelThoughtPolicyMode::Disabled, Vec::new(), None)
                }
                ModelThoughtLevelsPolicy::Custom { levels } => {
                    (ModelThoughtPolicyMode::Custom, levels, spec.default_level)
                }
            },
            None => (ModelThoughtPolicyMode::Inherit, Vec::new(), None),
        };

        let name_input = cx.new(|cx| {
            TextInputView::new(cx)
                .rounded_rect()
                .placeholder(name_ph)
                .value(name_val)
        });

        let slug_input = cx.new(|cx| {
            TextInputView::new(cx)
                .rounded_rect()
                .placeholder(slug_ph)
                .value(slug_val)
        });

        let custom_value_input =
            cx.new(|cx| TextInputView::new(cx).rounded_rect().placeholder(value_ph));

        let custom_label_input =
            cx.new(|cx| TextInputView::new(cx).rounded_rect().placeholder(label_ph));

        let sub_name = cx.subscribe(&name_input, |this, _input, event, cx| match event {
            TextInputEvent::Changed(_) => cx.notify(),
            TextInputEvent::Submit(_) => this.save_model_edit_modal(cx),
            TextInputEvent::Escape => {
                this.submodal = None;

                cx.notify();
            }
        });

        let sub_slug = cx.subscribe(&slug_input, |this, _input, event, cx| match event {
            TextInputEvent::Changed(_) => cx.notify(),
            TextInputEvent::Submit(_) => this.save_model_edit_modal(cx),
            TextInputEvent::Escape => {
                this.submodal = None;

                cx.notify();
            }
        });

        let sub_custom_val =
            cx.subscribe(&custom_value_input, |this, _input, event, cx| match event {
                TextInputEvent::Changed(_) => {
                    if let Some(ProvidersSubmodal::EditModel(dialog)) = &mut this.submodal {
                        dialog.custom_add_error = None;
                    }

                    cx.notify();
                }
                TextInputEvent::Submit(_) => this.add_model_edit_custom_level(cx),
                TextInputEvent::Escape => {
                    this.submodal = None;

                    cx.notify();
                }
            });

        let sub_custom_label =
            cx.subscribe(&custom_label_input, |this, _input, event, cx| match event {
                TextInputEvent::Changed(_) => cx.notify(),
                TextInputEvent::Submit(_) => this.add_model_edit_custom_level(cx),
                TextInputEvent::Escape => {
                    this.submodal = None;

                    cx.notify();
                }
            });

        self.submodal = Some(ProvidersSubmodal::EditModel(Box::new(ModelEditDialog {
            editing_slug,
            is_discovered,
            preserved_options,
            discovered_efforts,
            name_input,
            slug_input,
            thought_mode,
            custom_levels,
            default_level,
            default_level_select_open: false,
            custom_value_input,
            custom_label_input,
            custom_add_error: None,
            scroll_handle: ScrollHandle::new(),
            _subs: vec![sub_name, sub_slug, sub_custom_val, sub_custom_label],
        })));

        cx.notify();
    }

    pub(super) fn add_model_edit_custom_level(&mut self, cx: &mut Context<Self>) {
        let Some(ProvidersSubmodal::EditModel(dialog)) = &mut self.submodal else {
            return;
        };

        let raw_value = dialog.custom_value_input.read(cx).text().trim().to_string();
        let raw_label = dialog.custom_label_input.read(cx).text().trim().to_string();

        if raw_value.is_empty() {
            return;
        }

        if dialog
            .custom_levels
            .iter()
            .any(|existing| existing.value.eq_ignore_ascii_case(&raw_value))
        {
            dialog.custom_add_error = Some(tr!(cx, "providers_page.thought_custom_duplicate"));

            cx.notify();

            return;
        }

        dialog.custom_levels.push(ThoughtLevelOption {
            value: raw_value,
            label: (!raw_label.is_empty()).then_some(raw_label),
            description: None,
        });

        dialog.custom_add_error = None;

        dialog.custom_value_input.update(cx, |input, cx| {
            input.set_value("", cx);
        });

        dialog.custom_label_input.update(cx, |input, cx| {
            input.set_value("", cx);
        });

        cx.notify();
    }

    pub(super) fn save_model_edit_modal(&mut self, cx: &mut Context<Self>) {
        let extracted = match &self.submodal {
            Some(ProvidersSubmodal::EditModel(dialog)) => {
                let slug = dialog.slug_input.read(cx).text().trim().to_string();
                let name = dialog.name_input.read(cx).text().trim().to_string();

                let spec = match dialog.thought_mode {
                    ModelThoughtPolicyMode::Inherit => ModelThoughtLevelSpec {
                        supported: ModelThoughtLevelsPolicy::Inherit,
                        default_level: dialog
                            .default_level
                            .as_deref()
                            .map(str::trim)
                            .filter(|v| !v.is_empty())
                            .map(str::to_string),
                    },
                    ModelThoughtPolicyMode::Disabled => ModelThoughtLevelSpec {
                        supported: ModelThoughtLevelsPolicy::Disabled,
                        default_level: None,
                    },
                    ModelThoughtPolicyMode::Custom => {
                        if dialog.custom_levels.is_empty() {
                            return;
                        }

                        let default_level = dialog
                            .default_level
                            .as_deref()
                            .map(str::trim)
                            .filter(|val| {
                                !val.is_empty()
                                    && dialog.custom_levels.iter().any(|level| level.value == *val)
                            })
                            .map(str::to_string);

                        ModelThoughtLevelSpec {
                            supported: ModelThoughtLevelsPolicy::Custom {
                                levels: dialog.custom_levels.clone(),
                            },
                            default_level,
                        }
                    }
                };

                Some((
                    dialog.editing_slug.clone(),
                    dialog.is_discovered,
                    dialog.preserved_options.clone(),
                    slug,
                    name,
                    spec,
                ))
            }
            _ => None,
        };

        let Some((editing_slug, is_discovered, preserved_options, slug, name, thought_spec)) =
            extracted
        else {
            return;
        };

        if slug.is_empty() {
            return;
        }

        let entry = CustomModelEntry {
            slug: slug.clone(),
            name: (!name.is_empty()).then_some(name),
            options: preserved_options,
        };

        if let Some(draft) = &mut self.provider_draft {
            let settings = draft
                .base
                .models
                .get_or_insert_with(ProviderModelSettings::default);

            if let Some(old_slug) = editing_slug {
                settings.custom_models.retain(|item| item.slug != old_slug);

                if old_slug != slug {
                    if is_discovered && !settings.hidden_models.iter().any(|item| item == &old_slug)
                    {
                        settings.hidden_models.push(old_slug.clone());
                    }

                    replace_slug_in_vec(&mut settings.favorite_models, &old_slug, &slug);
                    replace_slug_in_vec(&mut settings.model_order, &old_slug, &slug);

                    if settings.default_model.as_deref() == Some(old_slug.as_str()) {
                        settings.default_model = Some(slug.clone());
                    }

                    settings.model_thought_specs.remove(&old_slug);
                }
            }

            if thought_spec.is_default() {
                settings.model_thought_specs.remove(&slug);
            } else {
                settings
                    .model_thought_specs
                    .insert(slug.clone(), thought_spec);
            }

            settings.hidden_models.retain(|item| item != &slug);
            settings.custom_models.retain(|item| item.slug != slug);
            settings.custom_models.push(entry);
        }

        self.submodal = None;

        self.save_discrete_provider_change(cx);
    }

    pub(super) fn render_model_edit_modal(
        &self,
        dialog: &ModelEditDialog,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let is_editing = dialog.editing_slug.is_some();
        let slug_valid = !dialog.slug_input.read(cx).text().trim().is_empty();

        let custom_levels_valid = dialog.thought_mode != ModelThoughtPolicyMode::Custom
            || !dialog.custom_levels.is_empty();

        let can_save = slug_valid && custom_levels_valid;
        let entity_close = cx.entity().clone();

        let title = if is_editing {
            tr!(cx, "providers_page.edit_model_title")
        } else {
            tr!(cx, "providers_page.add_custom_model")
        };

        let policy_control = SegmentedControl::new(
            "edit-model-thought-policy",
            vec![
                SegmentOption::text(tr!(cx, "providers_page.thought_policy_inherit")),
                SegmentOption::text(tr!(cx, "providers_page.thought_policy_custom")),
                SegmentOption::text(tr!(cx, "providers_page.thought_policy_disabled")),
            ],
            dialog.thought_mode.index(),
        )
        .on_select(cx.listener(|this, &idx: &usize, _window, cx| {
            if let Some(ProvidersSubmodal::EditModel(dialog)) = &mut this.submodal {
                let next_mode = ModelThoughtPolicyMode::from_index(idx);

                if dialog.thought_mode != next_mode {
                    dialog.thought_mode = next_mode;
                    dialog.default_level_select_open = false;
                    dialog.custom_add_error = None;

                    if next_mode == ModelThoughtPolicyMode::Custom
                        && dialog.custom_levels.is_empty()
                        && !dialog.discovered_efforts.is_empty()
                    {
                        dialog.custom_levels = dialog.discovered_efforts.clone();
                    }

                    cx.notify();
                }
            }
        }));

        let mut thought_section = div().flex().flex_col().gap(px(8.0)).w_full().child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .text_size(px(12.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.fg_primary)
                        .child(tr!(cx, "providers_page.model_thought_levels_label")),
                )
                .child(policy_control),
        );

        match dialog.thought_mode {
            ModelThoughtPolicyMode::Inherit => {
                if dialog.discovered_efforts.is_empty() {
                    thought_section = thought_section.child(
                        div()
                            .px(px(10.0))
                            .py(px(8.0))
                            .rounded(px(8.0))
                            .border_1()
                            .border_color(theme.border_subtle)
                            .bg(theme.bg_canvas)
                            .text_size(px(11.5))
                            .text_color(theme.fg_muted)
                            .child(tr!(cx, "providers_page.thought_inherit_empty")),
                    );
                } else {
                    let mut chips = div().flex().flex_wrap().gap(px(6.0)).w_full();

                    for level in &dialog.discovered_efforts {
                        chips = chips.child(
                            div()
                                .px(px(8.0))
                                .py(px(3.0))
                                .rounded(px(6.0))
                                .border_1()
                                .border_color(theme.border_subtle)
                                .bg(theme.bg_control)
                                .text_size(px(11.5))
                                .text_color(theme.fg_secondary)
                                .child(level.display_label()),
                        );
                    }

                    thought_section = thought_section.child(chips);
                }
            }
            ModelThoughtPolicyMode::Disabled => {
                thought_section = thought_section.child(
                    div()
                        .px(px(10.0))
                        .py(px(8.0))
                        .rounded(px(8.0))
                        .border_1()
                        .border_color(theme.border_subtle)
                        .bg(theme.bg_canvas)
                        .text_size(px(11.5))
                        .text_color(theme.fg_muted)
                        .child(tr!(cx, "providers_page.thought_disabled_hint")),
                );
            }
            ModelThoughtPolicyMode::Custom => {
                let mut quick_row = div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .w_full();

                let mut std_chips = div().flex().flex_wrap().gap(px(5.0)).flex_1();

                for std_level in STANDARD_THOUGHT_LEVELS {
                    let active = dialog
                        .custom_levels
                        .iter()
                        .any(|item| item.value.eq_ignore_ascii_case(std_level.value));

                    let val_str = std_level.value.to_string();

                    std_chips = std_chips.child(
                        div()
                            .id(SharedString::from(format!(
                                "std-effort-{}",
                                std_level.value
                            )))
                            .cursor_pointer()
                            .px(px(8.0))
                            .py(px(3.0))
                            .rounded(px(6.0))
                            .border_1()
                            .border_color(if active {
                                theme.accent
                            } else {
                                theme.border_subtle
                            })
                            .bg(if active {
                                theme.accent_soft
                            } else {
                                theme.bg_control
                            })
                            .text_size(px(11.5))
                            .font_weight(if active {
                                FontWeight::MEDIUM
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(if active {
                                theme.accent
                            } else {
                                theme.fg_secondary
                            })
                            .on_click(cx.listener(move |this, _event, _window, cx| {
                                if let Some(ProvidersSubmodal::EditModel(dialog)) =
                                    &mut this.submodal
                                {
                                    if let Some(pos) = dialog
                                        .custom_levels
                                        .iter()
                                        .position(|item| item.value.eq_ignore_ascii_case(&val_str))
                                    {
                                        let removed = dialog.custom_levels.remove(pos);

                                        if dialog
                                            .default_level
                                            .as_deref()
                                            .is_some_and(|def| def == removed.value)
                                        {
                                            dialog.default_level = None;
                                        }
                                    } else {
                                        dialog.custom_levels.push(ThoughtLevelOption {
                                            value: val_str.clone(),
                                            label: None,
                                            description: None,
                                        });
                                    }

                                    dialog.custom_add_error = None;

                                    cx.notify();
                                }
                            }))
                            .child(std_level.label),
                    );
                }

                quick_row = quick_row.child(std_chips);

                if !dialog.discovered_efforts.is_empty() {
                    quick_row = quick_row.child(
                        Button::new(
                            "edit-model-fill-discovered",
                            tr!(cx, "providers_page.thought_fill_discovered"),
                        )
                        .size(UiSize::Xs)
                        .secondary()
                        .on_click(cx.listener(
                            |this, _event, _window, cx| {
                                if let Some(ProvidersSubmodal::EditModel(dialog)) =
                                    &mut this.submodal
                                {
                                    dialog.custom_levels = dialog.discovered_efforts.clone();
                                    dialog.custom_add_error = None;

                                    cx.notify();
                                }
                            },
                        )),
                    );
                }

                let can_add_custom = !dialog.custom_value_input.read(cx).text().trim().is_empty();

                let add_row = div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .w_full()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(dialog.custom_value_input.clone()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(dialog.custom_label_input.clone()),
                    )
                    .child(
                        Button::new(
                            "edit-model-add-custom-effort",
                            tr!(cx, "providers_page.thought_custom_add"),
                        )
                        .size(UiSize::Sm)
                        .secondary()
                        .icon(IconName::Plus)
                        .disabled(!can_add_custom)
                        .on_click(cx.listener(
                            |this, _event, _window, cx| {
                                this.add_model_edit_custom_level(cx);
                            },
                        )),
                    );

                thought_section = thought_section.child(quick_row).child(add_row);

                if let Some(error_msg) = &dialog.custom_add_error {
                    thought_section = thought_section.child(
                        div()
                            .text_size(px(11.0))
                            .text_color(theme.danger)
                            .child(error_msg.clone()),
                    );
                }

                if dialog.custom_levels.is_empty() {
                    thought_section = thought_section.child(
                        div()
                            .px(px(10.0))
                            .py(px(8.0))
                            .rounded(px(8.0))
                            .border_1()
                            .border_color(theme.border_subtle)
                            .bg(theme.bg_canvas)
                            .text_size(px(11.5))
                            .text_color(theme.danger)
                            .child(tr!(cx, "providers_page.thought_custom_empty")),
                    );
                } else {
                    let total = dialog.custom_levels.len();

                    let mut list = div()
                        .flex()
                        .flex_col()
                        .w_full()
                        .rounded(px(8.0))
                        .border_1()
                        .border_color(theme.border_subtle)
                        .bg(theme.bg_canvas)
                        .overflow_hidden();

                    for (idx, level) in dialog.custom_levels.iter().enumerate() {
                        let mut row = div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .px(px(10.0))
                            .py(px(6.0))
                            .w_full();

                        if idx > 0 {
                            row = row.border_t_1().border_color(theme.border_subtle);
                        }

                        row = row
                            .child(
                                div()
                                    .flex()
                                    .items_baseline()
                                    .gap(px(8.0))
                                    .min_w_0()
                                    .flex_1()
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(theme.fg_primary)
                                            .child(level.display_label()),
                                    )
                                    .child(
                                        div()
                                            .px(px(5.0))
                                            .py(px(1.0))
                                            .rounded(px(4.0))
                                            .bg(theme.bg_control)
                                            .font_family(theme.mono_font_family.clone())
                                            .text_size(px(10.5))
                                            .text_color(theme.fg_muted)
                                            .child(level.value.clone()),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(2.0))
                                    .flex_shrink_0()
                                    .child(
                                        IconButton::new(
                                            SharedString::from(format!("effort-up-{idx}")),
                                            IconName::ChevronUp,
                                        )
                                        .size(UiSize::Xs)
                                        .disabled(idx == 0)
                                        .on_click(
                                            cx.listener(move |this, _event, _window, cx| {
                                                if let Some(ProvidersSubmodal::EditModel(dialog)) =
                                                    &mut this.submodal
                                                    && idx > 0
                                                    && idx < dialog.custom_levels.len()
                                                {
                                                    dialog.custom_levels.swap(idx, idx - 1);

                                                    cx.notify();
                                                }
                                            }),
                                        ),
                                    )
                                    .child(
                                        IconButton::new(
                                            SharedString::from(format!("effort-down-{idx}")),
                                            IconName::ChevronDown,
                                        )
                                        .size(UiSize::Xs)
                                        .disabled(idx + 1 >= total)
                                        .on_click(
                                            cx.listener(move |this, _event, _window, cx| {
                                                if let Some(ProvidersSubmodal::EditModel(dialog)) =
                                                    &mut this.submodal
                                                    && idx + 1 < dialog.custom_levels.len()
                                                {
                                                    dialog.custom_levels.swap(idx, idx + 1);

                                                    cx.notify();
                                                }
                                            }),
                                        ),
                                    )
                                    .child(
                                        IconButton::new(
                                            SharedString::from(format!("effort-rm-{idx}")),
                                            IconName::Trash,
                                        )
                                        .size(UiSize::Xs)
                                        .on_click(
                                            cx.listener(move |this, _event, _window, cx| {
                                                if let Some(ProvidersSubmodal::EditModel(dialog)) =
                                                    &mut this.submodal
                                                    && idx < dialog.custom_levels.len()
                                                {
                                                    let removed = dialog.custom_levels.remove(idx);

                                                    if dialog
                                                        .default_level
                                                        .as_deref()
                                                        .is_some_and(|def| def == removed.value)
                                                    {
                                                        dialog.default_level = None;
                                                    }

                                                    cx.notify();
                                                }
                                            }),
                                        ),
                                    ),
                            );

                        list = list.child(row);
                    }

                    thought_section = thought_section.child(list);
                }
            }
        }

        let mut body = div()
            .id("edit-model-modal-body")
            .flex()
            .flex_col()
            .gap(px(12.0))
            .w_full()
            .max_h(px(480.0))
            .overflow_y_scroll()
            .track_scroll(&dialog.scroll_handle)
            .child(labeled_field(
                tr!(cx, "providers_page.model_name_label"),
                dialog.name_input.clone(),
                theme,
            ))
            .child(labeled_field(
                tr!(cx, "providers_page.model_id_label"),
                dialog.slug_input.clone(),
                theme,
            ))
            .child(Divider::horizontal())
            .child(thought_section);

        if dialog.thought_mode != ModelThoughtPolicyMode::Disabled {
            let mut default_values: Vec<Option<String>> = vec![None];

            let mut default_options: Vec<SelectOption> = vec![SelectOption::new(tr!(
                cx,
                "providers_page.model_default_effort_inherit"
            ))];

            let candidate_levels: Vec<ThoughtLevelOption> = match dialog.thought_mode {
                ModelThoughtPolicyMode::Custom => dialog.custom_levels.clone(),
                ModelThoughtPolicyMode::Inherit => {
                    if !dialog.discovered_efforts.is_empty() {
                        dialog.discovered_efforts.clone()
                    } else {
                        STANDARD_THOUGHT_LEVELS
                            .iter()
                            .map(|item| ThoughtLevelOption {
                                value: item.value.to_string(),
                                label: Some(item.label.to_string()),
                                description: None,
                            })
                            .collect()
                    }
                }
                ModelThoughtPolicyMode::Disabled => Vec::new(),
            };

            for level in candidate_levels {
                default_values.push(Some(level.value.clone()));
                default_options.push(SelectOption::new(level.display_label()));
            }

            if let Some(saved_default) = dialog.default_level.as_deref()
                && !saved_default.trim().is_empty()
                && !default_values
                    .iter()
                    .any(|val| val.as_deref() == Some(saved_default))
            {
                default_values.push(Some(saved_default.to_string()));
                default_options.push(SelectOption::new(format_thought_level_label(saved_default)));
            }

            let selected_default_idx = dialog
                .default_level
                .as_deref()
                .and_then(|target| {
                    default_values
                        .iter()
                        .position(|val| val.as_deref() == Some(target))
                })
                .unwrap_or(0);

            body = body.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(5.0))
                    .w_full()
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.fg_primary)
                            .child(tr!(cx, "providers_page.model_default_effort_label")),
                    )
                    .child(
                        Select::new(
                            "edit-model-default-effort",
                            default_options,
                            selected_default_idx,
                            dialog.default_level_select_open,
                        )
                        .align(SelectAlign::Left)
                        .min_width(px(220.0))
                        .priority(PROVIDERS_SUBMODAL_PRIORITY + 5)
                        .on_open_change(cx.listener(|this, &open: &bool, _window, cx| {
                            if let Some(ProvidersSubmodal::EditModel(dialog)) = &mut this.submodal {
                                dialog.default_level_select_open = open;

                                cx.notify();
                            }
                        }))
                        .on_select(cx.listener(
                            move |this, &idx: &usize, _window, cx| {
                                if let Some(ProvidersSubmodal::EditModel(dialog)) =
                                    &mut this.submodal
                                {
                                    dialog.default_level_select_open = false;

                                    dialog.default_level =
                                        default_values.get(idx).cloned().flatten();

                                    cx.notify();
                                }
                            },
                        )),
                    ),
            );
        }

        ModalDialog::new("edit-model-modal")
            .width(px(540.0))
            .priority(PROVIDERS_SUBMODAL_PRIORITY)
            .title(title)
            .body(body)
            .footer(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        Button::new("edit-model-cancel", tr!(cx, "common.cancel"))
                            .size(UiSize::Md)
                            .ghost()
                            .on_click(cx.listener(|this, _event, _window, cx| {
                                this.submodal = None;

                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("edit-model-save", tr!(cx, "common.save"))
                            .size(UiSize::Md)
                            .primary()
                            .disabled(!can_save)
                            .on_click(cx.listener(|this, _event, _window, cx| {
                                this.save_model_edit_modal(cx);
                            })),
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
