//! Shared helpers for settings panels and dialogs: toast dispatch, enum segmented controls,
//! boolean preference rows, file/directory pickers, provider model warm-up, and inline footers.

use std::path::PathBuf;
use std::rc::Rc;

use gpui::{
    AnyElement, App, AppContext, AsyncApp, ClickEvent, Context, Entity, FileDialogFilter,
    Focusable, Hsla, InteractiveElement, IntoElement, ParentElement, PathPromptOptions, Pixels,
    SharedString, Styled, Subscription, WeakEntity, Window, div, px,
};
use nmd_chat_ui::{
    OTHER_OPTION_SENTINEL, PromptSubagentContext, ProviderIcon, ProviderLogo, QuestionCardHandlers,
    QuestionDisclosureState, QuestionDraftState, render_permission_card, render_question_card,
    render_url_card,
};
use nmd_i18n::{UiLocale, translate_in_app};
use nmd_protocol::chat::{
    PermissionDecision, PermissionPrompt, QuestionPrompt, UrlDecision, UrlPrompt,
};
use nmd_protocol::id::ProviderId;
use nmd_protocol::provider::{ProviderKind, ProviderStatusState};
use nmd_protocol::terminal::TerminalPreferencesPatch;
use nmd_ui::{
    AnimatedDisclosureSet, Button, Disableable, Icon, IconName, ModalDialog, SegmentOption,
    SegmentedControl, SettingRow, TextInputView, Theme, ToastTone, ToggleSwitch, UiSize,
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

    fn toast_info(
        &self,
        title: impl Into<SharedString>,
        detail: Option<SharedString>,
        cx: &mut App,
    ) {
        self.toast(ToastTone::Info, title, detail, cx);
    }

    fn toast_warn(
        &self,
        title: impl Into<SharedString>,
        detail: Option<SharedString>,
        cx: &mut App,
    ) {
        self.toast(ToastTone::Warning, title, detail, cx);
    }

    fn toast_err(
        &self,
        title: impl Into<SharedString>,
        detail: Option<SharedString>,
        cx: &mut App,
    ) {
        self.toast(ToastTone::Error, title, detail, cx);
    }

    fn toast_async(
        &self,
        tone: ToastTone,
        title: impl Into<SharedString>,
        detail: Option<SharedString>,
        cx: &mut AsyncApp,
    );

    fn toast_err_async(
        &self,
        title: impl Into<SharedString>,
        detail: Option<SharedString>,
        cx: &mut AsyncApp,
    ) {
        self.toast_async(ToastTone::Error, title, detail, cx);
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

    fn toast_async(
        &self,
        tone: ToastTone,
        title: impl Into<SharedString>,
        detail: Option<SharedString>,
        cx: &mut AsyncApp,
    ) {
        let title = title.into();

        self.update(cx, |overlays, cx| {
            overlays.push_toast(tone, title, detail, cx);
        });
    }
}

impl OverlayToastExt for WeakEntity<ShellOverlayState> {
    fn toast(
        &self,
        tone: ToastTone,
        title: impl Into<SharedString>,
        detail: Option<SharedString>,
        cx: &mut App,
    ) {
        let title = title.into();

        let _ = self.update(cx, |overlays, cx| {
            overlays.push_toast(tone, title, detail, cx);
        });
    }

    fn toast_async(
        &self,
        tone: ToastTone,
        title: impl Into<SharedString>,
        detail: Option<SharedString>,
        cx: &mut AsyncApp,
    ) {
        let title = title.into();

        let _ = self.update(cx, |overlays, cx| {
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

/// Wraps a list selection index by `delta` within `0..count` (or `0` when empty).
pub(super) fn wrap_selection_index(current: usize, count: usize, delta: isize) -> usize {
    if count == 0 {
        return 0;
    }

    let clamped = current.min(count - 1) as isize;
    (clamped + delta).rem_euclid(count as isize) as usize
}

/// Creates a search `TextInputView` paired with a `UiLocale` subscription that refreshes its
/// translated placeholder whenever the active locale changes.
pub(super) fn new_search_input_with_locale<V: 'static>(
    placeholder_key: &'static str,
    cx: &mut Context<V>,
) -> (Entity<TextInputView>, Subscription) {
    let search_input = cx.new(|cx| {
        TextInputView::new(cx)
            .search()
            .placeholder(translate_in_app(cx, placeholder_key))
    });

    let input_for_locale = search_input.clone();
    let locale_sub = cx.observe_global::<UiLocale>(move |_this, cx| {
        let placeholder = translate_in_app(cx, placeholder_key);
        input_for_locale.update(cx, |input, cx| input.set_placeholder(placeholder, cx));
        cx.notify();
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
    store: &AppStore,
    provider_id: Option<&ProviderId>,
    provider_kind: ProviderKind,
) -> (String, Option<ProviderLogo>, Option<String>) {
    let provider = provider_id.and_then(|id| store.provider_by_id(id));

    let name = provider
        .map(|p| p.name.clone())
        .unwrap_or_else(|| provider_kind.as_str().to_string());

    let logo = provider
        .and_then(|p| {
            ProviderLogo::resolve(Some(p.kind()), Some(&p.icon))
                .or_else(|| ProviderLogo::resolve(Some(p.kind()), Some(&p.name)))
        })
        .or_else(|| ProviderLogo::resolve(Some(provider_kind), None));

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
    let mut el = div()
        .flex()
        .items_center()
        .justify_center()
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
pub(super) fn picker_modal_dialog(
    id: &'static str,
    width: Pixels,
    open: bool,
    title: SharedString,
    subtitle: Option<SharedString>,
    body: impl IntoElement,
    overlays: Entity<ShellOverlayState>,
) -> ModalDialog {
    let mut dialog = ModalDialog::new(id)
        .width(width)
        .open(open)
        .title(title)
        .body(body)
        .on_close(move |_window, cx| {
            overlays.update(cx, |overlays, cx| overlays.dismiss_dialogs(cx));
        });

    if let Some(sub) = subtitle {
        dialog = dialog.subtitle(sub);
    }

    dialog
}

/// View host interface shared between `ComposerView` and `SubagentSheet` for rendering
/// interactive permission, question, and URL elicitation prompt cards.
pub(super) trait PromptCardHost: Sized + 'static {
    fn question_draft(&self) -> Option<&QuestionDraftState>;
    fn question_disclosure(&self) -> &AnimatedDisclosureSet;
    fn is_permission_submitting(&self, request_id: &str) -> bool;
    fn is_url_submitting(&self, request_id: &str) -> bool;
    fn submit_permission(
        &mut self,
        request_id: String,
        decision: PermissionDecision,
        cx: &mut Context<Self>,
    );
    fn submit_url(&mut self, request_id: String, decision: UrlDecision, cx: &mut Context<Self>);
    fn pick_question_choice(
        &mut self,
        field_id: &str,
        option_id: String,
        option_index: usize,
        cx: &mut Context<Self>,
    );
    fn set_question_step(&mut self, next_step: usize, cx: &mut Context<Self>);
    fn set_question_collapsed(&mut self, collapsed: bool, cx: &mut Context<Self>);
    fn confirm_question_step(&mut self, cx: &mut Context<Self>);
    fn cancel_question_prompt(&mut self, cx: &mut Context<Self>);
    fn copy_question_code(&mut self, code: SharedString, cx: &mut Context<Self>);
    fn on_question_height_change(&mut self, _height: Pixels, _cx: &mut Context<Self>) {}
}

/// Builds the ordered stack of permission, question, and URL elicitation cards for a
/// `PromptCardHost` view.
#[allow(clippy::too_many_arguments)]
pub(super) fn build_prompt_cards<'a, V: PromptCardHost>(
    host: &V,
    permissions: impl IntoIterator<Item = &'a PermissionPrompt>,
    active_question: Option<&QuestionPrompt>,
    total_questions: usize,
    urls: impl IntoIterator<Item = &'a UrlPrompt>,
    disclosure_key: &'static str,
    subagent_ctx: &PromptSubagentContext,
    track_height: bool,
    cx: &Context<V>,
) -> Vec<AnyElement> {
    let mut cards = Vec::new();
    let entity = cx.entity().clone();

    for prompt in permissions {
        let entity = entity.clone();
        let submitting = host.is_permission_submitting(&prompt.permission_request_id);

        cards.push(render_permission_card(
            prompt,
            submitting,
            Rc::new(move |request_id, decision, _window, cx| {
                entity.update(cx, |this, cx| {
                    this.submit_permission(request_id, decision, cx);
                });
            }),
            subagent_ctx,
            cx,
        ));
    }

    if let Some(prompt) = active_question
        && let Some(draft) = host.question_draft()
    {
        let key = SharedString::from(disclosure_key);
        let disclosure_set = host.question_disclosure();
        let disclosure = QuestionDisclosureState {
            open: disclosure_set.is_open(&key),
            mounted: disclosure_set.is_mounted(&key),
            initial_open: disclosure_set.initial_open(&key),
        };

        let on_height_change: Rc<dyn Fn(Pixels, &mut Window, &mut App)> = if track_height {
            let weak = cx.weak_entity();
            Rc::new(move |height, _window, cx| {
                let weak = weak.clone();
                cx.defer(move |cx| {
                    let _ = weak.update(cx, |this, cx| {
                        this.on_question_height_change(height, cx);
                    });
                });
            })
        } else {
            Rc::new(|_height, _window, _cx| {})
        };

        let handlers = QuestionCardHandlers {
            on_pick_choice: {
                let entity = entity.clone();
                Rc::new(move |field_id, option_id, option_index, window, cx| {
                    let is_other = option_id == OTHER_OPTION_SENTINEL;
                    entity.update(cx, |this, cx| {
                        this.pick_question_choice(&field_id, option_id, option_index, cx);
                        if is_other
                            && let Some(handle) = this
                                .question_draft()
                                .and_then(|draft| draft.other_input_focus_handle(&field_id, cx))
                        {
                            window.focus(&handle, cx);
                        }
                    });
                })
            },
            on_set_step: {
                let entity = entity.clone();
                Rc::new(move |next_step, _window, cx| {
                    entity.update(cx, |this, cx| this.set_question_step(next_step, cx));
                })
            },
            on_set_collapsed: {
                let entity = entity.clone();
                Rc::new(move |collapsed, _window, cx| {
                    entity.update(cx, |this, cx| this.set_question_collapsed(collapsed, cx));
                })
            },
            on_height_change,
            on_confirm_step: {
                let entity = entity.clone();
                Rc::new(move |_window, cx| {
                    entity.update(cx, |this, cx| this.confirm_question_step(cx));
                })
            },
            on_cancel: {
                let entity = entity.clone();
                Rc::new(move |_window, cx| {
                    entity.update(cx, |this, cx| this.cancel_question_prompt(cx));
                })
            },
            on_copy_code: {
                let entity = entity.clone();
                Rc::new(move |code, _window, cx| {
                    entity.update(cx, |this, cx| this.copy_question_code(code, cx));
                })
            },
        };

        cards.push(render_question_card(
            prompt,
            total_questions,
            draft,
            disclosure,
            handlers,
            subagent_ctx,
            cx,
        ));
    }

    for prompt in urls {
        let entity = entity.clone();
        let submitting = host.is_url_submitting(&prompt.elicitation_request_id);

        cards.push(render_url_card(
            prompt,
            submitting,
            Rc::new(move |request_id, decision, _window, cx| {
                entity.update(cx, |this, cx| {
                    this.submit_url(request_id, decision, cx);
                });
            }),
            subagent_ctx,
            cx,
        ));
    }

    cards
}
