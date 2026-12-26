//! Thin `AppState` and `nmd_i18n` adapters bridging desktop state onto `nmd_terminal_ui`
//! configuration builders and `TerminalDrawerPane`.

pub use nmd_terminal_ui::{TerminalDrawerAction, TerminalDrawerPane};

use gpui::{App, SharedString};
use nmd_base::id::TerminalProfileId;
use nmd_i18n::tr;
use nmd_protocol::terminal::TerminalProfileIcon;
use nmd_terminal_ui::{
    TerminalActionLabels, TerminalConfig, TerminalCustomAction, TerminalDrawerLabels,
    TerminalHeaderState, TerminalHeaderStatus, TerminalTheme,
};
use nmd_ui::Theme;

use crate::app_state::{AppState, TerminalRuntimeState, TerminalSummary};

pub const ASK_AGENT_BLOCK_ACTION_ID: &str = "ask-agent";

/// Builds a pure value-type `TerminalConfig` from `AppState` preferences and workspace root.
pub fn build_terminal_config(store: &AppState, workspace_root: Option<&str>) -> TerminalConfig {
    nmd_terminal_ui::build_terminal_config(
        &store.preferences().terminal,
        store.default_mono_font_family(),
        workspace_root,
    )
}

/// Builds a resolved `TerminalTheme` honoring profile override -> appearance slot -> follow-theme.
pub fn build_terminal_theme(
    store: &AppState,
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
        custom_action: Some(TerminalCustomAction {
            id: SharedString::new_static(ASK_AGENT_BLOCK_ACTION_ID),
            label: tr!(cx, "terminal.ask_agent"),
        }),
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

/// Maps terminal runtime status into a localized `TerminalHeaderStatus` shared by
/// `TerminalDrawerPane` and `TopbarView`.
pub fn build_terminal_header_status(
    hibernated: bool,
    state: &TerminalRuntimeState,
    cols: u16,
    rows: u16,
    uses_conpty: bool,
    show_hibernated_badge: bool,
    cx: &App,
) -> TerminalHeaderStatus {
    if hibernated || matches!(state, TerminalRuntimeState::Hibernated) {
        return if show_hibernated_badge {
            TerminalHeaderStatus::Hibernated {
                badge_label: tr!(cx, "terminal.hibernated_badge"),
            }
        } else {
            TerminalHeaderStatus::Idle
        };
    }

    match state {
        TerminalRuntimeState::Dormant | TerminalRuntimeState::Hibernated => {
            TerminalHeaderStatus::Idle
        }
        TerminalRuntimeState::Spawning => TerminalHeaderStatus::Spawning,
        TerminalRuntimeState::Running => TerminalHeaderStatus::Running {
            cols,
            rows,
            uses_conpty,
        },
        TerminalRuntimeState::Exited(code) => {
            let badge_label = match code {
                Some(c) => tr!(cx, "terminal.exited_badge", code = c),
                None => tr!(cx, "terminal.exited_unknown"),
            };

            TerminalHeaderStatus::Exited { badge_label }
        }
        TerminalRuntimeState::SpawnFailed(_) => TerminalHeaderStatus::SpawnFailed {
            badge_label: tr!(cx, "terminal.spawn_failed"),
        },
    }
}

/// Converts a `TerminalSummary` into the decoupled `TerminalHeaderState` consumed by `TerminalDrawerPane`.
pub fn build_terminal_header_state(
    summary: &TerminalSummary,
    display_title: SharedString,
    profile_icon: Option<TerminalProfileIcon>,
    cx: &App,
) -> TerminalHeaderState {
    let status = build_terminal_header_status(
        summary.is_hibernated(),
        &summary.state,
        summary.cols,
        summary.rows,
        summary.uses_conpty,
        false,
        cx,
    );

    TerminalHeaderState {
        id: summary.id.clone(),
        show_drawer_controls: summary.drawer_chat_id().is_some(),
        display_title,
        profile_icon,
        status,
    }
}
