//! Independent GPUI sub-view for collapsible sidebar section headers with spring-faded trailing
//! action buttons and window-exit-safe hover tracking.
//!
//! Keeping hover state inside a dedicated entity ensures hovering a 26px section header never
//! redraws the sibling list or tree mounted below it.

use gpui::{
    AnimationExt, AnimationPhase, Context, EventEmitter, FontWeight, InteractiveElement,
    IntoElement, MouseButton, ParentElement, Pixels, Render, SharedString, SpringAnimation,
    StatefulInteractiveElement, Styled, Subscription, Window, div, px,
};

use crate::assets::IconName;
use crate::badge::Badge;
use crate::button::IconButton;
use crate::collapsible::render_rotating_chevron;
use crate::hover_action_bar::ACTION_FADE_SPRING;
use crate::hover_tracker::window_hover_tracker;
use crate::styled_ext::{UiSize, UiTone, center_box};
use crate::theme::{ActiveTheme, Theme};
use crate::tooltip::tooltip_text;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SectionHeaderEvent {
    Toggle,
    ActionClicked,
}

#[derive(Clone, Debug)]
pub struct CollapsibleSectionHeaderConfig {
    pub id_prefix: SharedString,
    pub title: SharedString,
    pub action_icon: Option<IconName>,
    pub action_tooltip: Option<SharedString>,
    pub header_selector: Option<SharedString>,
    pub toggle_selector: Option<SharedString>,
    pub action_selector: Option<SharedString>,
    pub margin_top: Pixels,
    pub margin_bottom: Pixels,
}

impl CollapsibleSectionHeaderConfig {
    pub fn new(id_prefix: impl Into<SharedString>, title: impl Into<SharedString>) -> Self {
        Self {
            id_prefix: id_prefix.into(),
            title: title.into(),
            action_icon: None,
            action_tooltip: None,
            header_selector: None,
            toggle_selector: None,
            action_selector: None,
            margin_top: px(8.0),
            margin_bottom: px(2.0),
        }
    }

    pub fn action(mut self, icon: IconName, tooltip: impl Into<SharedString>) -> Self {
        self.action_icon = Some(icon);
        self.action_tooltip = Some(tooltip.into());
        self
    }

    pub fn header_selector(mut self, selector: impl Into<SharedString>) -> Self {
        self.header_selector = Some(selector.into());
        self
    }

    pub fn toggle_selector(mut self, selector: impl Into<SharedString>) -> Self {
        self.toggle_selector = Some(selector.into());
        self
    }

    pub fn action_selector(mut self, selector: impl Into<SharedString>) -> Self {
        self.action_selector = Some(selector.into());
        self
    }

    pub fn margin_y(mut self, top: Pixels, bottom: Pixels) -> Self {
        self.margin_top = top;
        self.margin_bottom = bottom;
        self
    }
}

pub struct CollapsibleSectionHeader {
    config: CollapsibleSectionHeaderConfig,
    section_group: SharedString,
    header_id: SharedString,
    toggle_id: SharedString,
    chevron_id: SharedString,
    action_anim_id: SharedString,
    action_btn_id: SharedString,
    open: bool,
    badge: Option<(SharedString, UiTone)>,
    hovered: bool,
    mouse_exited_window: bool,
    _theme_sub: Subscription,
}

impl EventEmitter<SectionHeaderEvent> for CollapsibleSectionHeader {}

impl CollapsibleSectionHeader {
    pub fn new(config: CollapsibleSectionHeaderConfig, open: bool, cx: &mut Context<Self>) -> Self {
        let theme_sub = cx.observe_global::<Theme>(|_this, cx| cx.notify());
        let prefix = &config.id_prefix;
        let section_group = SharedString::from(format!("{prefix}-section"));
        let header_id = SharedString::from(format!("{prefix}-header"));
        let toggle_id = SharedString::from(format!("{prefix}-toggle"));
        let chevron_id = SharedString::from(format!("{prefix}-chevron"));
        let action_anim_id = SharedString::from(format!("{prefix}-action-fade"));

        let action_btn_id = config
            .action_selector
            .clone()
            .unwrap_or_else(|| SharedString::from(format!("{prefix}-action")));

        Self {
            config,
            section_group,
            header_id,
            toggle_id,
            chevron_id,
            action_anim_id,
            action_btn_id,
            open,
            badge: None,
            hovered: false,
            mouse_exited_window: false,
            _theme_sub: theme_sub,
        }
    }

    pub fn set_open(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.open != open {
            self.open = open;
            cx.notify();
        }
    }

    pub fn set_title(&mut self, title: impl Into<SharedString>, cx: &mut Context<Self>) {
        let next = title.into();

        if self.config.title != next {
            self.config.title = next;
            cx.notify();
        }
    }

    pub fn set_action_tooltip(&mut self, tooltip: Option<SharedString>, cx: &mut Context<Self>) {
        if self.config.action_tooltip != tooltip {
            self.config.action_tooltip = tooltip;
            cx.notify();
        }
    }

    pub fn set_badge(&mut self, badge: Option<(SharedString, UiTone)>, cx: &mut Context<Self>) {
        if self.badge != badge {
            self.badge = badge;
            cx.notify();
        }
    }

    pub fn clear_hover(&mut self, cx: &mut Context<Self>) {
        self.mouse_exited_window = false;
        self.set_hovered(false, cx);
    }

    pub fn is_hovered(&self) -> bool {
        self.hovered
    }

    fn sync_pointer_state(
        &mut self,
        hovered: bool,
        mouse_exited_window: bool,
        cx: &mut Context<Self>,
    ) {
        self.mouse_exited_window = mouse_exited_window;
        self.set_hovered(hovered, cx);
    }

    fn set_hovered(&mut self, hovered: bool, cx: &mut Context<Self>) {
        if self.hovered == hovered {
            return;
        }

        self.hovered = hovered;
        cx.notify();
    }
}

impl Render for CollapsibleSectionHeader {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let section_group = self.section_group.clone();
        let header_id = self.header_id.clone();
        let toggle_id = self.toggle_id.clone();
        let chevron_id = self.chevron_id.clone();
        let section_open = self.open;
        let show_action = self.hovered;
        let section_fg = theme.fg_primary.opacity(0.50);
        let section_hover_fg = theme.fg_secondary;

        let mut chevron_wrap = center_box()
            .flex_shrink_0()
            .group_hover(section_group.clone(), |style| style.opacity(1.0))
            .child(render_rotating_chevron(
                chevron_id,
                section_open,
                px(12.0),
                section_fg,
            ));

        if section_open {
            chevron_wrap = chevron_wrap.opacity(0.0);
        }

        let mut toggle = div()
            .id(toggle_id)
            .flex()
            .items_center()
            .gap(px(4.0))
            .min_w_0()
            .cursor_pointer()
            .text_size(px(12.0))
            .font_weight(FontWeight::MEDIUM)
            .text_color(section_fg)
            .hover(move |style| style.text_color(section_hover_fg))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|_this, _event, window, cx| {
                    window.prevent_default();
                    cx.emit(SectionHeaderEvent::Toggle);
                }),
            )
            .child(self.config.title.clone());

        if let Some(selector) = self.config.toggle_selector.clone() {
            toggle = toggle.debug_selector(move || selector.to_string());
        }

        if let Some((badge_label, badge_tone)) = &self.badge {
            toggle = toggle.child(Badge::new(badge_label.clone()).tone(*badge_tone).compact());
        }

        toggle = toggle.child(chevron_wrap);

        let hover_sync_tracker = window_hover_tracker(
            cx.entity(),
            |this| this.hovered,
            |this| this.mouse_exited_window,
            Self::sync_pointer_state,
        );

        let mut header = div()
            .id(header_id)
            .group(section_group)
            .relative()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(4.0))
            .h(px(26.0))
            .mt(self.config.margin_top)
            .mb(self.config.margin_bottom)
            .pl(px(8.0))
            .pr(px(2.0))
            .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                if *hovered && this.mouse_exited_window {
                    return;
                }

                this.set_hovered(*hovered, cx);
            }))
            .child(hover_sync_tracker)
            .child(toggle);

        if let Some(selector) = self.config.header_selector.clone() {
            header = header.debug_selector(move || selector.to_string());
        }

        if let Some(action_icon) = self.config.action_icon {
            let action_btn_size = UiSize::Xs.height();
            let anim_id = self.action_anim_id.clone();
            let btn_id = self.action_btn_id.clone();
            let action_selector = self.config.action_selector.clone();
            let action_tooltip = self.config.action_tooltip.clone();
            let entity = cx.entity();

            let action_slot = center_box()
                .size(action_btn_size)
                .flex_shrink_0()
                .with_spring(
                    anim_id,
                    SpringAnimation::new(ACTION_FADE_SPRING)
                        .to(show_action)
                        .with_epsilon(0.01),
                    move |slot, phase: AnimationPhase| {
                        let alpha = phase.0.clamp(0.0, 1.0);

                        if !show_action && alpha <= 0.01 {
                            return slot;
                        }

                        let entity_click = entity.clone();

                        let mut btn = IconButton::new(btn_id.clone(), action_icon)
                            .size(UiSize::Xs)
                            .ghost()
                            .on_click(move |_event, _window, cx| {
                                entity_click.update(cx, |_this, cx| {
                                    cx.emit(SectionHeaderEvent::ActionClicked);
                                });
                            });

                        if let Some(tip) = action_tooltip.clone() {
                            btn = btn.tooltip(tooltip_text(tip));
                        }

                        let mut wrap = div().opacity(alpha).child(btn);

                        if let Some(sel) = action_selector.clone() {
                            wrap = wrap.debug_selector(move || sel.to_string());
                        }

                        slot.child(wrap)
                    },
                );

            header = header.child(action_slot);
        }

        header
    }
}
