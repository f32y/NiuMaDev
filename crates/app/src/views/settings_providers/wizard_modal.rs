//! Add-Provider wizard modal state, template selection, verification, and rendering.

use std::sync::OnceLock;

use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, App, AppContext, Context, Entity, FontWeight, InteractiveElement, IntoElement,
    ParentElement, ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Subscription,
    div, px,
};
use nmd_base::id::ProviderId;
use nmd_chat::drivers::{ACP_PRESETS, AcpPreset, all_drivers, driver_for_kind};
use nmd_chat::provider_ops::parse_shell_args;
use nmd_chat_ui::{ProviderIcon, ProviderLogo};
use nmd_i18n::{ActiveLocale, tr};
use nmd_protocol::provider::{ProviderApiProtocol, ProviderKind, ProviderStatusSnapshot};
use nmd_storage::provider::{
    AcpProviderOptions, AntigravityProviderOptions, ClaudeProviderOptions, CodexProviderOptions,
    DshProviderOptions, ProviderApiConfig, ProviderConfig, ProviderOptions,
};
use nmd_ui::{
    ActiveTheme, Button, Disableable, IconName, ModalDialog, Scrollbar, Select, SelectAlign,
    TextInputEvent, TextInputView, ToastTone, UiSize,
};
use uuid::Uuid;

use super::super::settings_helpers::probe_provider_and_warm_models;
use super::helpers::{
    build_api_protocol_select_options, custom_api_endpoint_placeholder, custom_api_field_labels,
    labeled_field, render_verify_banner,
};
use super::models_section::eq_trimmed_ascii_lower;
use super::{
    PROVIDERS_SUBMODAL_PRIORITY, ProvidersSettingsPanel, ProvidersSubmodal, RailSelection,
};
use crate::utils::resolve_provider_logo;

struct IndexedNativeTemplate {
    kind: ProviderKind,
    label: &'static str,
    label_lower: String,
    logo: Option<ProviderLogo>,
}

struct IndexedAcpTemplate {
    preset: &'static AcpPreset,
    label_lower: String,
    id_lower: String,
    command_lower: String,
    logo: Option<ProviderLogo>,
}

struct WizardTemplateCatalog {
    native: Vec<IndexedNativeTemplate>,
    acp: Vec<IndexedAcpTemplate>,
}

fn wizard_template_catalog() -> &'static WizardTemplateCatalog {
    static CATALOG: OnceLock<WizardTemplateCatalog> = OnceLock::new();

    CATALOG.get_or_init(|| {
        let native = all_drivers()
            .iter()
            .filter(|driver| driver.kind() != ProviderKind::Acp)
            .map(|driver| {
                let meta = driver.metadata();

                IndexedNativeTemplate {
                    kind: meta.kind,
                    label: meta.display_name,
                    label_lower: meta.display_name.to_ascii_lowercase(),
                    logo: resolve_provider_logo(Some(meta.kind), Some(meta.default_icon)),
                }
            })
            .collect();

        let acp = ACP_PRESETS
            .iter()
            .map(|preset| IndexedAcpTemplate {
                preset,
                label_lower: preset.label.to_ascii_lowercase(),
                id_lower: preset.id.to_ascii_lowercase(),
                command_lower: preset.default_command.to_ascii_lowercase(),
                logo: ProviderLogo::from_icon_key(preset.id),
            })
            .collect();

        WizardTemplateCatalog { native, acp }
    })
}

pub(super) enum WizardStep {
    ChooseTemplate,
    Configure,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WizardTemplate {
    Native(ProviderKind),
    Acp(&'static AcpPreset),
}

impl WizardTemplate {
    pub(super) fn default_options(self) -> ProviderOptions {
        match self {
            Self::Native(kind) => driver_for_kind(kind).default_options(),
            Self::Acp(preset) => ProviderOptions::Acp(AcpProviderOptions {
                preset: Some(preset.id.to_string()),
                ..AcpProviderOptions::default()
            }),
        }
    }
}

pub(super) struct AddProviderWizard {
    pub(super) step: WizardStep,
    pub(super) template: Option<WizardTemplate>,
    pub(super) search_input: Entity<TextInputView>,
    filter_query_lower: String,
    pub(super) filtered_native: Vec<usize>,
    pub(super) filtered_acp: Vec<usize>,
    pub(super) name_input: Entity<TextInputView>,
    pub(super) binary_input: Entity<TextInputView>,
    pub(super) dir_input: Entity<TextInputView>,
    pub(super) api_endpoint_input: Entity<TextInputView>,
    pub(super) api_protocol: Option<ProviderApiProtocol>,
    pub(super) api_protocol_open: bool,
    pub(super) api_key_input: Entity<TextInputView>,
    pub(super) args_input: Entity<TextInputView>,
    pub(super) verifying: bool,
    pub(super) verify_result: Option<ProviderStatusSnapshot>,
    pub(super) scroll_handle: ScrollHandle,
    pub(super) _subs: Vec<Subscription>,
}

impl AddProviderWizard {
    pub(super) fn sync_search_filter(&mut self, cx: &App) {
        if !matches!(self.step, WizardStep::ChooseTemplate) {
            return;
        }

        let raw_query = self.search_input.read(cx).text();

        if eq_trimmed_ascii_lower(raw_query, &self.filter_query_lower) {
            return;
        }

        self.filter_query_lower = raw_query.trim().to_ascii_lowercase();

        let catalog = wizard_template_catalog();
        let query = self.filter_query_lower.as_str();

        self.filtered_native.clear();

        for (idx, item) in catalog.native.iter().enumerate() {
            if query.is_empty() || item.label_lower.contains(query) {
                self.filtered_native.push(idx);
            }
        }

        self.filtered_acp.clear();

        for (idx, item) in catalog.acp.iter().enumerate() {
            if query.is_empty()
                || item.label_lower.contains(query)
                || item.id_lower.contains(query)
                || item.command_lower.contains(query)
            {
                self.filtered_acp.push(idx);
            }
        }
    }
}

impl ProvidersSettingsPanel {
    pub(super) fn open_add_provider_wizard(&mut self, cx: &mut Context<Self>) {
        let search_ph = tr!(cx, "providers_page.wizard_search_placeholder");
        let name_ph = tr!(cx, "providers_page.display_name_placeholder");
        let dir_ph = tr!(cx, "providers_page.config_dir_placeholder");
        let api_key_ph = tr!(cx, "providers_page.custom_api_key_placeholder");
        let args_ph = tr!(cx, "providers_page.args_placeholder");

        let search_input = cx.new(|cx| TextInputView::new(cx).search().placeholder(search_ph));
        let name_input = cx.new(|cx| TextInputView::new(cx).rounded_rect().placeholder(name_ph));
        let binary_input = cx.new(|cx| TextInputView::new(cx).rounded_rect());
        let dir_input = cx.new(|cx| TextInputView::new(cx).rounded_rect().placeholder(dir_ph));
        let api_endpoint_input = cx.new(|cx| TextInputView::new(cx).rounded_rect());

        let api_key_input = cx.new(|cx| {
            TextInputView::new(cx)
                .rounded_rect()
                .placeholder(api_key_ph)
                .masked(true)
        });

        let args_input = cx.new(|cx| TextInputView::new(cx).rounded_rect().placeholder(args_ph));

        let sub_search = cx.subscribe(&search_input, |_this, _input, event, cx| {
            if matches!(event, TextInputEvent::Changed(_)) {
                cx.notify();
            }
        });

        let sub_name = cx.subscribe(&name_input, |_this, _input, event, cx| {
            if matches!(event, TextInputEvent::Changed(_)) {
                cx.notify();
            }
        });

        let catalog = wizard_template_catalog();

        self.submodal = Some(ProvidersSubmodal::AddProvider(Box::new(
            AddProviderWizard {
                step: WizardStep::ChooseTemplate,
                template: None,
                search_input,
                filter_query_lower: String::new(),
                filtered_native: (0..catalog.native.len()).collect(),
                filtered_acp: (0..catalog.acp.len()).collect(),
                name_input,
                binary_input,
                dir_input,
                api_endpoint_input,
                api_protocol: None,
                api_protocol_open: false,
                api_key_input,
                args_input,
                verifying: false,
                verify_result: None,
                scroll_handle: ScrollHandle::new(),
                _subs: vec![sub_search, sub_name],
            },
        )));

        cx.notify();
    }

    pub(super) fn select_wizard_template(
        &mut self,
        template: WizardTemplate,
        cx: &mut Context<Self>,
    ) {
        let (default_name, default_cmd, default_args) = match template {
            WizardTemplate::Native(kind) => {
                let meta = driver_for_kind(kind).metadata();

                (meta.profile_default_name, meta.default_command_hint, "")
            }
            WizardTemplate::Acp(preset) => (preset.label, preset.default_command, ""),
        };

        let args_str = match template {
            WizardTemplate::Acp(preset) => preset.default_args.join(" "),
            WizardTemplate::Native(_) => default_args.to_string(),
        };

        let cmd_placeholder = if default_cmd.is_empty() {
            tr!(cx, "providers_page.command_label")
        } else {
            tr!(
                cx,
                "providers_page.binary_placeholder",
                default = default_cmd
            )
        };

        if let Some(ProvidersSubmodal::AddProvider(wizard)) = &mut self.submodal {
            wizard.template = Some(template);
            wizard.step = WizardStep::Configure;
            wizard.api_protocol = None;
            wizard.api_protocol_open = false;
            wizard.verifying = false;
            wizard.verify_result = None;

            wizard
                .name_input
                .update(cx, |input, cx| input.set_value(default_name, cx));

            let initial_binary = match template {
                WizardTemplate::Acp(preset) => preset.default_command,
                WizardTemplate::Native(_) => "",
            };

            wizard.binary_input.update(cx, |input, cx| {
                input.set_placeholder(cmd_placeholder, cx);
                input.set_value(initial_binary, cx);
            });

            wizard
                .dir_input
                .update(cx, |input, cx| input.set_value("", cx));

            let endpoint_ph = custom_api_endpoint_placeholder(&template.default_options());

            wizard.api_endpoint_input.update(cx, |input, cx| {
                input.set_placeholder(endpoint_ph, cx);
                input.set_value("", cx);
            });

            wizard
                .api_key_input
                .update(cx, |input, cx| input.set_value("", cx));

            wizard
                .args_input
                .update(cx, |input, cx| input.set_value(args_str, cx));
        }

        cx.notify();
    }

    pub(super) fn build_wizard_provider_config(&self, cx: &App) -> Option<ProviderConfig> {
        let Some(ProvidersSubmodal::AddProvider(wizard)) = &self.submodal else {
            return None;
        };

        let template = wizard.template?;

        let name = wizard.name_input.read(cx).text().trim().to_string();
        let binary = wizard.binary_input.read(cx).text().trim().to_string();
        let dir = wizard.dir_input.read(cx).text().trim().to_string();
        let api_endpoint = wizard.api_endpoint_input.read(cx).text().trim().to_string();
        let api_key = wizard.api_key_input.read(cx).text().trim().to_string();

        let custom_api = Some(
            ProviderApiConfig::with_plaintext_key(api_endpoint, api_key)
                .with_protocol(wizard.api_protocol),
        )
        .filter(|cfg| !cfg.is_empty());

        let args = parse_shell_args(wizard.args_input.read(cx).text());

        let next_sort = self
            .store
            .read(cx)
            .providers()
            .iter()
            .map(|p| p.sort_order)
            .max()
            .unwrap_or(0)
            .saturating_add(1);

        let (id_prefix, icon, options) = match template {
            WizardTemplate::Native(ProviderKind::Antigravity) => (
                "antigravity",
                "antigravity".to_string(),
                ProviderOptions::Antigravity(AntigravityProviderOptions {
                    binary_path: binary,
                    allow_bypass_permissions: true,
                    auto_allow_mcp_in_auto_mode: false,
                    extra_args: args,
                    debug_log: false,
                    custom_api,
                }),
            ),
            WizardTemplate::Native(ProviderKind::Claude) => (
                "claude",
                "claudecode".to_string(),
                ProviderOptions::Claude(ClaudeProviderOptions {
                    binary_path: binary,
                    config_dir: dir,
                    allow_bypass_permissions: true,
                    extra_args: args,
                    debug_log: false,
                    custom_api,
                }),
            ),
            WizardTemplate::Native(ProviderKind::Codex) => (
                "codex",
                "codex".to_string(),
                ProviderOptions::Codex(CodexProviderOptions {
                    binary_path: binary,
                    home_path: dir,
                    allow_bypass_permissions: true,
                    extra_args: args,
                    debug_log: false,
                    custom_api,
                }),
            ),
            WizardTemplate::Native(ProviderKind::Dsh) => (
                "dsh",
                "deepseek".to_string(),
                ProviderOptions::Dsh(DshProviderOptions {
                    binary_path: binary,
                    home_path: dir,
                    allow_bypass_permissions: true,
                    extra_args: args,
                    debug_log: false,
                    custom_api,
                }),
            ),
            WizardTemplate::Native(ProviderKind::Acp) => (
                "acp",
                "acp".to_string(),
                ProviderOptions::Acp(AcpProviderOptions {
                    preset: Some("custom".to_string()),
                    command: binary,
                    args,
                    debug_log: false,
                    custom_api,
                }),
            ),
            WizardTemplate::Acp(preset) => (
                preset.id,
                preset.id.to_string(),
                ProviderOptions::Acp(AcpProviderOptions {
                    preset: Some(preset.id.to_string()),
                    command: binary,
                    args,
                    debug_log: false,
                    custom_api,
                }),
            ),
        };

        let short_uid = &Uuid::new_v4().to_string()[..8];

        Some(ProviderConfig {
            id: ProviderId::from(format!("{id_prefix}-{short_uid}")),
            name,
            icon,
            accent_color: None,
            enabled: true,
            is_builtin: false,
            options,
            env: Vec::new(),
            models: None,
            prompt_cache_ttl: None,
            sort_order: next_sort,
        })
    }

    pub(super) fn verify_wizard_draft(&mut self, cx: &mut Context<Self>) {
        let Some(config) = self.build_wizard_provider_config(cx) else {
            return;
        };

        if let Some(ProvidersSubmodal::AddProvider(wizard)) = &mut self.submodal {
            wizard.verifying = true;
            wizard.verify_result = None;
        }

        cx.notify();

        let bridge = self.store.read(cx).runtime().clone();
        let panel_weak = cx.entity().downgrade();

        bridge.verify_provider_draft(config, cx, move |snapshot, async_cx| {
            let _ = panel_weak.update(async_cx, |panel, cx| {
                if let Some(ProvidersSubmodal::AddProvider(wizard)) = &mut panel.submodal {
                    wizard.verifying = false;
                    wizard.verify_result = Some(snapshot);

                    cx.notify();
                }
            });
        });
    }

    pub(super) fn submit_wizard(&mut self, cx: &mut Context<Self>) {
        let Some(config) = self.build_wizard_provider_config(cx) else {
            return;
        };

        if config.name.is_empty() {
            self.push_error_toast(
                tr!(cx, "providers_page.toast_error"),
                Some(SharedString::from("Provider name cannot be empty")),
                cx,
            );

            return;
        }

        self.flush_pending_saves(cx);

        let task = self
            .store
            .update(cx, |store, cx| store.save_provider(config, cx));

        cx.spawn(async move |this, cx| {
            let result = task.await;

            let _ = this.update(cx, |this, cx| match result {
                Ok(saved) => {
                    let saved_id = saved.id.clone();

                    this.submodal = None;
                    this.selection = RailSelection::Provider(saved_id.clone());
                    this.provider_draft = Some(this.build_provider_draft(saved, cx));

                    this.push_toast(
                        ToastTone::Success,
                        tr!(cx, "providers_page.toast_created"),
                        None,
                        cx,
                    );

                    probe_provider_and_warm_models(&this.store, saved_id, true, cx);

                    cx.notify();
                }
                Err(error) => {
                    this.push_error_toast(
                        tr!(cx, "providers_page.toast_error"),
                        Some(SharedString::from(error.to_string())),
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    pub(super) fn render_wizard_modal(
        &self,
        wizard: &AddProviderWizard,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let hover_bg = theme.bg_control_hover;

        match wizard.step {
            WizardStep::ChooseTemplate => {
                let catalog = wizard_template_catalog();

                let mut native_grid = div().flex().flex_wrap().gap(px(8.0)).w_full();

                for &idx in &wizard.filtered_native {
                    let item = &catalog.native[idx];
                    let kind = item.kind;

                    native_grid = native_grid.child(
                        div()
                            .id(("wizard-native-card", idx))
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .w(px(142.0))
                            .px(px(10.0))
                            .py(px(9.0))
                            .rounded(px(10.0))
                            .border_1()
                            .border_color(theme.border_subtle)
                            .bg(theme.bg_panel)
                            .cursor_pointer()
                            .hover(move |style| style.bg(hover_bg))
                            .on_click(cx.listener(move |this, _event, _window, cx| {
                                this.select_wizard_template(WizardTemplate::Native(kind), cx);
                            }))
                            .child(ProviderIcon::new(item.logo).size(px(16.0)))
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.fg_primary)
                                    .child(item.label),
                            ),
                    );
                }

                let mut acp_grid = div().flex().flex_wrap().gap(px(8.0)).w_full();

                for &idx in &wizard.filtered_acp {
                    let item = &catalog.acp[idx];
                    let preset = item.preset;

                    acp_grid = acp_grid.child(
                        div()
                            .id(("wizard-acp-card", idx))
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .w(px(142.0))
                            .px(px(10.0))
                            .py(px(9.0))
                            .rounded(px(10.0))
                            .border_1()
                            .border_color(theme.border_subtle)
                            .bg(theme.bg_panel)
                            .cursor_pointer()
                            .hover(move |style| style.bg(hover_bg))
                            .on_click(cx.listener(move |this, _event, _window, cx| {
                                this.select_wizard_template(WizardTemplate::Acp(preset), cx);
                            }))
                            .child(ProviderIcon::new(item.logo).size(px(16.0)))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .min_w_0()
                                    .child(
                                        div()
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .text_ellipsis()
                                            .text_size(px(12.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(theme.fg_primary)
                                            .child(preset.label),
                                    )
                                    .when(!preset.default_command.is_empty(), |el| {
                                        el.child(
                                            div()
                                                .font_family(theme.mono_font_family.clone())
                                                .text_size(px(10.5))
                                                .text_color(theme.fg_muted)
                                                .child(preset.default_command),
                                        )
                                    }),
                            ),
                    );
                }

                let body = div()
                    .flex()
                    .flex_col()
                    .gap(px(12.0))
                    .w_full()
                    .child(wizard.search_input.clone())
                    .child(
                        div()
                            .relative()
                            .h(px(320.0))
                            .child(
                                div()
                                    .id("wizard-template-scroll")
                                    .size_full()
                                    .overflow_y_scroll()
                                    .track_scroll(&wizard.scroll_handle)
                                    .flex()
                                    .flex_col()
                                    .gap(px(14.0))
                                    .pr(px(6.0))
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap(px(8.0))
                                            .child(
                                                div()
                                                    .text_size(px(11.5))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(theme.fg_muted)
                                                    .child(tr!(
                                                        cx,
                                                        "providers_page.wizard_native_group"
                                                    )),
                                            )
                                            .child(native_grid),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap(px(8.0))
                                            .child(
                                                div()
                                                    .text_size(px(11.5))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(theme.fg_muted)
                                                    .child(tr!(
                                                        cx,
                                                        "providers_page.wizard_acp_group"
                                                    )),
                                            )
                                            .child(acp_grid),
                                    ),
                            )
                            .child(Scrollbar::vertical(wizard.scroll_handle.clone())),
                    );

                let entity_close = cx.entity().clone();

                ModalDialog::new("add-provider-wizard-step1")
                    .width(px(640.0))
                    .priority(PROVIDERS_SUBMODAL_PRIORITY)
                    .title(tr!(cx, "providers_page.wizard_title"))
                    .subtitle(tr!(cx, "providers_page.wizard_step1_subtitle"))
                    .body(body)
                    .footer(
                        Button::new("wizard-cancel-btn", tr!(cx, "common.cancel"))
                            .size(UiSize::Md)
                            .ghost()
                            .on_click(cx.listener(|this, _event, _window, cx| {
                                this.submodal = None;

                                cx.notify();
                            })),
                    )
                    .on_close(move |_window, cx| {
                        entity_close.update(cx, |this, cx| {
                            this.submodal = None;

                            cx.notify();
                        });
                    })
                    .into_any_element()
            }
            WizardStep::Configure => {
                let template = wizard.template;

                let dir_field = match template {
                    Some(WizardTemplate::Native(kind)) => {
                        driver_for_kind(kind).metadata().dir_field
                    }
                    _ => None,
                };

                let shows_dir = dir_field.is_some();

                let dir_label = dir_field
                    .map(|spec| cx.t(spec.i18n_label_key))
                    .unwrap_or_default();

                let mut fields = div()
                    .flex()
                    .flex_col()
                    .gap(px(12.0))
                    .w_full()
                    .child(labeled_field(
                        tr!(cx, "providers_page.display_name"),
                        wizard.name_input.clone(),
                        theme,
                    ))
                    .child(labeled_field(
                        if matches!(template, Some(WizardTemplate::Acp(_))) {
                            tr!(cx, "providers_page.command_label")
                        } else {
                            tr!(cx, "providers_page.binary_path")
                        },
                        wizard.binary_input.clone(),
                        theme,
                    ));

                if shows_dir {
                    let dir_input = wizard.dir_input.clone();
                    let prompt_label = dir_label.clone();

                    fields = fields.child(labeled_field(
                        dir_label,
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .w_full()
                            .child(div().flex_1().min_w_0().child(wizard.dir_input.clone()))
                            .child(
                                Button::new("wizard-browse-dir", tr!(cx, "common.browse"))
                                    .size(UiSize::Sm)
                                    .secondary()
                                    .icon(IconName::FolderOpen)
                                    .on_click(cx.listener(move |this, _event, window, cx| {
                                        this.browse_directory_for_input(
                                            dir_input.clone(),
                                            prompt_label.clone(),
                                            false,
                                            window,
                                            cx,
                                        );
                                    })),
                            ),
                        theme,
                    ));
                }

                let default_opts = template
                    .map(WizardTemplate::default_options)
                    .unwrap_or_else(|| driver_for_kind(ProviderKind::Acp).default_options());

                let (wizard_endpoint_label, wizard_key_label) =
                    custom_api_field_labels(&default_opts, cx);

                let (protocol_values, protocol_options) =
                    build_api_protocol_select_options(&default_opts, cx);

                let selected_protocol_index = protocol_values
                    .iter()
                    .position(|val| *val == wizard.api_protocol)
                    .unwrap_or(0);

                let protocol_select = Select::new(
                    "wizard-api-protocol-select",
                    protocol_options,
                    selected_protocol_index,
                    wizard.api_protocol_open,
                )
                .align(SelectAlign::Left)
                .min_width(px(220.0))
                .priority(PROVIDERS_SUBMODAL_PRIORITY + 2)
                .on_open_change(cx.listener(|this, &open: &bool, _window, cx| {
                    if let Some(ProvidersSubmodal::AddProvider(wizard)) = &mut this.submodal
                        && wizard.api_protocol_open != open
                    {
                        wizard.api_protocol_open = open;

                        cx.notify();
                    }
                }))
                .on_select(cx.listener(
                    move |this, &index: &usize, _window, cx| {
                        let chosen = protocol_values.get(index).copied().flatten();

                        if let Some(ProvidersSubmodal::AddProvider(wizard)) = &mut this.submodal
                            && (wizard.api_protocol_open || wizard.api_protocol != chosen)
                        {
                            wizard.api_protocol_open = false;
                            wizard.api_protocol = chosen;

                            cx.notify();
                        }
                    },
                ));

                fields = fields
                    .child(labeled_field(
                        wizard_endpoint_label,
                        wizard.api_endpoint_input.clone(),
                        theme,
                    ))
                    .child(labeled_field(
                        tr!(cx, "providers_page.custom_api_protocol"),
                        protocol_select,
                        theme,
                    ))
                    .child(labeled_field(
                        wizard_key_label,
                        wizard.api_key_input.clone(),
                        theme,
                    ));

                fields = fields.child(labeled_field(
                    if matches!(template, Some(WizardTemplate::Acp(_))) {
                        tr!(cx, "providers_page.acp_args")
                    } else {
                        tr!(cx, "providers_page.extra_args")
                    },
                    wizard.args_input.clone(),
                    theme,
                ));

                if let Some(verify_snap) = &wizard.verify_result {
                    fields = fields.child(render_verify_banner(verify_snap, cx));
                }

                let can_create = !wizard.name_input.read(cx).text().trim().is_empty();
                let entity_close = cx.entity().clone();

                ModalDialog::new("add-provider-wizard-step2")
                    .width(px(560.0))
                    .priority(PROVIDERS_SUBMODAL_PRIORITY)
                    .title(tr!(cx, "providers_page.wizard_title"))
                    .body(fields)
                    .footer(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .w_full()
                            .child(
                                Button::new("wizard-back-btn", tr!(cx, "common.back"))
                                    .size(UiSize::Md)
                                    .ghost()
                                    .icon(IconName::ArrowLeft)
                                    .on_click(cx.listener(|this, _event, _window, cx| {
                                        if let Some(ProvidersSubmodal::AddProvider(wiz)) =
                                            &mut this.submodal
                                        {
                                            wiz.step = WizardStep::ChooseTemplate;

                                            cx.notify();
                                        }
                                    })),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(
                                        Button::new(
                                            "wizard-verify-btn",
                                            if wizard.verifying {
                                                tr!(cx, "providers_page.verifying")
                                            } else {
                                                tr!(cx, "providers_page.verify")
                                            },
                                        )
                                        .size(UiSize::Md)
                                        .secondary()
                                        .icon(IconName::Play)
                                        .disabled(wizard.verifying)
                                        .on_click(
                                            cx.listener(|this, _event, _window, cx| {
                                                this.verify_wizard_draft(cx);
                                            }),
                                        ),
                                    )
                                    .child(
                                        Button::new("wizard-create-btn", tr!(cx, "common.create"))
                                            .size(UiSize::Md)
                                            .primary()
                                            .disabled(!can_create)
                                            .on_click(cx.listener(|this, _event, _window, cx| {
                                                this.submit_wizard(cx);
                                            })),
                                    ),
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
    }
}
