//! Stateless UI, provider-metadata, and shared form builders for `ProvidersSettingsPanel`.

use std::collections::{HashMap, HashSet};
use std::fmt::Display;

use gpui::{
    AnyElement, App, AppContext, AsyncApp, ClickEvent, Entity, FontWeight, InteractiveElement,
    IntoElement, ParentElement, SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};
use nmd_app_core::providers_form::{ProviderFormTextFields, extract_provider_text_fields};
use nmd_chat::harness::HarnessRegistry;
use nmd_chat::provider_ops::{
    find_thought_option_in_descriptors, format_shell_args, parse_shell_args,
};
use nmd_i18n::{ActiveLocale, tr};
use nmd_protocol::provider::{
    ModelOptionDescriptor, ProviderApiProtocol, ProviderStatus, ProviderStatusSnapshot,
    ProviderType,
};
use nmd_storage::provider::{
    HarnessOptions, ModelThoughtLevelsPolicy, ProviderApiConfig, ProviderConfig,
    ProviderModelSettings, STANDARD_THOUGHT_LEVELS, ThoughtLevelOption, format_thought_level_label,
    thought_level_sort_rank,
};
use nmd_ui::{
    Banner, Button, Disableable, Icon, IconName, OVERLAY_PRIORITY_SUBMODAL_SELECT, PathInputField,
    Select, SelectAlign, SelectOption, TextInputView, Theme, ToastTone, UiSize, UiTone,
    h_between_gap, text_el, v_stack,
};

use super::PROVIDERS_SELECT_PRIORITY;
use super::models_section::ResolvedModelRow;
use crate::views::ShellOverlayState;
use crate::views::settings_helpers::rounded_text_input;

type DirBrowseHandler = Box<dyn Fn(SharedString, &mut Window, &mut App) + 'static>;

type ProtocolSelectHandler =
    Box<dyn Fn(&Option<ProviderApiProtocol>, &mut Window, &mut App) + 'static>;

pub(super) struct ProviderRuntimeInputs {
    pub(super) name: Entity<TextInputView>,
    pub(super) binary: Entity<TextInputView>,
    pub(super) dir: Entity<TextInputView>,
    pub(super) api_endpoint: Entity<TextInputView>,
    pub(super) api_key: Entity<TextInputView>,
    pub(super) args: Entity<TextInputView>,
}

impl ProviderRuntimeInputs {
    pub(super) fn new(
        harnesses: &HarnessRegistry,
        provider: Option<&ProviderConfig>,
        api_key_redacted: bool,
        cx: &mut App,
    ) -> Self {
        let (bin_val, dir_val, args_val) = provider
            .map(|cfg| {
                let (bin, dir, args) = extract_provider_text_fields(&cfg.options);
                (bin, dir, format_shell_args(args))
            })
            .unwrap_or(("", "", String::new()));

        let binary_ph = provider
            .map(|cfg| {
                let hint = harnesses.get(cfg.options.ty()).map_or("", |h| {
                    h.config_ops()
                        .effective_preset_meta(&cfg.options)
                        .default_command_hint
                });

                tr!(cx, "providers_page.binary_placeholder", default = hint)
            })
            .unwrap_or_default();

        let ep_ph = provider
            .map(|cfg| SharedString::from(custom_api_endpoint_placeholder(harnesses, &cfg.options)))
            .unwrap_or_default();

        let key_val = provider
            .and_then(|cfg| cfg.options.custom_api())
            .and_then(ProviderApiConfig::plaintext_key)
            .unwrap_or("")
            .to_string();

        let key_ph = api_key_placeholder(api_key_redacted, cx);

        Self {
            name: rounded_text_input(
                tr!(cx, "providers_page.display_name_placeholder"),
                provider.map_or("", |cfg| cfg.name.as_str()),
                cx,
            ),
            binary: rounded_text_input(binary_ph, bin_val, cx),
            dir: rounded_text_input(
                tr!(cx, "providers_page.config_dir_placeholder"),
                dir_val,
                cx,
            ),
            api_endpoint: rounded_text_input(
                ep_ph,
                provider.map_or("", |cfg| cfg.options.custom_api_endpoint()),
                cx,
            ),
            api_key: cx.new(|cx| {
                TextInputView::new(cx)
                    .rounded_rect()
                    .placeholder(key_ph)
                    .value(key_val)
                    .masked(true)
            }),
            args: rounded_text_input(tr!(cx, "providers_page.args_placeholder"), args_val, cx),
        }
    }

    pub(super) fn text_fields(
        &self,
        api_key_redacted: bool,
        custom_cache_minutes_raw: String,
        cx: &App,
    ) -> ProviderFormTextFields {
        ProviderFormTextFields {
            name: self.name.read(cx).text().to_string(),
            binary: self.binary.read(cx).text().to_string(),
            dir: self.dir.read(cx).text().to_string(),
            api_endpoint: self.api_endpoint.read(cx).text().to_string(),
            api_key: self.api_key.read(cx).text().to_string(),
            api_key_redacted,
            args: parse_shell_args(self.args.read(cx).text()),
            custom_cache_minutes_raw,
        }
    }

    pub(super) fn launch_inputs(&self) -> [&Entity<TextInputView>; 5] {
        [
            &self.binary,
            &self.dir,
            &self.api_endpoint,
            &self.api_key,
            &self.args,
        ]
    }
}

#[derive(Clone, Copy)]
pub(super) enum RuntimeFieldsMode {
    Detail,
    Wizard,
}

pub(super) struct ProviderFormField {
    pub(super) label: SharedString,
    pub(super) inline_in_settings: bool,
    pub(super) control: AnyElement,
}

pub(super) struct ProviderRuntimeFieldsSpec<'a> {
    pub(super) harnesses: &'a HarnessRegistry,
    pub(super) mode: RuntimeFieldsMode,
    pub(super) options: &'a HarnessOptions,
    pub(super) inputs: &'a ProviderRuntimeInputs,
    pub(super) protocol_value: Option<ProviderApiProtocol>,
    pub(super) api_key_control: AnyElement,
    pub(super) on_browse_dir: DirBrowseHandler,
    pub(super) on_select_protocol: ProtocolSelectHandler,
}

fn wrap_debug_selector(
    el: impl IntoElement,
    selector: Option<&'static str>,
    full_width: bool,
) -> AnyElement {
    let Some(sel) = selector else {
        return el.into_any_element();
    };

    let mut wrapped = div().debug_selector(move || sel.to_string()).child(el);

    if full_width {
        wrapped = wrapped.w_full();
    }

    wrapped.into_any_element()
}

pub(super) fn build_provider_runtime_fields(
    spec: ProviderRuntimeFieldsSpec<'_>,
    cx: &App,
) -> Vec<ProviderFormField> {
    let (browse_id, ep_dbg, proto_id, proto_dbg, proto_align, proto_w, proto_prio) = match spec.mode
    {
        RuntimeFieldsMode::Detail => (
            "provider-browse-dir",
            Some("provider-api-endpoint"),
            "provider-api-protocol-select",
            Some("provider-api-protocol"),
            SelectAlign::Right,
            px(184.0),
            PROVIDERS_SELECT_PRIORITY,
        ),
        RuntimeFieldsMode::Wizard => (
            "wizard-browse-dir",
            None,
            "wizard-api-protocol-select",
            None,
            SelectAlign::Left,
            px(220.0),
            OVERLAY_PRIORITY_SUBMODAL_SELECT,
        ),
    };

    let harness = spec.harnesses.get(spec.options.ty());

    let (binary_label, args_label) = match harness {
        Some(h) => (
            cx.t(h.descriptor().ui.command_label_i18n_key),
            cx.t(h.descriptor().ui.args_label_i18n_key),
        ),
        None => (
            tr!(cx, "providers_page.binary_path"),
            tr!(cx, "providers_page.extra_args"),
        ),
    };

    let (endpoint_label, api_key_label) = custom_api_field_labels(spec.harnesses, spec.options, cx);

    let field =
        |label: SharedString, inline_in_settings: bool, control: AnyElement| ProviderFormField {
            label,
            inline_in_settings,
            control,
        };

    let mut fields = Vec::with_capacity(6);

    fields.push(field(
        binary_label,
        false,
        spec.inputs.binary.clone().into_any_element(),
    ));

    if let Some(dir_spec) = harness.and_then(|h| h.descriptor().ui.dir_field) {
        let dir_label = cx.t(dir_spec.i18n_label_key);
        let prompt_label = dir_label.clone();
        let on_browse = spec.on_browse_dir;

        fields.push(field(
            dir_label,
            false,
            PathInputField::new(spec.inputs.dir.clone())
                .browse_icon(IconName::FolderOpen)
                .browse_action(
                    browse_id,
                    tr!(cx, "common.browse"),
                    false,
                    move |_event, window, cx| on_browse(prompt_label.clone(), window, cx),
                )
                .into_any_element(),
        ));
    }

    fields.push(field(
        endpoint_label,
        false,
        wrap_debug_selector(spec.inputs.api_endpoint.clone(), ep_dbg, true),
    ));

    let (protocol_values, protocol_options) =
        build_api_protocol_select_options(spec.harnesses, spec.options, cx);
    let on_select = spec.on_select_protocol;

    let protocol_select = Select::for_value(
        proto_id,
        protocol_values,
        protocol_options,
        &spec.protocol_value,
        move |chosen, window, cx| on_select(chosen, window, cx),
    )
    .align(proto_align)
    .min_width(proto_w)
    .priority(proto_prio);

    fields.push(field(
        tr!(cx, "providers_page.custom_api_protocol"),
        true,
        wrap_debug_selector(protocol_select, proto_dbg, false),
    ));

    fields.push(field(api_key_label, false, spec.api_key_control));

    fields.push(field(
        args_label,
        false,
        spec.inputs.args.clone().into_any_element(),
    ));

    fields
}

pub(super) fn api_key_placeholder(redacted: bool, cx: &App) -> SharedString {
    if redacted {
        tr!(cx, "providers_page.env_redacted_placeholder")
    } else {
        tr!(cx, "providers_page.custom_api_key_placeholder")
    }
}

pub(super) fn verify_action_button(
    id: &'static str,
    verifying: bool,
    size: UiSize,
    cx: &App,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Button {
    Button::new(
        id,
        if verifying {
            tr!(cx, "providers_page.verifying")
        } else {
            tr!(cx, "providers_page.verify")
        },
    )
    .size(size)
    .secondary()
    .icon(IconName::Play)
    .disabled(verifying)
    .on_click(on_click)
}

pub(super) fn section_block(
    title: SharedString,
    header_actions: Option<AnyElement>,
    body: impl IntoElement,
    theme: &Theme,
) -> AnyElement {
    let title_el = text_el(12.5, theme.fg_primary, title).font_weight(FontWeight::SEMIBOLD);

    let header: AnyElement = match header_actions {
        Some(actions) => h_between_gap(8.0)
            .w_full()
            .child(title_el)
            .child(actions)
            .into_any_element(),
        None => title_el.into_any_element(),
    };

    v_stack(8.0)
        .w_full()
        .child(header)
        .child(body)
        .into_any_element()
}

pub(super) fn note_box(
    message: SharedString,
    compact: bool,
    danger: bool,
    theme: &Theme,
) -> AnyElement {
    let (pad_x, pad_y, radius, text_size) = if compact {
        (px(10.0), px(8.0), px(8.0), px(11.5))
    } else {
        (px(14.0), px(14.0), px(10.0), px(12.0))
    };

    div()
        .w_full()
        .px(pad_x)
        .py(pad_y)
        .rounded(radius)
        .border_1()
        .border_color(theme.border_subtle)
        .bg(theme.bg_canvas)
        .text_size(text_size)
        .text_color(if danger { theme.danger } else { theme.fg_muted })
        .child(message)
        .into_any_element()
}

pub(super) fn render_verify_banner(snapshot: &ProviderStatusSnapshot, cx: &App) -> AnyElement {
    let (tone, title, message) = match snapshot.status {
        ProviderStatus::Ready => {
            let mut parts = Vec::new();

            if let Some(ver) = &snapshot.version {
                parts.push(format!("v{ver}"));
            }
            if let Some(path) = &snapshot.resolved_path {
                parts.push(path.clone());
            }

            let detail = if parts.is_empty() {
                tr!(cx, "providers_page.status_ready")
            } else {
                SharedString::from(parts.join(" · "))
            };

            (
                UiTone::Ok,
                tr!(cx, "providers_page.verify_ok_title"),
                detail,
            )
        }
        ProviderStatus::NotFound | ProviderStatus::Error => {
            let detail = snapshot
                .error
                .clone()
                .map(SharedString::from)
                .unwrap_or_else(|| tr!(cx, "providers_page.status_not_found"));

            (
                UiTone::Danger,
                tr!(cx, "providers_page.verify_fail_title"),
                detail,
            )
        }
        ProviderStatus::Disabled => (
            UiTone::Neutral,
            tr!(cx, "providers_page.status_disabled"),
            tr!(cx, "providers_page.status_disabled"),
        ),
    };

    Banner::new(tone, message).title(title).into_any_element()
}

pub(super) fn push_provider_error_async(
    overlays: &Entity<ShellOverlayState>,
    error: impl Display,
    cx: &mut AsyncApp,
) {
    let detail = Some(SharedString::from(error.to_string()));
    overlays.update(cx, |overlays, cx| {
        let title = tr!(cx, "providers_page.toast_error");
        overlays.push_toast(ToastTone::Error, title, detail, cx);
    });
}

pub(super) fn driver_display_label(harnesses: &HarnessRegistry, ty: ProviderType) -> &'static str {
    harnesses
        .get(ty)
        .map_or(ty.as_str(), |h| h.descriptor().display_name)
}

pub(super) fn custom_api_endpoint_placeholder(
    harnesses: &HarnessRegistry,
    options: &HarnessOptions,
) -> &'static str {
    harnesses.get(options.ty()).map_or("", |h| {
        h.config_ops().custom_api_spec(options).endpoint_placeholder
    })
}

fn custom_api_field_labels(
    harnesses: &HarnessRegistry,
    options: &HarnessOptions,
    cx: &App,
) -> (SharedString, SharedString) {
    let spec = harnesses
        .get(options.ty())
        .map(|h| h.config_ops().custom_api_spec(options));

    let endpoint_target = spec
        .as_ref()
        .and_then(|s| s.endpoint_target.or(s.endpoint_env));

    let endpoint_label = match endpoint_target {
        Some(target) => tr!(
            cx,
            "providers_page.custom_api_endpoint_with_target",
            target = target
        ),
        None => tr!(cx, "providers_page.custom_api_endpoint"),
    };

    let key_label = match spec.and_then(|s| s.api_key_env) {
        Some(target) => tr!(
            cx,
            "providers_page.custom_api_key_with_target",
            target = target
        ),
        None => tr!(cx, "providers_page.custom_api_key"),
    };

    (endpoint_label, key_label)
}

fn build_api_protocol_select_options(
    harnesses: &HarnessRegistry,
    options: &HarnessOptions,
    cx: &App,
) -> (Vec<Option<ProviderApiProtocol>>, Vec<SelectOption>) {
    let default_proto = harnesses
        .get(options.ty())
        .map_or(ProviderApiProtocol::OpenAi, |h| {
            h.config_ops().custom_api_spec(options).default_protocol
        });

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

pub(super) fn quick_add_env_presets(
    harnesses: &HarnessRegistry,
    ty: Option<ProviderType>,
) -> &'static [&'static str] {
    match ty {
        None => &[
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "NO_PROXY",
            "NODE_TLS_REJECT_UNAUTHORIZED",
        ],
        Some(ty) => harnesses
            .get(ty)
            .map_or(&[], |h| h.descriptor().quick_env_presets),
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

pub(super) fn toggle_in_vec(list: &mut Vec<String>, target: &str) {
    if let Some(pos) = list.iter().position(|item| item == target) {
        list.remove(pos);
    } else {
        list.push(target.to_string());
    }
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
    let Some((_, _, _, choices)) = options.and_then(find_thought_option_in_descriptors) else {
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
    let mut by_value: HashMap<String, String> = STANDARD_THOUGHT_LEVELS
        .iter()
        .map(|std| (std.value.to_string(), std.label.to_string()))
        .collect();

    let insert_raw_level = |map: &mut HashMap<String, String>, raw: Option<&str>| {
        if let Some(val) = raw.map(str::trim).filter(|v| !v.is_empty()) {
            map.entry(val.to_string())
                .or_insert_with(|| format_thought_level_label(val));
        }
    };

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

            insert_raw_level(&mut by_value, spec.default_level.as_deref());
        }

        insert_raw_level(&mut by_value, settings.default_thought_level.as_deref());
    }

    let mut sorted: Vec<(String, String)> = by_value.into_iter().collect();

    sorted.sort_by(|(a, _), (b, _)| {
        thought_level_sort_rank(a)
            .cmp(&thought_level_sort_rank(b))
            .then_with(|| a.cmp(b))
    });

    let mut values = Vec::with_capacity(sorted.len() + 1);
    let mut options = Vec::with_capacity(sorted.len() + 1);
    values.push(None);
    options.push(SelectOption::new(auto_label));

    for (val, label) in sorted {
        values.push(Some(val));
        options.push(SelectOption::new(label));
    }

    (values, options)
}
