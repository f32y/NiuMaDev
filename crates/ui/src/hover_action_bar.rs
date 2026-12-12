use std::rc::Rc;

use gpui::{
    AnimationExt, AnimationPhase, App, ClickEvent, InteractiveElement, IntoElement, ParentElement,
    Pixels, RenderOnce, SharedString, SpringAnimation, SpringConfig, StatefulInteractiveElement,
    Styled, Window, div, px, svg,
};

use crate::assets::IconName;
use crate::theme::ActiveTheme;
use crate::tooltip::tooltip_text;

/// Crisp critically-damped spring curve shared by hover-revealed micro-action bars.
pub const ACTION_FADE_SPRING: SpringConfig = SpringConfig::new(780.0, 56.0, 1.0);

type ClickHandler = Rc<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

/// One item inside a [`HoverActionBar`].
#[derive(Clone)]
pub enum HoverActionItem {
    Button {
        id: SharedString,
        icon: IconName,
        tooltip: SharedString,
        debug_selector: Option<SharedString>,
        on_click: Option<ClickHandler>,
    },
    Label {
        text: SharedString,
        margin_left: Pixels,
    },
}

impl HoverActionItem {
    pub fn button(
        id: impl Into<SharedString>,
        icon: IconName,
        tooltip: impl Into<SharedString>,
    ) -> Self {
        Self::Button {
            id: id.into(),
            icon,
            tooltip: tooltip.into(),
            debug_selector: None,
            on_click: None,
        }
    }

    pub fn label(text: impl Into<SharedString>) -> Self {
        Self::Label {
            text: text.into(),
            margin_left: px(0.0),
        }
    }

    pub fn with_debug_selector(mut self, selector: impl Into<SharedString>) -> Self {
        if let Self::Button { debug_selector, .. } = &mut self {
            *debug_selector = Some(selector.into());
        }

        self
    }

    pub fn with_on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        if let Self::Button { on_click, .. } = &mut self {
            *on_click = Some(Rc::new(handler));
        }

        self
    }

    pub fn with_margin_left(mut self, margin: Pixels) -> Self {
        if let Self::Label { margin_left, .. } = &mut self {
            *margin_left = margin;
        }

        self
    }
}

type LazyItemsBuilder = Box<dyn Fn() -> Vec<HoverActionItem>>;

/// Spring-faded micro-action bar that unmounts its inner actions cleanly once faded out.
#[derive(IntoElement)]
pub struct HoverActionBar {
    animation_id: SharedString,
    visible: bool,
    height: Pixels,
    align_end: bool,
    padding_right: Option<Pixels>,
    margin_y: Option<Pixels>,
    debug_selector: Option<SharedString>,
    items: Vec<HoverActionItem>,
    items_builder: Option<LazyItemsBuilder>,
}

impl HoverActionBar {
    pub fn new(animation_id: impl Into<SharedString>, visible: bool) -> Self {
        Self {
            animation_id: animation_id.into(),
            visible,
            height: px(22.0),
            align_end: false,
            padding_right: None,
            margin_y: None,
            debug_selector: None,
            items: Vec::new(),
            items_builder: None,
        }
    }

    pub fn height(mut self, height: Pixels) -> Self {
        self.height = height;

        self
    }

    pub fn align_end(mut self) -> Self {
        self.align_end = true;

        self
    }

    pub fn pr(mut self, padding: Pixels) -> Self {
        self.padding_right = Some(padding);

        self
    }

    pub fn my(mut self, margin: Pixels) -> Self {
        self.margin_y = Some(margin);

        self
    }

    pub fn debug_selector(mut self, selector: impl Into<SharedString>) -> Self {
        self.debug_selector = Some(selector.into());

        self
    }

    pub fn item(mut self, item: HoverActionItem) -> Self {
        self.items.push(item);

        self
    }

    /// Defers item construction until the bar is actually visible or fading out, avoiding
    /// closure and timestamp allocations on every hidden row per frame.
    pub fn items_lazy(mut self, builder: impl Fn() -> Vec<HoverActionItem> + 'static) -> Self {
        self.items_builder = Some(Box::new(builder));

        self
    }
}

impl RenderOnce for HoverActionBar {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let hover_bg = theme.bg_control;
        let hover_fg = theme.fg_primary;
        let fg_muted = theme.fg_muted;
        let visible = self.visible;
        let debug_selector = self.debug_selector;
        let items = self.items;
        let items_builder = self.items_builder;

        let mut slot = div().flex().items_center().h(self.height);

        if self.align_end {
            slot = slot.justify_end();
        }

        if let Some(pr) = self.padding_right {
            slot = slot.pr(pr);
        }

        if let Some(my) = self.margin_y {
            slot = slot.my(my);
        }

        slot.with_spring(
            self.animation_id,
            SpringAnimation::new(ACTION_FADE_SPRING)
                .to(visible)
                .with_epsilon(0.01),
            move |slot, phase: AnimationPhase| {
                let alpha = phase.0.clamp(0.0, 1.0);

                if !visible && alpha <= 0.01 {
                    return slot;
                }

                let built_lazy = items_builder.as_ref().map(|build| build());
                let resolved_items: &[HoverActionItem] = built_lazy.as_deref().unwrap_or(&items);

                let mut actions = div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .h_full()
                    .opacity(alpha);

                if let Some(selector) = &debug_selector {
                    let selector = selector.clone();

                    actions = actions.debug_selector(move || selector.to_string());
                }

                for item in resolved_items {
                    match item {
                        HoverActionItem::Label { text, margin_left } => {
                            let mut label = div()
                                .text_size(px(12.0))
                                .text_color(fg_muted)
                                .opacity(0.65)
                                .whitespace_nowrap()
                                .child(text.clone());

                            if *margin_left > px(0.0) {
                                label = label.ml(*margin_left);
                            }

                            actions = actions.child(label);
                        }
                        HoverActionItem::Button {
                            id,
                            icon,
                            tooltip,
                            debug_selector,
                            on_click,
                        } => {
                            let btn_group = SharedString::from(format!("{id}-btn"));

                            let mut btn = div()
                                .id(id.clone())
                                .group(btn_group.clone())
                                .flex()
                                .items_center()
                                .justify_center()
                                .size(px(22.0))
                                .rounded(px(6.0))
                                .opacity(0.55)
                                .cursor_pointer()
                                .hover(move |s| s.bg(hover_bg).opacity(1.0))
                                .tooltip(tooltip_text(tooltip.clone()))
                                .child(
                                    svg()
                                        .path(icon.path())
                                        .size(px(13.5))
                                        .flex_shrink_0()
                                        .text_color(fg_muted)
                                        .group_hover(btn_group, move |s| s.text_color(hover_fg)),
                                );

                            if let Some(selector) = debug_selector {
                                let selector = selector.clone();

                                btn = btn.debug_selector(move || selector.to_string());
                            }

                            if let Some(handler) = on_click {
                                let handler = Rc::clone(handler);

                                btn = btn.on_click(move |event: &ClickEvent, window, cx| {
                                    handler(event, window, cx);
                                });
                            }

                            actions = actions.child(btn);
                        }
                    }
                }

                slot.child(actions)
            },
        )
    }
}
