use gpui::{
    AnyElement, App, FontWeight, InteractiveElement, IntoElement, ParentElement, RenderOnce,
    SharedString, Styled, Window, div, px,
};

use crate::styled_ext::{
    StyledExt, UiSize, h_between_gap, h_stack, h_wrap, text_el, v_flex, v_stack,
};
use crate::theme::ActiveTheme;

/// Grouped setting card stacking rows separated by delicate 1px hairlines, or wrapping a custom
/// body element under the unified section heading and optional trailing header action.
#[derive(IntoElement)]
pub struct SettingGroup {
    title: Option<SharedString>,
    subtitle: Option<SharedString>,
    header_action: Option<AnyElement>,
    rows: Vec<AnyElement>,
    custom_body: Option<AnyElement>,
}

impl SettingGroup {
    pub fn new() -> Self {
        Self {
            title: None,
            subtitle: None,
            header_action: None,
            rows: Vec::new(),
            custom_body: None,
        }
    }

    pub fn title(self, title: impl Into<SharedString>) -> Self {
        self.title_inner(title.into())
    }

    #[inline(never)]
    fn title_inner(mut self, title: SharedString) -> Self {
        self.title = Some(title);
        self
    }

    pub fn subtitle(self, subtitle: impl Into<SharedString>) -> Self {
        self.subtitle_inner(subtitle.into())
    }

    #[inline(never)]
    fn subtitle_inner(mut self, subtitle: SharedString) -> Self {
        self.subtitle = Some(subtitle);
        self
    }

    pub fn header_action(self, action: impl IntoElement) -> Self {
        self.header_action_inner(action.into_any_element())
    }

    #[inline(never)]
    fn header_action_inner(mut self, action: AnyElement) -> Self {
        self.header_action = Some(action);
        self
    }

    pub fn optional_header_action(mut self, action: Option<AnyElement>) -> Self {
        self.header_action = action;
        self
    }

    pub fn row(self, row: impl IntoElement) -> Self {
        self.push_row(row.into_any_element())
    }

    #[inline(never)]
    fn push_row(mut self, row: AnyElement) -> Self {
        self.rows.push(row);
        self
    }

    /// Replaces the default bordered row card with a custom body element rendered below the header.
    pub fn body(self, body: impl IntoElement) -> Self {
        self.body_inner(body.into_any_element())
    }

    #[inline(never)]
    fn body_inner(mut self, body: AnyElement) -> Self {
        self.custom_body = Some(body);
        self
    }
}

impl Default for SettingGroup {
    fn default() -> Self {
        Self::new()
    }
}

impl RenderOnce for SettingGroup {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();

        let body: AnyElement = if let Some(custom) = self.custom_body {
            custom
        } else {
            let row_count = self.rows.len();

            let mut card =
                v_flex()
                    .w_full()
                    .min_w_0()
                    .surface(12.0, theme.border_subtle, theme.bg_panel);

            for (index, row) in self.rows.into_iter().enumerate() {
                let mut wrapper = div().w_full().min_w_0();

                if index + 1 < row_count {
                    wrapper = wrapper.border_b_1().border_color(theme.border_subtle);
                }

                card = card.child(wrapper.child(row));
            }

            card.into_any_element()
        };

        if self.title.is_none() && self.subtitle.is_none() && self.header_action.is_none() {
            return body;
        }

        let mut header_labels = v_stack(3.0).flex_min_w_0();

        if let Some(title) = self.title {
            header_labels = header_labels
                .child(text_el(14.0, theme.fg_primary, title).font_weight(FontWeight::SEMIBOLD));
        }

        if let Some(subtitle) = self.subtitle {
            header_labels = header_labels.child(text_el(12.5, theme.fg_muted, subtitle));
        }

        let header: AnyElement = if let Some(action) = self.header_action {
            h_between_gap(8.0)
                .w_full()
                .child(header_labels)
                .child(div().flex_shrink_0().child(action))
                .into_any_element()
        } else {
            header_labels.into_any_element()
        };

        v_stack(10.0)
            .w_full()
            .min_w_0()
            .child(header)
            .child(body)
            .into_any_element()
    }
}

/// Single setting row with title, optional description, and a right-aligned or stacked control slot.
#[derive(IntoElement)]
pub struct SettingRow {
    title: SharedString,
    description: Option<SharedString>,
    leading_icon: Option<AnyElement>,
    leading_control: Option<AnyElement>,
    header_action: Option<AnyElement>,
    control: Option<AnyElement>,
    control_debug_selector: Option<SharedString>,
    stacked: bool,
    compact: bool,
}

impl SettingRow {
    pub fn new(title: impl Into<SharedString>) -> Self {
        Self::new_inner(title.into())
    }

    #[inline(never)]
    fn new_inner(title: SharedString) -> Self {
        Self {
            title,
            description: None,
            leading_icon: None,
            leading_control: None,
            header_action: None,
            control: None,
            control_debug_selector: None,
            stacked: false,
            compact: false,
        }
    }

    pub fn description(self, description: impl Into<SharedString>) -> Self {
        self.description_inner(description.into())
    }

    #[inline(never)]
    fn description_inner(mut self, description: SharedString) -> Self {
        self.description = Some(description);
        self
    }

    pub fn leading_icon(self, icon: impl IntoElement) -> Self {
        self.leading_icon_inner(icon.into_any_element())
    }

    #[inline(never)]
    fn leading_icon_inner(mut self, icon: AnyElement) -> Self {
        self.leading_icon = Some(icon);
        self
    }

    /// Places a secondary element immediately to the left of the primary control.
    pub fn leading_control(self, control: impl IntoElement) -> Self {
        self.leading_control_inner(control.into_any_element())
    }

    #[inline(never)]
    fn leading_control_inner(mut self, control: AnyElement) -> Self {
        self.leading_control = Some(control);
        self
    }

    pub fn header_action(self, action: impl IntoElement) -> Self {
        self.header_action_inner(action.into_any_element())
    }

    #[inline(never)]
    fn header_action_inner(mut self, action: AnyElement) -> Self {
        self.header_action = Some(action);
        self
    }

    pub fn control(self, control: impl IntoElement) -> Self {
        self.control_inner(control.into_any_element())
    }

    #[inline(never)]
    fn control_inner(mut self, control: AnyElement) -> Self {
        self.control = Some(control);
        self
    }

    /// Attaches a `debug_selector` wrapper directly around the primary control slot.
    pub fn control_debug_selector(self, selector: impl Into<SharedString>) -> Self {
        self.control_debug_selector_inner(selector.into())
    }

    #[inline(never)]
    fn control_debug_selector_inner(mut self, selector: SharedString) -> Self {
        self.control_debug_selector = Some(selector);
        self
    }

    /// Places the control below the label block at full row width for multi-item pickers.
    pub fn stacked(mut self) -> Self {
        self.stacked = true;
        self
    }

    pub fn compact(mut self) -> Self {
        self.compact = true;
        self
    }
}

impl RenderOnce for SettingRow {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();

        let (pad_x, pad_y) = if self.compact {
            (12.0, 9.0)
        } else {
            (16.0, 13.0)
        };

        let title_line = h_wrap(6.0).child(
            text_el(
                if self.compact { 13.0 } else { 13.5 },
                theme.fg_primary,
                self.title,
            )
            .font_weight(FontWeight::MEDIUM),
        );

        let mut labels = v_stack(3.0)
            .min_w(if self.stacked { px(0.0) } else { px(120.0) })
            .flex_1()
            .child(title_line);

        if let Some(description) = self.description {
            labels = labels.child(text_el(
                if self.compact { 12.0 } else { 12.5 },
                theme.fg_muted,
                description,
            ));
        }

        let label_block = if let Some(icon) = self.leading_icon {
            h_stack(10.0)
                .flex_1()
                .min_w(if self.stacked { px(0.0) } else { px(120.0) })
                .child(div().flex_shrink_0().child(icon))
                .child(labels)
        } else {
            labels
        };

        let control = self.control.map(|ctrl| {
            let primary: AnyElement = match self.control_debug_selector {
                Some(sel) => div()
                    .debug_selector(move || sel.to_string())
                    .child(ctrl)
                    .into_any_element(),
                None => ctrl,
            };

            match self.leading_control {
                Some(leading) => h_stack(8.0)
                    .child(leading)
                    .child(primary)
                    .into_any_element(),
                None => primary,
            }
        });

        if self.stacked {
            let mut header = h_between_gap(12.0)
                .w_full()
                .min_h(UiSize::Xs.height())
                .child(label_block);

            if let Some(action) = self.header_action {
                header = header.child(div().flex_shrink_0().child(action));
            }

            let mut row = v_stack(10.0).w_full().pad_xy(pad_x, pad_y).child(header);

            if let Some(control) = control {
                row = row.child(div().w_full().min_w_0().child(control));
            }

            return row;
        }

        let mut row = h_between_gap(16.0)
            .w_full()
            .pad_xy(pad_x, pad_y)
            .child(label_block);

        if let Some(control) = control {
            row = row.child(div().flex_shrink_0().child(control));
        }

        row
    }
}
