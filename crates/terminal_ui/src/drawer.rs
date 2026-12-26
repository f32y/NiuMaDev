//! Isolated `TerminalDrawerPane` GPUI view and reusable terminal header status/placeholder
//! elements, decoupled from `nmd_i18n` and application stores via [`TerminalHeaderState`] and
//! [`TerminalDrawerLabels`].

use gpui::{
    AnyElement, AppContext, Context, Entity, EventEmitter, FontWeight, InteractiveElement,
    IntoElement, ParentElement, Render, SharedString, Styled, Subscription, Window, div, px,
};
use nmd_base::id::TerminalId;
use nmd_protocol::terminal::TerminalProfileIcon;
use nmd_ui::{
    ActiveTheme, Badge, Icon, IconButton, IconName, PaneSlot, PromptCaretIndicator, RenderCounter,
    StyledExt, Theme, UiSize, UiTone, tooltip_text, trunc_text,
};

use crate::config::{TerminalDrawerLabels, terminal_profile_icon};
use crate::pane::TerminalPane;

pub const TERMINAL_DRAWER_HEADER_HEIGHT: f32 = 32.0;

/// Actions emitted by the bottom `TerminalDrawerPane` header controls.
#[derive(Clone, Debug)]
pub enum TerminalDrawerAction {
    Promote(TerminalId),
    Clear(TerminalId),
    Restart(TerminalId),
    Minimize(TerminalId),
    Close(TerminalId),
}

/// Localized runtime status badge projection for a terminal header bar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TerminalHeaderStatus {
    Idle,
    Hibernated {
        badge_label: SharedString,
    },
    Spawning,
    Running {
        cols: u16,
        rows: u16,
        uses_conpty: bool,
    },
    Exited {
        badge_label: SharedString,
    },
    SpawnFailed {
        badge_label: SharedString,
    },
}

/// Pure display state for the `TerminalDrawerPane` header bar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalHeaderState {
    pub id: TerminalId,
    pub show_drawer_controls: bool,
    pub display_title: SharedString,
    pub profile_icon: Option<TerminalProfileIcon>,
    pub status: TerminalHeaderStatus,
}

/// Renders the compact runtime status badges (`80×24`, `ConPTY`, spawning caret, or exit badge)
/// for a terminal header bar.
pub fn render_terminal_status_badges(
    status: &TerminalHeaderStatus,
    spawning_id: &'static str,
    theme: &Theme,
) -> Vec<AnyElement> {
    match status {
        TerminalHeaderStatus::Idle => Vec::new(),
        TerminalHeaderStatus::Hibernated { badge_label } => vec![
            Badge::new(badge_label.clone())
                .tone(UiTone::Neutral)
                .into_any_element(),
        ],
        TerminalHeaderStatus::Running {
            cols,
            rows,
            uses_conpty,
        } => {
            let mut badges = vec![
                Badge::new(format!("{cols}×{rows}"))
                    .tone(UiTone::Neutral)
                    .into_any_element(),
            ];

            if *uses_conpty {
                badges.push(
                    Badge::new("ConPTY")
                        .tone(UiTone::Neutral)
                        .into_any_element(),
                );
            }

            badges
        }
        TerminalHeaderStatus::Spawning => vec![
            PromptCaretIndicator::new(spawning_id)
                .size(px(12.0))
                .color(theme.fg_muted)
                .into_any_element(),
        ],
        TerminalHeaderStatus::Exited { badge_label } => vec![
            Badge::new(badge_label.clone())
                .tone(UiTone::Warn)
                .into_any_element(),
        ],
        TerminalHeaderStatus::SpawnFailed { badge_label } => vec![
            Badge::new(badge_label.clone())
                .tone(UiTone::Danger)
                .into_any_element(),
        ],
    }
}

/// Renders the centered spawning placeholder displayed while a PTY is initializing.
pub fn render_terminal_spawning_placeholder(
    id: &'static str,
    label: SharedString,
    theme: &Theme,
) -> AnyElement {
    div()
        .flex_1()
        .min_h_0()
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .gap(px(8.0))
        .text_size(px(12.5))
        .text_color(theme.fg_muted)
        .child(
            PromptCaretIndicator::new(id)
                .size(px(14.0))
                .color(theme.fg_muted),
        )
        .child(label)
        .into_any_element()
}

struct TerminalDrawerHeaderView {
    header: Option<TerminalHeaderState>,
    labels: TerminalDrawerLabels,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<TerminalDrawerAction> for TerminalDrawerHeaderView {}

impl TerminalDrawerHeaderView {
    fn new(cx: &mut Context<Self>) -> Self {
        let theme_sub = cx.observe_global::<Theme>(|_this, cx| cx.notify());
        Self {
            header: None,
            labels: TerminalDrawerLabels::default(),
            _subscriptions: vec![theme_sub],
        }
    }

    fn sync(
        &mut self,
        header: Option<TerminalHeaderState>,
        labels: TerminalDrawerLabels,
        cx: &mut Context<Self>,
    ) {
        if self.header == header && self.labels == labels {
            return;
        }
        self.header = header;
        self.labels = labels;
        cx.notify();
    }

    fn header_icon_button(
        id: &'static str,
        icon: IconName,
        tooltip: SharedString,
        action: TerminalDrawerAction,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        IconButton::new(id, icon)
            .size(UiSize::Xs)
            .ghost()
            .stop_propagation()
            .debug_selector(move || id.to_string())
            .tooltip(tooltip_text(tooltip))
            .on_click(cx.listener(move |_this, _event, _window, cx| {
                cx.emit(action.clone());
            }))
    }
}

impl Render for TerminalDrawerHeaderView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();

        let Some(header_state) = self.header.as_ref() else {
            return div().size_full().bg(theme.bg_panel).into_any_element();
        };

        let icon_name = terminal_profile_icon(header_state.profile_icon);
        let show_drawer_controls = header_state.show_drawer_controls;
        let term_id = header_state.id.clone();

        let mut left = div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .flex_min_w_0()
            .child(Icon::new(icon_name).size(px(13.5)).color(theme.fg_muted))
            .child(
                trunc_text(12.0, theme.fg_primary, header_state.display_title.clone())
                    .font_weight(FontWeight::MEDIUM),
            );

        for badge in render_terminal_status_badges(
            &header_state.status,
            "terminal-drawer-spawning-badge",
            theme,
        ) {
            left = left.child(badge);
        }

        let mut right = div().flex().items_center().gap(px(2.0)).flex_shrink_0();

        right = right
            .child(Self::header_icon_button(
                "terminal-drawer-promote",
                IconName::ArrowUpLeft,
                self.labels.promote_to_tab.clone(),
                TerminalDrawerAction::Promote(term_id.clone()),
                cx,
            ))
            .child(Self::header_icon_button(
                "terminal-drawer-clear",
                IconName::Trash,
                self.labels.clear.clone(),
                TerminalDrawerAction::Clear(term_id.clone()),
                cx,
            ))
            .child(Self::header_icon_button(
                "terminal-drawer-restart",
                IconName::RotateCcw,
                self.labels.restart.clone(),
                TerminalDrawerAction::Restart(term_id.clone()),
                cx,
            ));

        if show_drawer_controls {
            right = right
                .child(Self::header_icon_button(
                    "terminal-drawer-minimize",
                    IconName::Minus,
                    self.labels.minimize_drawer.clone(),
                    TerminalDrawerAction::Minimize(term_id.clone()),
                    cx,
                ))
                .child(Self::header_icon_button(
                    "terminal-drawer-close",
                    IconName::X,
                    self.labels.close_drawer.clone(),
                    TerminalDrawerAction::Close(term_id),
                    cx,
                ));
        }

        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .size_full()
            .px(px(10.0))
            .border_t_1()
            .border_b_1()
            .border_color(theme.border_subtle)
            .bg(theme.bg_panel)
            .child(left)
            .child(right)
            .into_any_element()
    }
}

/// Flat-island bottom drawer view hosting the active chat's isolated header and `TerminalPane`.
/// Mount inside an uncached container so its child `PaneSlot`s stay flat (non-nested), keeping
/// PTY bursts isolated from header redraws and OSC header changes isolated from `TerminalPane`.
pub struct TerminalDrawerPane {
    has_header: bool,
    header_view: Entity<TerminalDrawerHeaderView>,
    spawning_label: SharedString,
    pane: Option<Entity<TerminalPane>>,
    spawn_error: Option<String>,
    render_count: RenderCounter,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<TerminalDrawerAction> for TerminalDrawerPane {}

impl TerminalDrawerPane {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let header_view = cx.new(TerminalDrawerHeaderView::new);
        let header_sub = cx.subscribe(&header_view, |_this, _header, action, cx| {
            cx.emit(action.clone());
        });
        let theme_sub = cx.observe_global::<Theme>(|_this, cx| cx.notify());

        Self {
            has_header: false,
            header_view,
            spawning_label: TerminalDrawerLabels::default().spawning,
            pane: None,
            spawn_error: None,
            render_count: RenderCounter::new(),
            _subscriptions: vec![header_sub, theme_sub],
        }
    }

    pub fn render_count(&self) -> usize {
        self.render_count.get()
    }

    /// Synchronizes drawer header metadata, localized labels, and inner `TerminalPane`
    /// with strict diff guarding so identical frames never trigger redundant renders.
    pub fn sync(
        &mut self,
        header: Option<TerminalHeaderState>,
        labels: TerminalDrawerLabels,
        pane: Option<Entity<TerminalPane>>,
        spawn_error: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let next_has_header = header.is_some();
        let next_spawning_label = labels.spawning.clone();
        self.header_view.update(cx, |view, cx| {
            view.sync(header, labels, cx);
        });

        let pane_changed = match (&self.pane, &pane) {
            (Some(left), Some(right)) => left.entity_id() != right.entity_id(),
            (None, None) => false,
            _ => true,
        };

        let body_changed = pane_changed
            || self.has_header != next_has_header
            || self.spawn_error != spawn_error
            || (pane.is_none() && self.spawning_label != next_spawning_label);
        self.has_header = next_has_header;
        self.spawning_label = next_spawning_label;
        self.pane = pane;
        self.spawn_error = spawn_error;

        if body_changed {
            cx.notify();
        }
    }
}

impl Render for TerminalDrawerPane {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_count.record();
        let theme = cx.theme();

        if !self.has_header {
            return div().size_full().bg(theme.bg_canvas).into_any_element();
        }

        let body = if let Some(pane) = &self.pane {
            PaneSlot::fill(pane.clone()).into_any_element()
        } else if let Some(err) = &self.spawn_error {
            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .flex()
                .items_center()
                .justify_center()
                .px(px(16.0))
                .text_size(px(12.5))
                .text_color(theme.danger)
                .child(err.clone())
                .into_any_element()
        } else {
            render_terminal_spawning_placeholder(
                "terminal-drawer-spawning-body",
                self.spawning_label.clone(),
                theme,
            )
        };

        div()
            .debug_selector(|| "terminal-drawer-pane".to_string())
            .flex()
            .flex_col()
            .size_full()
            .overflow_hidden()
            .bg(theme.bg_canvas)
            .child(PaneSlot::height(
                self.header_view.clone(),
                px(TERMINAL_DRAWER_HEADER_HEIGHT),
            ))
            .child(body)
            .into_any_element()
    }
}
