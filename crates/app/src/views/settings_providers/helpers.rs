//! Stateless UI and provider-metadata helper functions for `ProvidersSettingsPanel`.

use std::collections::{HashMap, HashSet};

use gpui::{
    AnyElement, App, ClickEvent, FontWeight, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};
use nmd_chat::drivers::driver_for_kind;
use nmd_chat::provider_ops::provider_custom_api_env_names;
use nmd_i18n::tr;
use nmd_protocol::chat::is_thought_level_option_id;
use nmd_protocol::provider::{
    ModelOptionDescriptor, ProviderApiProtocol, ProviderKind, ProviderStatusSnapshot,
    ProviderStatusState,
};
use nmd_storage::provider::{
    ModelThoughtLevelsPolicy, ProviderModelSettings, ProviderOptions, STANDARD_THOUGHT_LEVELS,
    ThoughtLevelOption, format_thought_level_label, thought_level_sort_rank,
};
use nmd_ui::{Banner, Icon, IconName, SelectOption, Theme, UiTone};

use super::models_section::ResolvedModelRow;

pub(super) fn section_block(
    title: SharedString,
    body: impl IntoElement,
    theme: &Theme,
) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .w_full()
        .child(
            div()
                .text_size(px(12.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.fg_primary)
                .child(title),
        )
        .child(body)
        .into_any_element()
}

pub(super) fn labeled_field(
    label: SharedString,
    control: impl IntoElement,
    theme: &Theme,
) -> AnyElement {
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
                .child(label),
        )
        .child(control)
        .into_any_element()
}

pub(super) fn render_verify_banner(snapshot: &ProviderStatusSnapshot, cx: &App) -> AnyElement {
    let (tone, title, message) = match snapshot.status {
        ProviderStatusState::Ready => {
            let mut parts = Vec::new();

            if let Some(ver) = &snapshot.version {
                parts.push(format!("v{ver}"));
            }

            if let Some(path) = &snapshot.resolved_path {
                parts.push(path.clone());
            }

            let detail = if parts.is_empty() {
                tr!(cx, "providers_page.status_ready").to_string()
            } else {
                parts.join(" · ")
            };

            (
                UiTone::Ok,
                tr!(cx, "providers_page.verify_ok_title"),
                SharedString::from(detail),
            )
        }
        ProviderStatusState::NotFound | ProviderStatusState::Error => {
            let detail = snapshot
                .error
                .clone()
                .unwrap_or_else(|| tr!(cx, "providers_page.status_not_found").to_string());

            (
                UiTone::Danger,
                tr!(cx, "providers_page.verify_fail_title"),
                SharedString::from(detail),
            )
        }
        ProviderStatusState::Disabled => (
            UiTone::Neutral,
            tr!(cx, "providers_page.status_disabled"),
            tr!(cx, "providers_page.status_disabled"),
        ),
    };

    Banner::new(tone, message).title(title).into_any_element()
}

pub(super) fn default_command_hint(options: &ProviderOptions) -> &'static str {
    driver_for_kind(options.kind()).default_command_hint(options)
}

pub(super) fn driver_display_label(kind: ProviderKind) -> &'static str {
    driver_for_kind(kind).metadata().display_name
}

pub(super) fn custom_api_endpoint_target_hint(options: &ProviderOptions) -> Option<&'static str> {
    driver_for_kind(options.kind()).custom_api_endpoint_target(options)
}

pub(super) fn custom_api_field_labels(
    options: &ProviderOptions,
    cx: &App,
) -> (SharedString, SharedString) {
    let endpoint_label = match custom_api_endpoint_target_hint(options) {
        Some(target) => tr!(
            cx,
            "providers_page.custom_api_endpoint_with_target",
            target = target
        ),
        None => tr!(cx, "providers_page.custom_api_endpoint"),
    };

    let key_label = match provider_custom_api_env_names(options).1 {
        Some(target) => tr!(
            cx,
            "providers_page.custom_api_key_with_target",
            target = target
        ),
        None => tr!(cx, "providers_page.custom_api_key"),
    };

    (endpoint_label, key_label)
}

pub(super) fn custom_api_endpoint_placeholder(options: &ProviderOptions) -> &'static str {
    driver_for_kind(options.kind()).custom_api_endpoint_placeholder(options)
}

pub(super) fn build_api_protocol_select_options(
    options: &ProviderOptions,
    cx: &App,
) -> (Vec<Option<ProviderApiProtocol>>, Vec<SelectOption>) {
    let default_proto = driver_for_kind(options.kind()).default_api_protocol(options);

    let auto_label = tr!(
        cx,
        "providers_page.custom_api_protocol_auto",
        protocol = default_proto.display_name()
    );

    let mut values = Vec::with_capacity(ProviderApiProtocol::ALL.len() + 1);
    let mut select_options = Vec::with_capacity(ProviderApiProtocol::ALL.len() + 1);

    values.push(None);
    select_options.push(SelectOption::new(auto_label));

    for &proto in ProviderApiProtocol::ALL {
        values.push(Some(proto));
        select_options.push(SelectOption::new(proto.display_name()));
    }

    (values, select_options)
}

pub(super) fn quick_add_env_presets(kind: Option<ProviderKind>) -> &'static [&'static str] {
    match kind {
        None => &[
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "NO_PROXY",
            "NODE_TLS_REJECT_UNAUTHORIZED",
        ],
        Some(kind) => driver_for_kind(kind).metadata().quick_env_presets,
    }
}

pub(super) fn compact_row_icon_button(
    id: SharedString,
    icon: IconName,
    active: bool,
    theme: &Theme,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let hover_bg = theme.bg_control_hover;

    let fg = if active { theme.accent } else { theme.fg_muted };

    let dbg_id = id.clone();

    div()
        .id(id)
        .debug_selector(move || dbg_id.to_string())
        .flex()
        .items_center()
        .justify_center()
        .size(px(20.0))
        .rounded(px(5.0))
        .cursor_pointer()
        .hover(move |style| style.bg(hover_bg))
        .on_click(on_click)
        .child(Icon::new(icon).size(px(12.0)).color(fg))
        .into_any_element()
}

pub(super) fn replace_slug_in_vec(list: &mut Vec<String>, old_slug: &str, new_slug: &str) {
    let mut replaced = false;

    for item in list.iter_mut() {
        if item == old_slug {
            *item = new_slug.to_string();
            replaced = true;
        }
    }

    if replaced {
        let mut seen = HashSet::new();

        list.retain(|item| seen.insert(item.clone()));
    }
}

pub(super) fn extract_discovered_thought_levels(
    options: Option<&[ModelOptionDescriptor]>,
) -> Vec<ThoughtLevelOption> {
    let Some(options) = options else {
        return Vec::new();
    };

    let Some(choices) = options.iter().find_map(|desc| match desc {
        ModelOptionDescriptor::Select { id, choices, .. }
            if is_thought_level_option_id(id) && !choices.is_empty() =>
        {
            Some(choices)
        }
        _ => None,
    }) else {
        return Vec::new();
    };

    let mut seen = HashSet::new();
    let mut levels = Vec::new();

    for choice in choices {
        let trimmed = choice.value.trim();

        if trimmed.is_empty() || !seen.insert(trimmed.to_string()) {
            continue;
        }

        let label = choice.label.trim();

        levels.push(ThoughtLevelOption {
            value: trimmed.to_string(),
            label: (!label.is_empty() && label != format_thought_level_label(trimmed))
                .then(|| label.to_string()),
            description: choice.description.clone(),
        });
    }

    levels
}

pub(super) fn collect_provider_effort_choices(
    all_models: &[ResolvedModelRow],
    settings: Option<&ProviderModelSettings>,
    auto_label: SharedString,
) -> (Vec<Option<String>>, Vec<SelectOption>) {
    let mut by_value: HashMap<String, String> = HashMap::new();

    for standard in STANDARD_THOUGHT_LEVELS {
        by_value.insert(standard.value.to_string(), standard.label.to_string());
    }

    for row in all_models {
        for level in extract_discovered_thought_levels(row.options.as_deref()) {
            by_value
                .entry(level.value.clone())
                .or_insert_with(|| level.display_label());
        }
    }

    if let Some(settings) = settings {
        for spec in settings.model_thought_specs.values() {
            if let ModelThoughtLevelsPolicy::Custom { levels } = &spec.supported {
                for level in levels {
                    let trimmed = level.value.trim();

                    if !trimmed.is_empty() {
                        by_value
                            .entry(trimmed.to_string())
                            .or_insert_with(|| level.display_label());
                    }
                }
            }

            if let Some(default_lvl) = spec
                .default_level
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
            {
                by_value
                    .entry(default_lvl.to_string())
                    .or_insert_with(|| format_thought_level_label(default_lvl));
            }
        }

        if let Some(saved_default) = settings
            .default_thought_level
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            by_value
                .entry(saved_default.to_string())
                .or_insert_with(|| format_thought_level_label(saved_default));
        }
    }

    let mut sorted: Vec<(String, String)> = by_value.into_iter().collect();

    sorted.sort_by(|(a, _), (b, _)| {
        thought_level_sort_rank(a)
            .cmp(&thought_level_sort_rank(b))
            .then_with(|| a.cmp(b))
    });

    let mut values: Vec<Option<String>> = Vec::with_capacity(sorted.len() + 1);
    let mut options: Vec<SelectOption> = Vec::with_capacity(sorted.len() + 1);

    values.push(None);
    options.push(SelectOption::new(auto_label));

    for (val, label) in sorted {
        values.push(Some(val));
        options.push(SelectOption::new(label));
    }

    (values, options)
}
