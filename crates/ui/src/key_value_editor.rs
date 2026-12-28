//! Reusable key-value pair list editor supporting both compact env/header lists and
//! rich table rows with optional secret masking and leading controls.

use gpui::{
    AnyElement, App, ClickEvent, ElementId, InteractiveElement, IntoElement, ParentElement, Pixels,
    RenderOnce, SharedString, Styled, Window, div, px,
};

use crate::assets::IconName;
use crate::button::{Button, IconButton};
use crate::styled_ext::{StyledExt, UiSize, h_stack, text_el, v_stack};
use crate::theme::ActiveTheme;
use crate::tooltip::tooltip_text;

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

type DebugSelectorFn = Box<dyn Fn() -> String + 'static>;

struct MaskToggleSpec {
    id: ElementId,
    revealed: bool,
    show_tooltip: SharedString,
    hide_tooltip: SharedString,
    on_toggle: ClickHandler,
}

/// Single editable key-value row rendered inside [`KeyValueEditor`].
#[derive(IntoElement)]
pub struct KeyValueRow {
    key_input: AnyElement,
    value_input: AnyElement,
    key_width: Pixels,
    leading: Option<AnyElement>,
    trailing: Vec<AnyElement>,
    mask_toggle: Option<MaskToggleSpec>,
    remove: Option<(ElementId, ClickHandler)>,
    debug_selector: Option<DebugSelectorFn>,
}

impl KeyValueRow {
    pub fn new(key_input: impl IntoElement, value_input: impl IntoElement) -> Self {
        Self {
            key_input: key_input.into_any_element(),
            value_input: value_input.into_any_element(),
            key_width: px(150.0),
            leading: None,
            trailing: Vec::new(),
            mask_toggle: None,
            remove: None,
            debug_selector: None,
        }
    }

    pub fn key_width(mut self, width: Pixels) -> Self {
        self.key_width = width;
        self
    }

    pub fn leading(mut self, leading: impl IntoElement) -> Self {
        self.leading = Some(leading.into_any_element());
        self
    }

    pub fn trailing(mut self, trailing: impl IntoElement) -> Self {
        self.trailing.push(trailing.into_any_element());
        self
    }

    pub fn mask_toggle(
        mut self,
        id: impl Into<ElementId>,
        revealed: bool,
        show_tooltip: impl Into<SharedString>,
        hide_tooltip: impl Into<SharedString>,
        on_toggle: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.mask_toggle = Some(MaskToggleSpec {
            id: id.into(),
            revealed,
            show_tooltip: show_tooltip.into(),
            hide_tooltip: hide_tooltip.into(),
            on_toggle: Box::new(on_toggle),
        });

        self
    }

    pub fn remove_button(
        mut self,
        id: impl Into<ElementId>,
        on_remove: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.remove = Some((id.into(), Box::new(on_remove)));
        self
    }

    pub fn debug_selector(mut self, selector: impl Fn() -> String + 'static) -> Self {
        self.debug_selector = Some(Box::new(selector));
        self
    }
}

impl RenderOnce for KeyValueRow {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let mut row = h_stack(6.0);

        if let Some(selector) = self.debug_selector {
            row = row.debug_selector(selector);
        }
        if let Some(leading) = self.leading {
            row = row.child(div().flex_shrink_0().child(leading));
        }

        row = row
            .child(
                div()
                    .w(self.key_width)
                    .flex_shrink_0()
                    .child(self.key_input),
            )
            .child(div().flex_min_w_0().child(self.value_input));

        if let Some(mask) = self.mask_toggle {
            let icon = if mask.revealed {
                IconName::EyeOff
            } else {
                IconName::Eye
            };

            let tip = if mask.revealed {
                mask.hide_tooltip
            } else {
                mask.show_tooltip
            };

            let debug_id = mask.id.clone();

            row = row.child(
                IconButton::new(mask.id, icon)
                    .size(UiSize::Sm)
                    .ghost()
                    .debug_selector(move || debug_id.to_string())
                    .tooltip(tooltip_text(tip))
                    .on_click(move |ev, window, cx| (mask.on_toggle)(ev, window, cx)),
            );
        }

        for extra in self.trailing {
            row = row.child(div().flex_shrink_0().child(extra));
        }

        if let Some((id, on_remove)) = self.remove {
            let debug_id = id.clone();

            row = row.child(
                IconButton::new(id, IconName::X)
                    .size(UiSize::Sm)
                    .ghost()
                    .debug_selector(move || debug_id.to_string())
                    .on_click(move |ev, window, cx| on_remove(ev, window, cx)),
            );
        }

        row
    }
}

/// Vertical key-value pair editor with optional header, empty placeholder, and add button.
#[derive(IntoElement)]
pub struct KeyValueEditor {
    header: Option<AnyElement>,
    rows: Vec<KeyValueRow>,
    empty_label: Option<SharedString>,
    add_button: Option<(ElementId, SharedString, ClickHandler)>,
    gap: Pixels,
    debug_selector: Option<DebugSelectorFn>,
}

impl KeyValueEditor {
    pub fn new(rows: Vec<KeyValueRow>) -> Self {
        Self {
            header: None,
            rows,
            empty_label: None,
            add_button: None,
            gap: px(6.0),
            debug_selector: None,
        }
    }

    pub fn header(mut self, header: impl IntoElement) -> Self {
        self.header = Some(header.into_any_element());
        self
    }

    pub fn empty_label(mut self, label: impl Into<SharedString>) -> Self {
        self.empty_label = Some(label.into());
        self
    }

    pub fn add_button(
        mut self,
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        on_add: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.add_button = Some((id.into(), label.into(), Box::new(on_add)));
        self
    }

    pub fn gap(mut self, gap: Pixels) -> Self {
        self.gap = gap;
        self
    }

    pub fn debug_selector(mut self, selector: impl Fn() -> String + 'static) -> Self {
        self.debug_selector = Some(Box::new(selector));
        self
    }
}

impl RenderOnce for KeyValueEditor {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let mut col = v_stack(f32::from(self.gap)).w_full();

        if let Some(selector) = self.debug_selector {
            col = col.debug_selector(selector);
        }
        if let Some(header) = self.header {
            col = col.child(header);
        }

        if self.rows.is_empty() {
            if let Some(empty) = self.empty_label {
                col = col.child(text_el(11.5, theme.fg_muted, empty));
            }
        } else {
            for row in self.rows {
                col = col.child(row);
            }
        }

        if let Some((id, label, on_add)) = self.add_button {
            let debug_id = id.clone();

            col = col.child(
                div().pt(px(2.0)).child(
                    Button::new(id, label)
                        .size(UiSize::Xs)
                        .secondary()
                        .icon(IconName::Plus)
                        .debug_selector(move || debug_id.to_string())
                        .on_click(move |ev, window, cx| on_add(ev, window, cx)),
                ),
            );
        }

        col
    }
}
