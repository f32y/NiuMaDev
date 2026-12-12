//! Shared helpers for settings panels and dialogs: toast dispatch, enum segmented controls,
//! boolean preference rows, file/directory pickers, provider model warm-up, and inline footers.

use std::path::PathBuf;

use gpui::{
    AnyElement, App, AsyncApp, ClickEvent, Context, Entity, FileDialogFilter, InteractiveElement,
    IntoElement, ParentElement, PathPromptOptions, SharedString, Styled, WeakEntity, Window, div,
    px,
};
use nmd_protocol::id::ProviderId;
use nmd_protocol::provider::ProviderStatusState;
use nmd_protocol::terminal::TerminalPreferencesPatch;
use nmd_ui::{
    Button, Disableable, SegmentOption, SegmentedControl, SettingRow, Theme, ToastTone,
    ToggleSwitch, UiSize,
};

use super::ShellOverlayState;
use crate::app_store::AppStore;

/// Ergonomic toast helpers on `Entity<ShellOverlayState>`.
pub(super) trait OverlayToastExt {
    fn toast(
        &self,
        tone: ToastTone,
        title: impl Into<SharedString>,
        detail: Option<SharedString>,
        cx: &mut App,
    );

    fn toast_ok(&self, title: impl Into<SharedString>, detail: Option<SharedString>, cx: &mut App) {
        self.toast(ToastTone::Success, title, detail, cx);
    }

    fn toast_err(
        &self,
        title: impl Into<SharedString>,
        detail: Option<SharedString>,
        cx: &mut App,
    ) {
        self.toast(ToastTone::Error, title, detail, cx);
    }
}

impl OverlayToastExt for Entity<ShellOverlayState> {
    fn toast(
        &self,
        tone: ToastTone,
        title: impl Into<SharedString>,
        detail: Option<SharedString>,
        cx: &mut App,
    ) {
        let title = title.into();

        self.update(cx, |overlays, cx| {
            overlays.push_toast(tone, title, detail, cx);
        });
    }
}

/// Builds a `SegmentedControl` backed by a slice of `(enum_value, label)` pairs without manual
/// forward/reverse index matching at each call site.
pub(super) fn enum_segmented_control<T: Copy + PartialEq + 'static>(
    id: impl Into<SharedString>,
    items: &[(T, SharedString)],
    current: T,
    on_change: impl Fn(T, &mut Window, &mut App) + 'static,
) -> SegmentedControl {
    let selected = items
        .iter()
        .position(|(value, _)| *value == current)
        .unwrap_or(0);
    let options: Vec<SegmentOption> = items
        .iter()
        .map(|(_, label)| SegmentOption::text(label.clone()))
        .collect();
    let values: Vec<T> = items.iter().map(|(value, _)| *value).collect();

    SegmentedControl::new(id, options, selected).on_select(move |&index, window, cx| {
        if let Some(&value) = values.get(index) {
            on_change(value, window, cx);
        }
    })
}

/// Builds a standard boolean preference `SettingRow` wired directly to an `AppStore` setter.
pub(super) fn pref_toggle_row(
    id: &'static str,
    title: impl Into<SharedString>,
    description: Option<SharedString>,
    checked: bool,
    debug_selector: Option<&'static str>,
    store: &Entity<AppStore>,
    setter: fn(&mut AppStore, bool, &mut Context<AppStore>),
) -> SettingRow {
    let store = store.clone();
    let toggle = ToggleSwitch::new(id, checked).on_toggle(move |&checked, _window, cx| {
        store.update(cx, |store, cx| setter(store, checked, cx));
    });

    let control: AnyElement = if let Some(selector) = debug_selector {
        div()
            .debug_selector(move || selector.to_string())
            .child(toggle)
            .into_any_element()
    } else {
        toggle.into_any_element()
    };

    let mut row = SettingRow::new(title);

    if let Some(desc) = description {
        row = row.description(desc);
    }

    row.control(control)
}

/// Opens a single-item file or directory dialog and invokes `on_pick` on the foreground executor
/// only if the user chose a path.
pub(super) fn pick_single_path<V: 'static>(
    files: bool,
    directories: bool,
    prompt: SharedString,
    file_types: Vec<FileDialogFilter>,
    cx: &mut Context<V>,
    on_pick: impl FnOnce(WeakEntity<V>, PathBuf, &mut AsyncApp) + 'static,
) {
    let receiver = cx.prompt_for_paths(PathPromptOptions {
        files,
        directories,
        multiple: false,
        prompt: Some(prompt),
        file_types,
    });

    cx.spawn(async move |this, cx| {
        if let Ok(Ok(Some(paths))) = receiver.await
            && let Some(path) = paths.into_iter().next()
        {
            on_pick(this, path, cx);
        }
    })
    .detach();
}

/// Patches terminal preferences through `AppStore` with a single field-mutation closure.
pub(super) fn patch_terminal_prefs(
    store: &Entity<AppStore>,
    cx: &mut App,
    configure: impl FnOnce(&mut TerminalPreferencesPatch),
) {
    let mut patch = TerminalPreferencesPatch::default();
    configure(&mut patch);
    store.update(cx, |store, cx| store.patch_terminal_preferences(patch, cx));
}

/// Silently refreshes a provider's discovered model catalog and updates `AppStore` in place.
pub(super) fn refresh_provider_models_silently(
    store: &Entity<AppStore>,
    provider_id: ProviderId,
    cx: &mut App,
) {
    let bridge = store.read(cx).bridge().clone();
    let store_ref = store.clone();
    let target_id = provider_id.clone();

    store.update(cx, |store, cx| {
        store.set_provider_models_refreshing(provider_id.clone(), true, cx);
    });

    bridge.refresh_provider_models(provider_id, cx, move |outcome, async_cx| {
        store_ref.update(async_cx, |store, cx| {
            store.set_provider_models_refreshing(target_id.clone(), false, cx);

            if let Ok(models) = outcome
                && !models.is_empty()
            {
                store.set_provider_discovered_models(target_id.clone(), models, cx);
            }
        });
    });
}

/// Probes a provider's local installation/auth status and optionally warms its empty model cache
/// once the probe reports `ProviderStatusState::Ready`.
pub(super) fn probe_provider_and_warm_models(
    store: &Entity<AppStore>,
    provider_id: ProviderId,
    warm_if_ready: bool,
    cx: &mut App,
) {
    let bridge = store.read(cx).bridge().clone();
    let store_ref = store.clone();

    bridge.probe_provider(provider_id, cx, move |snapshot, async_cx| {
        let Some(snap) = snapshot else {
            return;
        };

        let ready_id =
            (warm_if_ready && snap.installed && snap.status == ProviderStatusState::Ready)
                .then(|| snap.provider_id.clone());

        store_ref.update(async_cx, |store, cx| {
            store.apply_provider_status(snap, cx);
        });

        let Some(ready_id) = ready_id else {
            return;
        };

        let should_refresh = store_ref.read_with(async_cx, |store, _| {
            store.runtime_ready()
                && store.provider_models(&ready_id).is_empty()
                && !store.is_provider_models_refreshing(&ready_id)
        });

        if should_refresh {
            async_cx.update(|cx| {
                refresh_provider_models_silently(&store_ref, ready_id, cx);
            });
        }
    });
}

/// Standard footer row for inline paste/import drawers: optional error line on the left and
/// Cancel + Primary submit buttons on the right.
#[allow(clippy::too_many_arguments)]
pub(super) fn inline_drawer_footer(
    error: Option<&str>,
    cancel_id: &'static str,
    cancel_label: SharedString,
    on_cancel: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    submit_id: &'static str,
    submit_label: SharedString,
    submit_disabled: bool,
    on_submit: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    theme: &Theme,
) -> AnyElement {
    let mut row = div().flex().items_center().justify_between().gap(px(8.0));

    if let Some(err) = error {
        row = row.child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(11.5))
                .text_color(theme.danger)
                .child(err.to_string()),
        );
    } else {
        row = row.child(div().flex_1());
    }

    row.child(
        div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .flex_shrink_0()
            .child(
                Button::new(cancel_id, cancel_label)
                    .size(UiSize::Xs)
                    .secondary()
                    .on_click(on_cancel),
            )
            .child(
                Button::new(submit_id, submit_label)
                    .size(UiSize::Xs)
                    .primary()
                    .disabled(submit_disabled)
                    .on_click(on_submit),
            ),
    )
    .into_any_element()
}
