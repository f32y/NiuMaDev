//! Shared helpers for searchable picker modals (`WorkspaceHistoryDialog` and `QuickSearchDialog`).

use gpui::{
    AnyElement, App, AppContext, Context, Entity, Focusable, Hsla, InteractiveElement, IntoElement,
    ParentElement, Pixels, SharedString, Styled, Subscription, Task, Window, px,
};
use nmd_base::id::{ProviderId, WorkspaceId};
use nmd_chat_ui::{ProviderIcon, ProviderLogo};
use nmd_i18n::{UiLocale, translate_in_app};
use nmd_protocol::provider::ProviderType;
use nmd_storage::records::ChatRecord;
use nmd_ui::{Icon, IconName, ModalDialog, TextInputView, Theme, center_box};

use crate::app_state::AppState;
use crate::utils::{resolve_provider_config_logo, resolve_provider_logo};
use crate::views::ShellOverlayState;

/// Wraps a list selection index by `delta` within `0..count` (or `0` when empty).
pub(super) fn wrap_selection_index(current: usize, count: usize, delta: isize) -> usize {
    if count == 0 {
        return 0;
    }
    let clamped = current.min(count - 1) as isize;
    (clamped + delta).rem_euclid(count as isize) as usize
}

/// Creates a search `TextInputView` paired with a `UiLocale` subscription that refreshes its
/// translated placeholder whenever the active locale changes, skipping parent redraws while
/// `is_visible` returns `false`.
pub(super) fn new_search_input_with_locale<V: 'static>(
    placeholder_key: &'static str,
    is_visible: fn(&V) -> bool,
    cx: &mut Context<V>,
) -> (Entity<TextInputView>, Subscription) {
    let search_input = cx.new(|cx| {
        TextInputView::new(cx)
            .search()
            .placeholder(translate_in_app(cx, placeholder_key))
    });
    let input_for_locale = search_input.clone();

    let locale_sub = cx.observe_global::<UiLocale>(move |this, cx| {
        let placeholder = translate_in_app(cx, placeholder_key);
        input_for_locale.update(cx, |input, cx| input.set_placeholder(placeholder, cx));

        if is_visible(this) {
            cx.notify();
        }
    });

    (search_input, locale_sub)
}

/// Clears a search input and moves window focus to it.
pub(super) fn reset_and_focus_search_input(
    input: &Entity<TextInputView>,
    window: &mut Window,
    cx: &mut App,
) {
    input.update(cx, |input, cx| {
        input.clear(window, cx);
        let handle = input.focus_handle(cx);
        window.focus(&handle, cx);
    });
}

/// Resolves display name, logo, and optional accent color for a chat record's provider.
pub(super) fn resolve_chat_provider_meta(
    store: &AppState,
    provider_id: Option<&ProviderId>,
    provider_kind: ProviderType,
) -> (String, Option<ProviderLogo>, Option<String>) {
    let provider = provider_id.and_then(|id| store.provider_by_id(id));
    let name = provider
        .map(|p| p.name.clone())
        .unwrap_or_else(|| provider_kind.as_str().to_string());

    let logo = provider
        .and_then(resolve_provider_config_logo)
        .or_else(|| resolve_provider_logo(Some(provider_kind), None));

    let accent = provider.and_then(|p| p.accent_color.clone());
    (name, logo, accent)
}

/// Renders a 15px provider icon with `IconName::Bot` fallback when no provider logo is resolved.
pub(super) fn provider_leading_icon(
    logo: Option<ProviderLogo>,
    color: Hsla,
    accent: Option<&str>,
) -> AnyElement {
    if logo.is_some() || accent.is_some() {
        ProviderIcon::new(logo)
            .size(px(15.0))
            .color(color)
            .accent_css(accent)
            .into_any_element()
    } else {
        Icon::new(IconName::Bot)
            .size(px(15.0))
            .color(color)
            .into_any_element()
    }
}

/// Renders a centered muted empty-state placeholder inside a picker modal.
pub(super) fn picker_empty_state(
    label: SharedString,
    height: Pixels,
    debug_id: Option<&'static str>,
    theme: &Theme,
) -> AnyElement {
    let mut el = center_box()
        .h(height)
        .text_size(px(13.0))
        .text_color(theme.fg_muted)
        .child(label);

    if let Some(selector) = debug_id {
        el = el.debug_selector(move || selector.to_string());
    }

    el.into_any_element()
}

/// Builds a standard picker `ModalDialog` wired to dismiss dialogs via `ShellOverlayState`.
///
/// Passing `None` for `title` builds a headerless command-palette modal with bleed body styling.
pub(super) fn picker_modal_dialog(
    id: &'static str,
    width: Pixels,
    open: bool,
    title: impl Into<Option<SharedString>>,
    subtitle: Option<SharedString>,
    body: impl IntoElement,
    overlays: Entity<ShellOverlayState>,
) -> ModalDialog {
    let mut dialog = ModalDialog::new(id)
        .width(width)
        .open(open)
        .body(body)
        .on_close(move |_window, cx| {
            overlays.update(cx, |overlays, cx| overlays.dismiss_dialogs(cx));
        });

    if let Some(title) = title.into() {
        dialog = dialog.title(title);
        if let Some(sub) = subtitle {
            dialog = dialog.subtitle(sub);
        }
    } else {
        dialog = dialog.show_close_button(false).bleed_body();
    }

    dialog
}

/// Resolves the display name of `workspace_id` from `AppState`, if present.
pub(super) fn resolve_workspace_name(
    store: &AppState,
    workspace_id: Option<&WorkspaceId>,
) -> Option<String> {
    let ws_id = workspace_id?;
    store
        .workspaces()
        .iter()
        .find(|ws| &ws.id == ws_id)
        .map(|ws| ws.name.clone())
}

/// Generation-guarded loader for `list_workspace_chat_history` shared across workspace history
/// and `/resume` picker modals.
#[derive(Default)]
pub(super) struct WorkspaceHistoryLoader {
    generation: u64,
    task: Option<Task<()>>,
}

impl WorkspaceHistoryLoader {
    pub(super) fn cancel(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.task = None;
    }

    pub(super) fn reload<V: 'static>(
        &mut self,
        store: &Entity<AppState>,
        workspace_id: WorkspaceId,
        cx: &mut Context<V>,
        mut on_loaded: impl FnMut(&mut V, u64, WorkspaceId, Vec<ChatRecord>, &mut Context<V>) + 'static,
    ) {
        self.generation = self.generation.wrapping_add(1);
        let expected_gen = self.generation;
        let bridge = store.read(cx).runtime().clone();

        self.task = Some(cx.spawn(async move |this, cx| {
            let records = bridge
                .list_workspace_chat_history(&workspace_id)
                .await
                .unwrap_or_default();

            let _ = this.update(cx, |this, cx| {
                on_loaded(this, expected_gen, workspace_id, records, cx);
            });
        }));
    }

    pub(super) fn accept(&mut self, expected_generation: u64) -> bool {
        if self.generation != expected_generation {
            return false;
        }
        self.task = None;
        true
    }
}
