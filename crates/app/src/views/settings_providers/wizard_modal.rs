//! Add-Provider wizard modal state, template selection, verification, and rendering.

use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, App, AppContext, ClickEvent, Context, ElementId, Entity, FontWeight,
    InteractiveElement, IntoElement, ParentElement, ScrollHandle, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Window, div, px,
};
use nmd_app_core::providers_form::apply_text_fields_to_options;
use nmd_base::id::ProviderId;
use nmd_chat::harness::{HarnessRegistry, HarnessTemplate, HarnessTemplateGroup};
use nmd_i18n::tr;
use nmd_protocol::provider::{ProviderApiProtocol, ProviderStatusSnapshot};
use nmd_storage::provider::{ProviderApiConfig, ProviderConfig};
use nmd_ui::{
    ActiveTheme, Button, Disableable, FormField, IconName, ModalFooter, ProviderIcon, ProviderLogo,
    Scrollbar, SecretInputField, StyledExt, TextInputEvent, TextInputView, Theme, UiSize,
    h_between, h_stack, text_el, tokenize_search_query, tokens_match_any, v_flex, v_stack,
};
use uuid::Uuid;

use crate::utils::resolve_provider_logo;
use crate::views::settings_helpers::{
    OverlayToastExt, eq_trimmed_ascii_lower, pick_path_into_input, probe_provider_and_warm_models,
};
use crate::views::settings_providers::helpers::{
    ProviderRuntimeFieldsSpec, ProviderRuntimeInputs, RuntimeFieldsMode,
    build_provider_runtime_fields, custom_api_endpoint_placeholder, render_verify_banner,
    verify_action_button,
};
use crate::views::settings_providers::{ProvidersSettingsPanel, ProvidersSubmodal, RailSelection};

struct IndexedWizardTemplate {
    template: HarnessTemplate,
    label_lower: String,
    id_lower: String,
    command_lower: String,
    logo: Option<ProviderLogo>,
}

struct WizardTemplateCatalog {
    native: Vec<IndexedWizardTemplate>,
    acp: Vec<IndexedWizardTemplate>,
}

impl WizardTemplateCatalog {
    fn from_registry(harnesses: &HarnessRegistry) -> Self {
        let mut native = Vec::new();
        let mut acp = Vec::new();

        for harness in harnesses.all() {
            for &template in harness.templates() {
                let logo = match template.group {
                    HarnessTemplateGroup::Native => {
                        resolve_provider_logo(Some(template.ty), Some(template.icon))
                    }
                    HarnessTemplateGroup::AcpPreset => ProviderLogo::from_icon_key(template.icon),
                };

                let entry = IndexedWizardTemplate {
                    template,
                    label_lower: template.label.to_ascii_lowercase(),
                    id_lower: template
                        .preset_id
                        .unwrap_or(template.ty.as_str())
                        .to_ascii_lowercase(),
                    command_lower: template.default_command.to_ascii_lowercase(),
                    logo,
                };

                match template.group {
                    HarnessTemplateGroup::Native => native.push(entry),
                    HarnessTemplateGroup::AcpPreset => acp.push(entry),
                }
            }
        }

        Self { native, acp }
    }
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

    h_stack(8.0)
        .id(id)
        .w(px(142.0))
        .pad_xy(10.0, 9.0)
        .surface(10.0, theme.border_subtle, theme.bg_panel)
        .cursor_pointer()
        .hover(move |style| style.bg(hover_bg))
        .on_click(on_click)
        .child(ProviderIcon::new(logo).size(px(16.0)))
        .child(
            v_flex()
                .min_w_0()
                .child(
                    text_el(12.5, theme.fg_primary, label)
                        .truncate()
                        .font_weight(FontWeight::MEDIUM),
                )
                .when_some(subtitle, |el, cmd| {
                    el.child(
                        text_el(10.5, theme.fg_muted, cmd)
                            .font_family(theme.mono_font_family.clone()),
                    )
                }),
        )
        .into_any_element()
}

fn template_group(title: SharedString, grid: impl IntoElement, theme: &Theme) -> AnyElement {
    v_stack(8.0)
        .child(text_el(11.5, theme.fg_muted, title).font_weight(FontWeight::SEMIBOLD))
        .child(grid)
        .into_any_element()
}

pub(super) enum WizardStep {
    ChooseTemplate,
    Configure,
}

pub(super) struct AddProviderWizard {
    pub(super) step: WizardStep,
    pub(super) template: Option<HarnessTemplate>,
    catalog: WizardTemplateCatalog,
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

        self.filtered_native.clear();

        self.filtered_native.extend(
            self.catalog
                .native
                .iter()
                .enumerate()
                .filter(|(_, item)| tokens_match_any(&[&item.label_lower], &tokens))
                .map(|(idx, _)| idx),
        );

        self.filtered_acp.clear();

        self.filtered_acp.extend(
            self.catalog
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
        let harnesses = self.store.read(cx).runtime().harnesses().clone();
        let search_input = cx.new(|cx| {
            TextInputView::with_search(tr!(cx, "providers_page.wizard_search_placeholder"), cx)
        });
        let inputs = ProviderRuntimeInputs::new(&harnesses, None, false, cx);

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

        let catalog = WizardTemplateCatalog::from_registry(&harnesses);
        let native_len = catalog.native.len();
        let acp_len = catalog.acp.len();

        self.submodal = Some(ProvidersSubmodal::AddProvider(Box::new(
            AddProviderWizard {
                step: WizardStep::ChooseTemplate,
                template: None,
                catalog,
                search_input,
                filter_query_lower: String::new(),
                filtered_native: (0..native_len).collect(),
                filtered_acp: (0..acp_len).collect(),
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
        template: HarnessTemplate,
        cx: &mut Context<Self>,
    ) {
        let harnesses = self.store.read(cx).runtime().harnesses().clone();

        let Some(harness) = harnesses.get(template.ty) else {
            return;
        };

        let (default_name, default_cmd, initial_binary, args_str) = match template.group {
            HarnessTemplateGroup::Native => (
                harness.descriptor().profile_default_name,
                template.default_command,
                "",
                String::new(),
            ),
            HarnessTemplateGroup::AcpPreset => (
                template.label,
                template.default_command,
                template.default_command,
                template.default_args.join(" "),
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

        let default_options = harness.default_options(template.preset_id);
        let endpoint_ph = custom_api_endpoint_placeholder(&harnesses, &default_options);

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
        let store_ref = self.store.read(cx);
        let harness = store_ref.runtime().harnesses().get(template.ty)?;
        let fields = wizard.inputs.text_fields(false, String::new(), cx);
        let name = fields.name.trim().to_string();

        let next_sort = store_ref
            .providers()
            .iter()
            .map(|p| p.sort_order)
            .max()
            .unwrap_or(0)
            .saturating_add(1);

        let id_prefix = template
            .preset_id
            .unwrap_or_else(|| harness.descriptor().id_prefix);
        let icon = template.icon.to_string();
        let mut options = harness.default_options(template.preset_id);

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
                let mut native_grid = div().flex().flex_wrap().gap(px(8.0)).w_full();

                for &idx in &wizard.filtered_native {
                    let item = &wizard.catalog.native[idx];
                    let template = item.template;

                    native_grid = native_grid.child(template_card(
                        ("wizard-native-card", idx),
                        item.logo,
                        template.label,
                        None,
                        theme,
                        cx.listener(move |this, _event, _window, cx| {
                            this.select_wizard_template(template, cx);
                        }),
                    ));
                }

                let mut acp_grid = div().flex().flex_wrap().gap(px(8.0)).w_full();

                for &idx in &wizard.filtered_acp {
                    let item = &wizard.catalog.acp[idx];
                    let template = item.template;

                    acp_grid = acp_grid.child(template_card(
                        ("wizard-acp-card", idx),
                        item.logo,
                        template.label,
                        Some(template.default_command),
                        theme,
                        cx.listener(move |this, _event, _window, cx| {
                            this.select_wizard_template(template, cx);
                        }),
                    ));
                }

                let body = v_stack(12.0)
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
                let harnesses = self.store.read(cx).runtime().harnesses();

                let Some(default_opts) = wizard.template.and_then(|tpl| {
                    harnesses
                        .get(tpl.ty)
                        .map(|h| h.default_options(tpl.preset_id))
                }) else {
                    return div().into_any_element();
                };

                let dir_input = wizard.inputs.dir.clone();
                let panel_for_dir = cx.entity().clone();

                let runtime_fields = build_provider_runtime_fields(
                    ProviderRuntimeFieldsSpec {
                        harnesses,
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

                let mut fields = v_stack(12.0).w_full().child(FormField::new(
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
                    h_between()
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
