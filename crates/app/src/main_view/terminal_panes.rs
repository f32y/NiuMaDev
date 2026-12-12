//! Terminal configuration/theme resolution and isolated `TerminalDrawerPane` GPUI view
//! mounted as a flat sibling `PaneSlot` below the active conversation.

use std::cell::Cell;
use std::path::PathBuf;

use gpui::{
    App, Context, Entity, EventEmitter, FontWeight, InteractiveElement, IntoElement, MouseButton,
    ParentElement, Render, SharedString, StatefulInteractiveElement, Styled, Subscription, Window,
    div, px,
};
use nmd_i18n::{UiLocale, tr};
use nmd_protocol::id::{ChatId, TerminalId, TerminalProfileId};
use nmd_protocol::terminal::{
    TERMINAL_COLOR_SCHEME_FOLLOW_APP, TerminalColorScheme, TerminalProfile, TerminalProfileIcon,
};
use nmd_protocol::terminal_theme::builtin_terminal_color_schemes;
use nmd_protocol::theme::ThemeAppearance;
use nmd_terminal::CursorShape;
use nmd_terminal_ui::{TerminalActionLabels, TerminalConfig, TerminalPane, TerminalTheme};
use nmd_ui::{
    ActiveTheme, Badge, Icon, IconName, TerminalCaretIndicator, Theme, UiTone,
    default_font_fallbacks, tooltip_text,
};

use crate::app_store::{AppStore, TerminalRuntimeState, TerminalSummary};
use crate::terminal_format::{find_terminal_profile, terminal_profile_icon};

pub const TERMINAL_DRAWER_HEADER_HEIGHT: f32 = 32.0;

/// Actions emitted by the bottom `TerminalDrawerPane` header controls.
#[derive(Clone, Debug)]
pub enum TerminalDrawerAction {
    Promote(TerminalId),
    Clear(TerminalId),
    Restart(TerminalId),
    Minimize(ChatId),
    Close(ChatId),
}

/// Resolves the effective `TerminalColorScheme` for `profile_id` and active UI appearance.
/// Returns `None` when `"follow-theme"` is active so `TerminalTheme::from_ui_theme` derives
/// colors directly from the active app `Theme`.
pub fn resolve_terminal_color_scheme(
    store: &AppStore,
    profile_id: Option<&TerminalProfileId>,
    appearance: ThemeAppearance,
) -> Option<TerminalColorScheme> {
    let prefs = &store.preferences().terminal;
    let profiles = store.merged_terminal_profiles();

    let profile_scheme_id =
        find_terminal_profile(&profiles, profile_id.map(TerminalProfileId::as_str))
            .and_then(|profile| profile.color_scheme_id.as_deref())
            .map(str::trim)
            .filter(|id| !id.is_empty());

    let slot_id = profile_scheme_id.unwrap_or(match appearance {
        ThemeAppearance::Light => prefs.light_scheme_id.as_str(),
        ThemeAppearance::Dark => prefs.dark_scheme_id.as_str(),
    });

    if slot_id.is_empty()
        || slot_id.eq_ignore_ascii_case(TERMINAL_COLOR_SCHEME_FOLLOW_APP)
        || slot_id.eq_ignore_ascii_case("follow-theme")
    {
        return None;
    }

    prefs
        .color_schemes
        .iter()
        .find(|scheme| scheme.id == slot_id)
        .or_else(|| {
            builtin_terminal_color_schemes()
                .iter()
                .find(|scheme| scheme.id == slot_id)
        })
        .cloned()
}

/// Builds a pure value-type `TerminalConfig` from `AppStore` preferences and workspace root.
pub fn build_terminal_config(store: &AppStore, workspace_root: Option<&str>) -> TerminalConfig {
    let prefs = &store.preferences().terminal;

    let font_family = prefs
        .font_family
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(|name| SharedString::from(name.to_string()))
        .unwrap_or_else(|| store.default_mono_font_family().clone());

    TerminalConfig {
        font_family,
        font_fallbacks: default_font_fallbacks(),
        font_size: f32::from(prefs.font_size),
        line_height: prefs.line_height,
        prompt_position: prefs.prompt_position,
        command_blocks: prefs.command_blocks,
        option_as_meta: prefs.option_as_meta,
        cursor_shape: CursorShape::Block,
        workspace_root: workspace_root
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(PathBuf::from),
    }
}

/// Builds a resolved `TerminalTheme` honoring profile override -> appearance slot -> follow-theme.
pub fn build_terminal_theme(
    store: &AppStore,
    profile_id: Option<&TerminalProfileId>,
    ui_theme: &Theme,
) -> TerminalTheme {
    let appearance = if ui_theme.is_dark() {
        ThemeAppearance::Dark
    } else {
        ThemeAppearance::Light
    };

    let scheme = resolve_terminal_color_scheme(store, profile_id, appearance);

    TerminalTheme::from_ui_theme(ui_theme, scheme.as_ref())
}

/// Builds localized hover pill, find bar, and context menu labels for `TerminalPane`.
pub fn build_terminal_action_labels(cx: &App) -> TerminalActionLabels {
    TerminalActionLabels {
        copy_command: tr!(cx, "terminal.copy_command"),
        copy_output: tr!(cx, "terminal.copy_output"),
        rerun: tr!(cx, "terminal.rerun"),
        ask_agent: tr!(cx, "terminal.ask_agent"),
        find_placeholder: tr!(cx, "terminal.find_placeholder"),
        find_no_results: tr!(cx, "terminal.find_no_results"),
        match_case: tr!(cx, "terminal.match_case"),
        copy: tr!(cx, "terminal.copy"),
        paste: tr!(cx, "terminal.paste"),
        clear: tr!(cx, "terminal.clear"),
        find: tr!(cx, "terminal.find"),
        select_all: tr!(cx, "terminal.select_all"),
    }
}

/// Resolves the merged `TerminalProfile` matching `profile_id` (if any).
pub fn resolve_profile_for_terminal(
    store: &AppStore,
    profile_id: Option<&TerminalProfileId>,
) -> Option<TerminalProfile> {
    let merged = store.merged_terminal_profiles();

    find_terminal_profile(&merged, profile_id.map(TerminalProfileId::as_str)).cloned()
}

/// Flat-island bottom drawer view hosting the active chat's terminal header and `TerminalPane`.
pub(crate) struct TerminalDrawerPane {
    summary: Option<TerminalSummary>,
    display_title: SharedString,
    profile_icon: Option<TerminalProfileIcon>,
    pane: Option<Entity<TerminalPane>>,
    spawn_error: Option<String>,
    render_count: Cell<usize>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<TerminalDrawerAction> for TerminalDrawerPane {}

impl TerminalDrawerPane {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let theme_sub = cx.observe_global::<Theme>(|_this, cx| cx.notify());
        let locale_sub = cx.observe_global::<UiLocale>(|_this, cx| cx.notify());

        Self {
            summary: None,
            display_title: SharedString::new_static("Terminal"),
            profile_icon: None,
            pane: None,
            spawn_error: None,
            render_count: Cell::new(0),
            _subscriptions: vec![theme_sub, locale_sub],
        }
    }

    #[cfg(test)]
    pub fn render_count(&self) -> usize {
        self.render_count.get()
    }

    /// Synchronizes drawer header metadata and inner `TerminalPane` with diff guarding.
    pub fn sync(
        &mut self,
        summary: Option<TerminalSummary>,
        display_title: SharedString,
        profile_icon: Option<TerminalProfileIcon>,
        pane: Option<Entity<TerminalPane>>,
        spawn_error: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let pane_changed = match (&self.pane, &pane) {
            (Some(left), Some(right)) => left.entity_id() != right.entity_id(),
            (None, None) => false,
            _ => true,
        };

        if !pane_changed
            && self.summary == summary
            && self.display_title == display_title
            && self.profile_icon == profile_icon
            && self.spawn_error == spawn_error
        {
            return;
        }

        self.summary = summary;
        self.display_title = display_title;
        self.profile_icon = profile_icon;
        self.pane = pane;
        self.spawn_error = spawn_error;

        cx.notify();
    }

    fn header_icon_button(
        id: &'static str,
        icon: IconName,
        tooltip: SharedString,
        action: TerminalDrawerAction,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let hover_bg = theme.bg_control;
        let fg = theme.fg_muted;
        let hover_fg = theme.fg_primary;

        div()
            .id(id)
            .debug_selector(move || id.to_string())
            .flex()
            .items_center()
            .justify_center()
            .size(px(24.0))
            .rounded(px(6.0))
            .cursor_pointer()
            .text_color(fg)
            .hover(move |s| s.bg(hover_bg).text_color(hover_fg))
            .tooltip(tooltip_text(tooltip))
            .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                cx.stop_propagation();
            })
            .on_click(cx.listener(move |_this, _event, _window, cx| {
                cx.stop_propagation();

                cx.emit(action.clone());
            }))
            .child(Icon::new(icon).size(px(13.5)).color(fg))
    }
}

impl Render for TerminalDrawerPane {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_count.set(self.render_count.get() + 1);

        let theme = cx.theme();

        let Some(summary) = self.summary.clone() else {
            return div().size_full().bg(theme.bg_canvas).into_any_element();
        };

        let icon_name = terminal_profile_icon(self.profile_icon);
        let chat_id = summary.drawer_chat_id().cloned();
        let term_id = summary.id.clone();

        let mut left = div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .min_w_0()
            .flex_1()
            .child(Icon::new(icon_name).size(px(13.5)).color(theme.fg_muted))
            .child(
                div()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.fg_primary)
                    .child(self.display_title.clone()),
            );

        if summary.state == TerminalRuntimeState::Running {
            left = left.child(
                Badge::new(format!("{}×{}", summary.cols, summary.rows)).tone(UiTone::Neutral),
            );

            if summary.uses_conpty {
                left = left.child(Badge::new("ConPTY").tone(UiTone::Neutral));
            }
        } else if summary.state == TerminalRuntimeState::Spawning {
            left = left.child(
                TerminalCaretIndicator::new("terminal-drawer-spawning-badge")
                    .size(px(12.0))
                    .color(theme.fg_muted),
            );
        } else if let TerminalRuntimeState::Exited(code) = summary.state {
            let label = match code {
                Some(c) => tr!(cx, "terminal.exited_badge", code = c),
                None => tr!(cx, "terminal.exited_unknown"),
            };

            left = left.child(Badge::new(label).tone(UiTone::Warn));
        }

        let mut right = div().flex().items_center().gap(px(2.0)).flex_shrink_0();

        right = right
            .child(Self::header_icon_button(
                "terminal-drawer-promote",
                IconName::ArrowUpLeft,
                tr!(cx, "terminal.promote_to_tab"),
                TerminalDrawerAction::Promote(term_id.clone()),
                cx,
            ))
            .child(Self::header_icon_button(
                "terminal-drawer-clear",
                IconName::Trash,
                tr!(cx, "terminal.clear"),
                TerminalDrawerAction::Clear(term_id.clone()),
                cx,
            ))
            .child(Self::header_icon_button(
                "terminal-drawer-restart",
                IconName::RotateCcw,
                tr!(cx, "terminal.restart"),
                TerminalDrawerAction::Restart(term_id),
                cx,
            ));

        if let Some(chat_id) = chat_id {
            right = right
                .child(Self::header_icon_button(
                    "terminal-drawer-minimize",
                    IconName::Minus,
                    tr!(cx, "terminal.minimize_drawer"),
                    TerminalDrawerAction::Minimize(chat_id.clone()),
                    cx,
                ))
                .child(Self::header_icon_button(
                    "terminal-drawer-close",
                    IconName::X,
                    tr!(cx, "terminal.close_drawer"),
                    TerminalDrawerAction::Close(chat_id),
                    cx,
                ));
        }

        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .w_full()
            .h(px(TERMINAL_DRAWER_HEADER_HEIGHT))
            .px(px(10.0))
            .border_t_1()
            .border_b_1()
            .border_color(theme.border_subtle)
            .bg(theme.bg_panel)
            .child(left)
            .child(right);

        let body = if let Some(pane) = &self.pane {
            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .child(pane.clone())
                .into_any_element()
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
            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .flex()
                .items_center()
                .justify_center()
                .gap(px(8.0))
                .text_size(px(12.5))
                .text_color(theme.fg_muted)
                .child(
                    TerminalCaretIndicator::new("terminal-drawer-spawning-body")
                        .size(px(14.0))
                        .color(theme.fg_muted),
                )
                .child(tr!(cx, "terminal.spawning"))
                .into_any_element()
        };

        div()
            .debug_selector(|| "terminal-drawer-pane".to_string())
            .flex()
            .flex_col()
            .size_full()
            .overflow_hidden()
            .bg(theme.bg_canvas)
            .child(header)
            .child(body)
            .into_any_element()
    }
}
