//! Reusable expandable analytics table card and tabular cell helpers.

use gpui::{
    AnyElement, App, ClickEvent, Div, ElementId, FontWeight, Hsla, InteractiveElement, IntoElement,
    ParentElement, Pixels, RenderOnce, SharedString, StatefulInteractiveElement, Styled, Window,
    div, px,
};

use crate::analytics::{analytics_card_header, table_expand_toggle};
use crate::card::Card;
use crate::icon::Spinner;
use crate::styled_ext::{StyledExt, h_stack, v_flex};
use crate::theme::{ActiveTheme, Theme};

type ExpandHandler = Box<dyn Fn(&mut Window, &mut App) + 'static>;

type SortClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

/// Column header specification for [`AnalyticsTableCard`].
pub struct TableColumn {
    pub label: SharedString,
    pub width: Option<Pixels>,
    pub align_right: bool,
    sort: Option<(ElementId, bool, SortClickHandler)>,
}

impl TableColumn {
    pub fn flex(label: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
            width: None,
            align_right: false,
            sort: None,
        }
    }

    pub fn fixed(label: impl Into<SharedString>, width: Pixels) -> Self {
        Self {
            label: label.into(),
            width: Some(width),
            align_right: false,
            sort: None,
        }
    }

    pub fn numeric(label: impl Into<SharedString>, width: Pixels) -> Self {
        Self {
            label: label.into(),
            width: Some(width),
            align_right: true,
            sort: None,
        }
    }

    /// Makes this column header clickable to select it as the active sort key.
    pub fn sortable(
        mut self,
        id: impl Into<ElementId>,
        active: bool,
        on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.sort = Some((id.into(), active, Box::new(on_click)));
        self
    }
}

/// Renders a fixed-width right-aligned monospace numeric cell inside an analytics table row.
pub fn mono_table_cell(
    width: Pixels,
    text: impl Into<SharedString>,
    color: Hsla,
    theme: &Theme,
) -> Div {
    div()
        .w(width)
        .flex_shrink_0()
        .flex()
        .justify_end()
        .font_family(theme.mono_font_family.clone())
        .text_size(px(11.0))
        .text_color(color)
        .child(text.into())
}

/// Hairline card rendering an analytics table with optional loading/empty states,
/// typed header columns, divider-separated rows, and an expand/collapse toggle.
#[derive(IntoElement)]
pub struct AnalyticsTableCard {
    title: SharedString,
    subtitle: SharedString,
    trailing: Option<AnyElement>,
    toolbar: Option<AnyElement>,
    columns: Vec<TableColumn>,
    rows: Vec<AnyElement>,
    loading_label: Option<SharedString>,
    empty_label: SharedString,
    expand: Option<(SharedString, usize, usize, bool, ExpandHandler)>,
    header_margin: Pixels,
    header_bg: Option<Hsla>,
}

impl AnalyticsTableCard {
    pub fn new(
        title: impl Into<SharedString>,
        subtitle: impl Into<SharedString>,
        columns: Vec<TableColumn>,
        rows: Vec<AnyElement>,
        empty_label: impl Into<SharedString>,
    ) -> Self {
        Self {
            title: title.into(),
            subtitle: subtitle.into(),
            trailing: None,
            toolbar: None,
            columns,
            rows,
            loading_label: None,
            empty_label: empty_label.into(),
            expand: None,
            header_margin: px(10.0),
            header_bg: None,
        }
    }

    pub fn trailing(mut self, trailing: Option<AnyElement>) -> Self {
        self.trailing = trailing;
        self
    }

    pub fn toolbar(mut self, toolbar: impl IntoElement) -> Self {
        self.toolbar = Some(toolbar.into_any_element());
        self
    }

    pub fn loading(mut self, loading_label: Option<SharedString>) -> Self {
        self.loading_label = loading_label;
        self
    }

    pub fn header_margin(mut self, margin: Pixels) -> Self {
        self.header_margin = margin;
        self
    }

    pub fn header_bg(mut self, bg: Hsla) -> Self {
        self.header_bg = Some(bg);
        self
    }

    pub fn expand_toggle(
        mut self,
        id: impl Into<SharedString>,
        total_count: usize,
        initial_visible: usize,
        expanded: bool,
        on_toggle: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Self {
        if total_count > initial_visible {
            self.expand = Some((
                id.into(),
                total_count,
                initial_visible,
                expanded,
                Box::new(on_toggle),
            ));
        }

        self
    }
}

impl RenderOnce for AnalyticsTableCard {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();

        let header = analytics_card_header(
            self.title,
            self.subtitle,
            self.trailing,
            self.header_margin,
            theme,
        );

        let body: AnyElement = if let Some(loading_label) = self.loading_label {
            h_stack(8.0)
                .py(px(12.0))
                .text_size(px(12.0))
                .text_color(theme.fg_muted)
                .child(Spinner::new().size(px(13.0)).color(theme.fg_muted))
                .child(loading_label)
                .into_any_element()
        } else if self.rows.is_empty() {
            div()
                .py(px(10.0))
                .text_size(px(11.5))
                .text_color(theme.fg_muted)
                .child(self.empty_label)
                .into_any_element()
        } else {
            let mut col_header = h_stack(8.0)
                .py(px(6.5))
                .border_b_1()
                .border_color(theme.border_subtle)
                .text_size(px(10.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.fg_muted);

            if let Some(bg) = self.header_bg {
                col_header = col_header.bg(bg);
            }

            let hover_fg = theme.fg_primary;

            for col in self.columns {
                let mut cell = div();

                cell = match col.width {
                    Some(w) => cell.w(w).flex_shrink_0(),
                    None => cell.flex_min_w_0(),
                };

                if col.align_right {
                    cell = cell.flex().justify_end();
                }

                if let Some((id, active, on_click)) = col.sort {
                    let fg = if active { theme.accent } else { theme.fg_muted };
                    let debug_id = id.clone();

                    col_header = col_header.child(
                        cell.id(id)
                            .debug_selector(move || debug_id.to_string())
                            .cursor_pointer()
                            .font_weight(if active {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::MEDIUM
                            })
                            .text_color(fg)
                            .hover(move |style| style.text_color(hover_fg))
                            .on_click(move |ev, window, cx| on_click(ev, window, cx))
                            .child(col.label),
                    );
                } else {
                    col_header = col_header.child(cell.child(col.label));
                }
            }

            let mut table = v_flex().w_full().child(col_header);

            for row in self.rows {
                table = table.child(row);
            }

            if let Some((id, total_count, initial_visible, expanded, on_toggle)) = self.expand {
                table = table.child(table_expand_toggle(
                    id,
                    total_count,
                    initial_visible,
                    expanded,
                    theme,
                    on_toggle,
                ));
            }

            table.into_any_element()
        };

        let mut content = v_flex().child(header);

        if let Some(toolbar) = self.toolbar {
            content = content.child(div().mb(px(8.0)).child(toolbar));
        }

        Card::new()
            .hairline()
            .padding(14.0)
            .child(content.child(body))
    }
}
