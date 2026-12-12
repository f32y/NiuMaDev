//! Thin `AppStore` and `nmd_i18n` adapters bridging desktop state onto `nmd_terminal_ui`
//! configuration builders and `TerminalDrawerPane`.

use gpui::{App, SharedString};
use nmd_i18n::tr;
use nmd_protocol::id::TerminalProfileId;
use nmd_protocol::terminal::{TerminalColorScheme, TerminalProfile, TerminalProfileIcon};
use nmd_protocol::theme::ThemeAppearance;
use nmd_terminal::find_terminal_profile;
use nmd_terminal_ui::{
    TerminalActionLabels, TerminalConfig, TerminalDrawerLabels, TerminalHeaderState,
    TerminalHeaderStatus, TerminalTheme,
};
pub use nmd_terminal_ui::{TerminalDrawerAction, TerminalDrawerPane};
use nmd_ui::Theme;

use crate::app_store::{AppStore, TerminalRuntimeState, TerminalSummary};

/// Resolves the effective `TerminalColorScheme` for `profile_id` and active UI appearance.
pub fn resolve_terminal_color_scheme(
    store: &AppStore,
    profile_id: Option<&TerminalProfileId>,
    appearance: ThemeAppearance,
) -> Option<TerminalColorScheme> {
    let profiles = store.merged_terminal_profiles();

    nmd_terminal_ui::resolve_terminal_color_scheme(
        &store.preferences().terminal,
        &profiles,
        profile_id,
        appearance,
    )
}

/// Builds a pure value-type `TerminalConfig` from `AppStore` preferences and workspace root.
pub fn build_terminal_config(store: &AppStore, workspace_root: Option<&str>) -> TerminalConfig {
    nmd_terminal_ui::build_terminal_config(
        &store.preferences().terminal,
        store.default_mono_font_family(),
        workspace_root,
    )
}

/// Builds a resolved `TerminalTheme` honoring profile override -> appearance slot -> follow-theme.
pub fn build_terminal_theme(
    store: &AppStore,
    profile_id: Option<&TerminalProfileId>,
    ui_theme: &Theme,
) -> TerminalTheme {
    let profiles = store.merged_terminal_profiles();

    nmd_terminal_ui::build_terminal_theme(
        &store.preferences().terminal,
        &profiles,
        profile_id,
        ui_theme,
    )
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

/// Builds localized labels for the bottom `TerminalDrawerPane`.
pub fn build_terminal_drawer_labels(cx: &App) -> TerminalDrawerLabels {
    TerminalDrawerLabels {
        promote_to_tab: tr!(cx, "terminal.promote_to_tab"),
        clear: tr!(cx, "terminal.clear"),
        restart: tr!(cx, "terminal.restart"),
        minimize_drawer: tr!(cx, "terminal.minimize_drawer"),
        close_drawer: tr!(cx, "terminal.close_drawer"),
        spawning: tr!(cx, "terminal.spawning"),
    }
}

/// Converts a `TerminalSummary` into the decoupled `TerminalHeaderState` consumed by `TerminalDrawerPane`.
pub fn build_terminal_header_state(
    summary: &TerminalSummary,
    display_title: SharedString,
    profile_icon: Option<TerminalProfileIcon>,
    cx: &App,
) -> TerminalHeaderState {
    let status = match summary.state {
        TerminalRuntimeState::Dormant | TerminalRuntimeState::Hibernated => {
            TerminalHeaderStatus::Idle
        }
        TerminalRuntimeState::Spawning => TerminalHeaderStatus::Spawning,
        TerminalRuntimeState::Running => TerminalHeaderStatus::Running {
            cols: summary.cols,
            rows: summary.rows,
            uses_conpty: summary.uses_conpty,
        },
        TerminalRuntimeState::Exited(code) => {
            let badge_label = match code {
                Some(c) => tr!(cx, "terminal.exited_badge", code = c),
                None => tr!(cx, "terminal.exited_unknown"),
            };

            TerminalHeaderStatus::Exited { badge_label }
        }
    };

    TerminalHeaderState {
        id: summary.id.clone(),
        drawer_chat_id: summary.drawer_chat_id().cloned(),
        display_title,
        profile_icon,
        status,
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
