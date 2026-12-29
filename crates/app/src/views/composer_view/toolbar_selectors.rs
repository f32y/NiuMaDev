//! Composer bottom-toolbar selectors (provider, mode) and primary send/stop action button.

use gpui::{AnyElement, ClickEvent, Context, FontWeight, IntoElement, ParentElement, Styled, px};
use nmd_base::id::ProviderId;
use nmd_chat_ui::ComposerActionButton;
use nmd_i18n::tr;
use nmd_protocol::chat::{ChatConfigOption, ChatPhase};
use nmd_storage::preferences::BusySubmitBehavior;
use nmd_storage::provider::ProviderConfig;
use nmd_ui::{
    ActiveTheme, Disableable, IconName, OVERLAY_PRIORITY_SELECT, ProviderIcon, ProviderLogo,
    Select, SelectAlign, SelectOption, UiSize, h_stack, tooltip_text,
};

use crate::utils::resolve_provider_config_logo;
use crate::views::composer_view::layout::dropdown_state;
use crate::views::composer_view::{ActiveDropdown, ComposerEvent, ComposerView};

impl ComposerView {
    fn toolbar_select(
        &self,
        id: &'static str,
        target: ActiveDropdown,
        options: Vec<SelectOption>,
        current_idx: usize,
        disabled: bool,
        cx: &Context<Self>,
    ) -> Select {
        let (mounted, open) = if disabled {
            (false, false)
        } else {
            dropdown_state(&self.dropdown, target)
        };

        let this_open = cx.entity();

        Select::new(id, options, current_idx, open)
            .mounted(mounted)
            .disabled(disabled)
            .compact(true)
            .open_upward(true)
            .align(SelectAlign::Left)
            .priority(OVERLAY_PRIORITY_SELECT)
            .on_open_change(move |next_open, window, cx| {
                this_open.update(cx, |this, cx| {
                    this.set_dropdown_open(target, *next_open, Some(window), cx);
                });
            })
    }

    pub(super) fn render_provider_selector(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let enabled: Vec<&ProviderConfig> = self.providers.iter().filter(|p| p.enabled).collect();

        if enabled.is_empty() {
            return None;
        }

        let current_idx = self
            .session
            .provider_id
            .as_ref()
            .and_then(|id| enabled.iter().position(|p| &p.id == id))
            .unwrap_or(0);
        let current = enabled[current_idx];

        if self.session.is_live {
            return Some(
                h_stack(6.0)
                    .h(px(28.0))
                    .px(px(8.0))
                    .rounded_full()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(cx.theme().fg_secondary)
                    .child(ProviderIcon::new(resolve_provider_config_logo(current)).size(px(14.0)))
                    .child(current.name.clone())
                    .into_any_element(),
            );
        }

        let options = enabled
            .iter()
            .map(|p| {
                SelectOption::new(p.name.clone()).leading_svg_path(
                    ProviderLogo::asset_path_or_fallback(resolve_provider_config_logo(p)),
                )
            })
            .collect();

        let ids: Vec<ProviderId> = enabled.iter().map(|p| p.id.clone()).collect();
        let this_select = cx.entity();

        Some(
            self.toolbar_select(
                "composer-provider-select",
                ActiveDropdown::Provider,
                options,
                current_idx,
                false,
                cx,
            )
            .on_select(move |idx, _, cx| {
                if let Some(id) = ids.get(*idx) {
                    this_select.update(cx, |this, cx| {
                        if this.session.provider_id.as_ref() != Some(id) {
                            cx.emit(ComposerEvent::SelectProvider(id.clone()));
                        }
                    });
                }
            })
            .into_any_element(),
        )
    }

    pub(super) fn render_mode_select(
        &self,
        option: &ChatConfigOption,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        if option.options.is_empty() {
            return None;
        }

        let current_idx = option
            .options
            .iter()
            .position(|e| e.value == option.current_value)
            .unwrap_or(0);

        let select_options = option
            .options
            .iter()
            .map(|e| {
                let opt = match &e.description {
                    Some(desc) => SelectOption::with_description(e.name.clone(), desc.clone()),
                    None => SelectOption::new(e.name.clone()),
                };

                opt.warn_highlight(e.is_elevated_permission)
            })
            .collect();

        let values: Vec<String> = option.options.iter().map(|e| e.value.clone()).collect();
        let locked = self.is_mode_locked();
        let this_select = cx.entity();
        let is_full_access = option
            .options
            .get(current_idx)
            .is_some_and(|e| e.is_elevated_permission);

        let mut select = self
            .toolbar_select(
                "composer-cfg-mode",
                ActiveDropdown::Mode,
                select_options,
                current_idx,
                locked,
                cx,
            )
            .leading_icon(IconName::Shield)
            .warn_highlight(is_full_access)
            .on_select(move |idx, _, cx| {
                if let Some(value) = values.get(*idx).cloned() {
                    this_select.update(cx, |this, cx| {
                        if !this.is_mode_locked() {
                            cx.emit(ComposerEvent::SetMode(value));
                        }
                    });
                }
            });

        if locked {
            select = select.tooltip(tooltip_text(tr!(cx, "composer.mode_locked_working")));
        }

        Some(select.into_any_element())
    }

    pub(super) fn render_action_button(
        &mut self,
        running: bool,
        has_content: bool,
        is_editing_queued: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let cancelling = self.session.phase == ChatPhase::Cancelling;

        if (running || cancelling) && !has_content && !is_editing_queued {
            let tip = if cancelling {
                tr!(cx, "chat.stopping")
            } else {
                tr!(cx, "composer.stop")
            };

            return ComposerActionButton::stop("composer-stop-btn")
                .size(UiSize::Md)
                .disabled(cancelling)
                .tooltip(tip)
                .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                    cx.emit(ComposerEvent::CancelTurn);
                }))
                .into_any_element();
        }

        let is_client_command = self.last_input_is_client_command;
        let workspace_missing = self.is_workspace_missing();

        let (tip, action_icon) = if is_editing_queued {
            (tr!(cx, "composer.editing_queued_save"), IconName::Check)
        } else if workspace_missing {
            (tr!(cx, "composer.workspace_required"), IconName::ArrowUp)
        } else if is_client_command {
            (tr!(cx, "composer.run_command"), IconName::ArrowUp)
        } else if running && self.prefs.busy_submit_behavior == BusySubmitBehavior::Steer {
            (tr!(cx, "composer.steer_send"), IconName::ArrowUp)
        } else if running || cancelling {
            (tr!(cx, "composer.queue_send"), IconName::ArrowUp)
        } else {
            (tr!(cx, "composer.send"), IconName::ArrowUp)
        };

        ComposerActionButton::send("composer-send-btn")
            .size(UiSize::Md)
            .icon(action_icon)
            .disabled(!has_content || workspace_missing)
            .tooltip(tip)
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                this.submit_current(window, cx);
            }))
            .into_any_element()
    }
}
