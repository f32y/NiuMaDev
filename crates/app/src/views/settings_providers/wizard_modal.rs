//! Add-Provider wizard modal state, template selection, verification, and rendering.

use std::sync::OnceLock;

use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, App, AppContext, ClickEvent, Context, ElementId, Entity, FontWeight,
    InteractiveElement, IntoElement, ParentElement, ScrollHandle, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Window, div, px,
};
use nmd_app_core::providers_form::apply_text_fields_to_options;
use nmd_base::id::ProviderId;
use nmd_chat::drivers::{ACP_PRESETS, AcpPreset, all_drivers, driver_for_kind};
use nmd_i18n::tr;
use nmd_protocol::provider::{ProviderApiProtocol, ProviderStatusSnapshot, ProviderType};
use nmd_storage::provider::{
    AcpProviderOptions, ProviderApiConfig, ProviderConfig, ProviderOptions,
};
use nmd_ui::{
    ActiveTheme, Button, Disableable, FormField, IconName, ModalFooter, ProviderIcon, ProviderLogo,
    Scrollbar, SecretInputField, TextInputEvent, TextInputView, Theme, UiSize,
};
use uuid::Uuid;

use super::super::settings_helpers::{
    OverlayToastExt, eq_trimmed_ascii_lower, pick_path_into_input, probe_provider_and_warm_models,
    tokenize_search_query, tokens_match_any,
};
use super::helpers::{
    ProviderRuntimeFieldsSpec, ProviderRuntimeInputs, RuntimeFieldsMode,
    build_provider_runtime_fields, custom_api_endpoint_placeholder, render_verify_banner,
    verify_action_button,
};
use super::{ProvidersSettingsPanel, ProvidersSubmodal, RailSelection};
use crate::utils::resolve_provider_logo;

struct IndexedNativeTemplate {
    ty: ProviderType,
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
            .filter(|driver| driver.ty() != ProviderType::Acp)
            .map(|driver| {
                let meta = driver.metadata();

                IndexedNativeTemplate {
                    ty: meta.ty,
                    label: meta.display_name,
                    label_lower: meta.display_name.to_ascii_lowercase(),
                    logo: resolve_provider_logo(Some(meta.ty), Some(meta.default_icon)),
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

fn template_card(
    id: impl Into<ElementId>,
    logo: Option<ProviderLogo>,
    label: &'static str,
    subtitle: Option<&'static str>,
    theme: &Theme,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let hover_bg = theme.bg_control_hover;
    let subtitle = subtitle.filter(|s| !s.is_empty());

    div()
        .id(id)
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
        .on_click(on_click)
        .child(ProviderIcon::new(logo).size(px(16.0)))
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
                        .child(label),
                )
                .when_some(subtitle, |el, cmd| {
                    el.child(
                        div()
                            .font_family(theme.mono_font_family.clone())
                            .text_size(px(10.5))
                            .text_color(theme.fg_muted)
                            .child(cmd),
                    )
                }),
        )
        .into_any_element()
}

fn template_group(title: SharedString, grid: impl IntoElement, theme: &Theme) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .child(
            div()
                .text_size(px(11.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.fg_muted)
                .child(title),
        )
        .child(grid)
        .into_any_element()
}

pub(super) enum WizardStep {
    ChooseTemplate,
    Configure,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WizardTemplate {
    Native(ProviderType),
    Acp(&'static AcpPreset),
}

impl WizardTemplate {
    pub(super) fn default_options(self) -> ProviderOptions {
        match self {
            Self::Native(ty) => driver_for_kind(ty).default_options(),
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
    pub(super) inputs: ProviderRuntimeInputs,
    pub(super) api_protocol: Option<ProviderApiProtocol>,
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
        let tokens = tokenize_search_query(&self.filter_query_lower);
        let catalog = wizard_template_catalog();

        self.filtered_native.clear();

        self.filtered_native.extend(
            catalog
                .native
                .iter()
                .enumerate()
                .filter(|(_, item)| tokens_match_any(&[&item.label_lower], &tokens))
                .map(|(idx, _)| idx),
        );

        self.filtered_acp.clear();

        self.filtered_acp.extend(
            catalog
                .acp
                .iter()
                .enumerate()
                .filter(|(_, item)| {
                    tokens_match_any(
                        &[&item.label_lower, &item.id_lower, &item.command_lower],
                        &tokens,
                    )
                })
                .map(|(idx, _)| idx),
        );
    }
}

impl ProvidersSettingsPanel {
    pub(super) fn open_add_provider_wizard(&mut self, cx: &mut Context<Self>) {
        let search_ph = tr!(cx, "providers_page.wizard_search_placeholder");
        let search_input = cx.new(|cx| TextInputView::new(cx).search().placeholder(search_ph));
        let inputs = ProviderRuntimeInputs::new(None, false, cx);

        let subs = [&search_input, &inputs.name]
            .into_iter()
            .map(|input| {
                cx.subscribe(input, |_this, _input, event, cx| {
                    if matches!(event, TextInputEvent::Changed(_)) {
                        cx.notify();
                    }
                })
            })
            .collect();

        let catalog = wizard_template_catalog();

        self.submodal = Some(ProvidersSubmodal::AddProvider(Box::new(
            AddProviderWizard {
                step: WizardStep::ChooseTemplate,
                template: None,
                search_input,
                filter_query_lower: String::new(),
                filtered_native: (0..catalog.native.len()).collect(),
                filtered_acp: (0..catalog.acp.len()).collect(),
                inputs,
                api_protocol: None,
                verifying: false,
                verify_result: None,
                scroll_handle: ScrollHandle::new(),
                _subs: subs,
            },
        )));

        cx.notify();
    }

    pub(super) fn select_wizard_template(
        &mut self,
        template: WizardTemplate,
        cx: &mut Context<Self>,
    ) {
        let (default_name, default_cmd, initial_binary, args_str) = match template {
            WizardTemplate::Native(ty) => {
                let meta = driver_for_kind(ty).metadata();

                (
                    meta.profile_default_name,
                    meta.default_command_hint,
                    "",
                    String::new(),
                )
            }
            WizardTemplate::Acp(preset) => (
                preset.label,
                preset.default_command,
                preset.default_command,
                preset.default_args.join(" "),
            ),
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

        let endpoint_ph = custom_api_endpoint_placeholder(&template.default_options());

        if let Some(ProvidersSubmodal::AddProvider(wizard)) = &mut self.submodal {
            wizard.template = Some(template);
            wizard.step = WizardStep::Configure;
            wizard.api_protocol = None;
            wizard.verifying = false;
            wizard.verify_result = None;
            wizard
                .inputs
                .name
                .update(cx, |i, cx| i.set_value(default_name, cx));

            wizard.inputs.binary.update(cx, |i, cx| {
                i.set_placeholder(cmd_placeholder, cx);
                i.set_value(initial_binary, cx);
            });

            wizard.inputs.dir.update(cx, |i, cx| i.set_value("", cx));
            wizard.inputs.api_endpoint.update(cx, |i, cx| {
                i.set_placeholder(endpoint_ph, cx);
                i.set_value("", cx);
            });

            wizard
                .inputs
                .api_key
                .update(cx, |i, cx| i.set_value("", cx));
            wizard
                .inputs
                .args
                .update(cx, |i, cx| i.set_value(args_str, cx));
        }

        cx.notify();
    }

    pub(super) fn build_wizard_provider_config(&self, cx: &App) -> Option<ProviderConfig> {
        let Some(ProvidersSubmodal::AddProvider(wizard)) = &self.submodal else {
            return None;
        };

        let template = wizard.template?;
        let fields = wizard.inputs.text_fields(false, String::new(), cx);
        let name = fields.name.trim().to_string();

        let next_sort = self
            .store
            .read(cx)
            .providers()
            .iter()
            .map(|p| p.sort_order)
            .max()
            .unwrap_or(0)
            .saturating_add(1);

        let (id_prefix, icon) = match template {
            WizardTemplate::Native(ty) => {
                let meta = driver_for_kind(ty).metadata();
                (meta.id_prefix, meta.default_icon.to_string())
            }
            WizardTemplate::Acp(preset) => (preset.id, preset.id.to_string()),
        };

        let mut options = template.default_options();

        match &mut options {
            ProviderOptions::Antigravity(o) => o.allow_bypass_permissions = true,
            ProviderOptions::Claude(o) => o.allow_bypass_permissions = true,
            ProviderOptions::Codex(o) => o.allow_bypass_permissions = true,
            ProviderOptions::Dsh(o) => o.allow_bypass_permissions = true,
            ProviderOptions::Acp(_) => {}
        }

        if let Some(proto) = wizard.api_protocol {
            options.set_custom_api(Some(
                ProviderApiConfig::redacted("", false).with_protocol(Some(proto)),
            ));
        }

        apply_text_fields_to_options(&fields, &mut options);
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
            self.toast_provider_error("Provider name cannot be empty", cx);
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
                    let title = tr!(cx, "providers_page.toast_created");
                    this.overlays.toast_ok(title, None, cx);
                    probe_provider_and_warm_models(&this.store, saved_id, true, cx);
                    cx.notify();
                }
                Err(error) => this.toast_provider_error(error, cx),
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

        match wizard.step {
            WizardStep::ChooseTemplate => {
                let catalog = wizard_template_catalog();
                let mut native_grid = div().flex().flex_wrap().gap(px(8.0)).w_full();

                for &idx in &wizard.filtered_native {
                    let item = &catalog.native[idx];
                    let ty = item.ty;

                    native_grid = native_grid.child(template_card(
                        ("wizard-native-card", idx),
                        item.logo,
                        item.label,
                        None,
                        theme,
                        cx.listener(move |this, _event, _window, cx| {
                            this.select_wizard_template(WizardTemplate::Native(ty), cx);
                        }),
                    ));
                }

                let mut acp_grid = div().flex().flex_wrap().gap(px(8.0)).w_full();

                for &idx in &wizard.filtered_acp {
                    let item = &catalog.acp[idx];
                    let preset = item.preset;

                    acp_grid = acp_grid.child(template_card(
                        ("wizard-acp-card", idx),
                        item.logo,
                        preset.label,
                        Some(preset.default_command),
                        theme,
                        cx.listener(move |this, _event, _window, cx| {
                            this.select_wizard_template(WizardTemplate::Acp(preset), cx);
                        }),
                    ));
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
                                    .child(template_group(
                                        tr!(cx, "providers_page.wizard_native_group"),
                                        native_grid,
                                        theme,
                                    ))
                                    .child(template_group(
                                        tr!(cx, "providers_page.wizard_acp_group"),
                                        acp_grid,
                                        theme,
                                    )),
                            )
                            .child(Scrollbar::vertical(wizard.scroll_handle.clone())),
                    );

                self.submodal_dialog(
                    "add-provider-wizard-step1",
                    px(640.0),
                    tr!(cx, "providers_page.wizard_title"),
                    cx,
                )
                .subtitle(tr!(cx, "providers_page.wizard_step1_subtitle"))
                .body(body)
                .footer(self.submodal_cancel_button("wizard-cancel-btn", cx))
                .into_any_element()
            }
            WizardStep::Configure => {
                let default_opts = wizard
                    .template
                    .map(WizardTemplate::default_options)
                    .unwrap_or_else(|| driver_for_kind(ProviderType::Acp).default_options());
                let dir_input = wizard.inputs.dir.clone();
                let panel_for_dir = cx.entity().clone();

                let runtime_fields = build_provider_runtime_fields(
                    ProviderRuntimeFieldsSpec {
                        mode: RuntimeFieldsMode::Wizard,
                        options: &default_opts,
                        inputs: &wizard.inputs,
                        protocol_value: wizard.api_protocol,
                        api_key_control: SecretInputField::new(wizard.inputs.api_key.clone())
                            .into_any_element(),
                        on_browse_dir: Box::new(move |prompt_label, _window, cx| {
                            panel_for_dir.update(cx, |_this, cx| {
                                pick_path_into_input(
                                    Some(dir_input.clone()),
                                    false,
                                    prompt_label,
                                    cx,
                                );
                            });
                        }),
                        on_select_protocol: Box::new(cx.listener(
                            |this, &chosen: &Option<ProviderApiProtocol>, _window, cx| {
                                if let Some(ProvidersSubmodal::AddProvider(wizard)) =
                                    &mut this.submodal
                                    && wizard.api_protocol != chosen
                                {
                                    wizard.api_protocol = chosen;
                                    cx.notify();
                                }
                            },
                        )),
                    },
                    cx,
                );

                let mut fields =
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(12.0))
                        .w_full()
                        .child(FormField::new(
                            tr!(cx, "providers_page.display_name"),
                            wizard.inputs.name.clone(),
                        ));

                for field in runtime_fields {
                    fields = fields.child(FormField::new(field.label, field.control));
                }

                if let Some(verify_snap) = &wizard.verify_result {
                    fields = fields.child(render_verify_banner(verify_snap, cx));
                }

                let can_create = !wizard.inputs.name.read(cx).text().trim().is_empty();

                self.submodal_dialog(
                    "add-provider-wizard-step2",
                    px(560.0),
                    tr!(cx, "providers_page.wizard_title"),
                    cx,
                )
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
                        .child(ModalFooter::new(
                            verify_action_button(
                                "wizard-verify-btn",
                                wizard.verifying,
                                UiSize::Md,
                                cx,
                                cx.listener(|this, _event, _window, cx| {
                                    this.verify_wizard_draft(cx);
                                }),
                            ),
                            Button::new("wizard-create-btn", tr!(cx, "common.create"))
                                .size(UiSize::Md)
                                .primary()
                                .disabled(!can_create)
                                .on_click(cx.listener(|this, _event, _window, cx| {
                                    this.submit_wizard(cx);
                                })),
                        )),
                )
                .into_any_element()
            }
        }
    }
}
