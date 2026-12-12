use gpui::{
    AnyElement, App, FontWeight, IntoElement, ParentElement, RenderOnce, SharedString, Styled,
    Window, div, px,
};

use crate::styled_ext::UiSize;
use crate::theme::ActiveTheme;

/// Grouped setting card stacking rows separated by delicate 1px hairlines.
#[derive(IntoElement)]
pub struct SettingGroup {
    title: Option<SharedString>,
    subtitle: Option<SharedString>,
    rows: Vec<AnyElement>,
}

impl SettingGroup {
    pub fn new() -> Self {
        Self {
            title: None,
            subtitle: None,
            rows: Vec::new(),
        }
    }

    pub fn title(mut self, title: impl Into<SharedString>) -> Self {
        self.title = Some(title.into());

        self
    }

    pub fn subtitle(mut self, subtitle: impl Into<SharedString>) -> Self {
        self.subtitle = Some(subtitle.into());

        self
    }

    pub fn row(mut self, row: impl IntoElement) -> Self {
        self.rows.push(row.into_any_element());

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
        let row_count = self.rows.len();

        let mut card = div()
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .rounded(px(12.0))
            .border_1()
            .border_color(theme.border_subtle)
            .bg(theme.bg_panel);

        for (index, row) in self.rows.into_iter().enumerate() {
            let mut wrapper = div().w_full().min_w_0();

            if index + 1 < row_count {
                wrapper = wrapper.border_b_1().border_color(theme.border_subtle);
            }

            card = card.child(wrapper.child(row));
        }

        if self.title.is_none() && self.subtitle.is_none() {
            return card;
        }

        let mut section = div().flex().flex_col().w_full().min_w_0().gap(px(10.0));
        let mut header = div().flex().flex_col().gap(px(3.0));

        if let Some(title) = self.title {
            header = header.child(
                div()
                    .text_size(px(14.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.fg_primary)
                    .child(title),
            );
        }

        if let Some(subtitle) = self.subtitle {
            header = header.child(
                div()
                    .text_size(px(12.5))
                    .text_color(theme.fg_muted)
                    .child(subtitle),
            );
        }

        section = section.child(header).child(card);

        section
    }
}

/// Single setting row with title, optional description, and a right-aligned or stacked control slot.
#[derive(IntoElement)]
pub struct SettingRow {
    title: SharedString,
    description: Option<SharedString>,
    leading_icon: Option<AnyElement>,
    title_badges: Vec<AnyElement>,
    header_action: Option<AnyElement>,
    control: Option<AnyElement>,
    stacked: bool,
    compact: bool,
}

impl SettingRow {
    pub fn new(title: impl Into<SharedString>) -> Self {
        Self {
            title: title.into(),
            description: None,
            leading_icon: None,
            title_badges: Vec::new(),
            header_action: None,
            control: None,
            stacked: false,
            compact: false,
        }
    }

    pub fn description(mut self, description: impl Into<SharedString>) -> Self {
        self.description = Some(description.into());

        self
    }

    pub fn leading_icon(mut self, icon: impl IntoElement) -> Self {
        self.leading_icon = Some(icon.into_any_element());

        self
    }

    pub fn title_badge(mut self, badge: impl IntoElement) -> Self {
        self.title_badges.push(badge.into_any_element());

        self
    }

    pub fn header_action(mut self, action: impl IntoElement) -> Self {
        self.header_action = Some(action.into_any_element());

        self
    }

    pub fn control(mut self, control: impl IntoElement) -> Self {
        self.control = Some(control.into_any_element());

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

        let mut title_line = div().flex().flex_wrap().items_center().gap(px(6.0)).child(
            div()
                .text_size(px(if self.compact { 13.0 } else { 13.5 }))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.fg_primary)
                .child(self.title),
        );

        for badge in self.title_badges {
            title_line = title_line.child(badge);
        }

        let mut labels = div()
            .flex()
            .flex_col()
            .gap(px(3.0))
            .min_w(if self.stacked { px(0.0) } else { px(120.0) })
            .flex_1()
            .child(title_line);

        if let Some(description) = self.description {
            labels = labels.child(
                div()
                    .text_size(px(if self.compact { 12.0 } else { 12.5 }))
                    .text_color(theme.fg_muted)
                    .child(description),
            );
        }

        let label_block = if let Some(icon) = self.leading_icon {
            div()
                .flex()
                .items_center()
                .gap(px(10.0))
                .flex_1()
                .min_w(if self.stacked { px(0.0) } else { px(120.0) })
                .child(div().flex_shrink_0().child(icon))
                .child(labels)
        } else {
            labels
        };

        if self.stacked {
            let mut header = div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.0))
                .w_full()
                .min_h(UiSize::Xs.height())
                .child(label_block);

            if let Some(action) = self.header_action {
                header = header.child(div().flex_shrink_0().child(action));
            }

            let mut row = div()
                .flex()
                .flex_col()
                .gap(px(10.0))
                .w_full()
                .px(px(pad_x))
                .py(px(pad_y))
                .child(header);

            if let Some(control) = self.control {
                row = row.child(div().w_full().min_w_0().child(control));
            }

            return row;
        }

        let mut row = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(16.0))
            .w_full()
            .px(px(pad_x))
            .py(px(pad_y))
            .child(label_block);

        if let Some(control) = self.control {
            row = row.child(div().flex_shrink_0().child(control));
        }

        row
    }
}
