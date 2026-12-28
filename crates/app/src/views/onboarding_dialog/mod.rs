//! Centered multi-step first-launch onboarding wizard guiding language/appearance setup,
//! built-in + ACP Harness detection with automatic model list pre-warming, and first workspace
//! selection.

mod harness_sync;
mod steps;

use std::collections::HashSet;
use std::mem;

use gpui::{
    AnyElement, App, Context, Entity, FocusHandle, Focusable, FontWeight, InteractiveElement,
    IntoElement, ParentElement, PathPromptOptions, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Window, div, px,
};
use nmd_base::id::ProviderId;
use nmd_i18n::tr;
use nmd_ui::{
    ActiveTheme, Button, Disableable, Icon, IconButton, IconName, ModalDialog, ScrollArea,
    StyledExt, UiSize, center_box, h_stack, text_el, v_flex,
};

use self::harness_sync::HarnessRowState;
use crate::app_state::AppState;
use crate::views::ShellOverlayState;
use crate::views::app_actions::AppActions;
use crate::views::view_helpers::observe_active_theme_locale;

const ONBOARDING_MODAL_WIDTH: f32 = 816.0;
const ONBOARDING_MODAL_MAX_HEIGHT: f32 = 744.0;
const ONBOARDING_MODAL_CHROME_OVERHEAD: f32 = 160.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OnboardingMode {
    FirstLaunch,
    Rerun,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OnboardingStep {
    Appearance,
    Harnesses,
    Workspace,
}

impl OnboardingStep {
    const ALL: [Self; 3] = [Self::Appearance, Self::Harnesses, Self::Workspace];

    fn index(self) -> usize {
        match self {
            Self::Appearance => 0,
            Self::Harnesses => 1,
            Self::Workspace => 2,
        }
    }
}

/// Centered multi-step onboarding wizard mounted in `MainView`'s `OverlayHost`.
pub(crate) struct OnboardingDialog {
    pub(super) store: Entity<AppState>,
    pub(super) overlays: Entity<ShellOverlayState>,
    focus_handle: FocusHandle,
    pub(super) mode: OnboardingMode,
    pub(super) step: OnboardingStep,
    pub(super) scanning: bool,
    pub(super) scan_generation: u64,
    rows: Vec<HarnessRowState>,
    pub(super) selected_default_key: Option<String>,
    pub(super) not_detected_expanded: bool,
    pub(super) triggered_model_refreshes: HashSet<ProviderId>,
    pub(super) pending_model_refreshes: Vec<ProviderId>,
    scroll_handle: ScrollHandle,
    was_open: bool,
    _subscriptions: Vec<Subscription>,
}

impl Focusable for OnboardingDialog {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl OnboardingDialog {
    pub fn new(
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        let mut last_settings_revision = store.read(cx).settings_revision();

        let store_sub = cx.observe(&store, move |this, store, cx| {
            let (settings_rev, runtime_ready, has_runtime_error) = {
                let state = store.read(cx);
                (
                    state.settings_revision(),
                    state.runtime_ready(),
                    state.runtime_error().is_some(),
                )
            };

            if settings_rev == last_settings_revision {
                return;
            }

            last_settings_revision = settings_rev;

            if !this.pending_model_refreshes.is_empty() {
                if runtime_ready {
                    let queued = mem::take(&mut this.pending_model_refreshes);
                    for provider_id in queued {
                        this.dispatch_model_refresh(provider_id, cx);
                    }
                } else if has_runtime_error {
                    this.pending_model_refreshes.clear();
                }
            }

            if this.overlays.read(cx).is_onboarding_open() {
                cx.notify();
            }
        });

        let overlay_sub = cx.observe(&overlays, |this, overlays, cx| {
            let is_open = overlays.read(cx).is_onboarding_open();
            if this.was_open != is_open {
                this.was_open = is_open;
                cx.notify();
            }
        });

        let [theme_sub, locale_sub] = observe_active_theme_locale(cx, |this| this.was_open);

        Self {
            store,
            overlays,
            focus_handle,
            mode: OnboardingMode::FirstLaunch,
            step: OnboardingStep::Appearance,
            scanning: false,
            scan_generation: 0,
            rows: Vec::new(),
            selected_default_key: None,
            not_detected_expanded: false,
            triggered_model_refreshes: HashSet::new(),
            pending_model_refreshes: Vec::new(),
            scroll_handle: ScrollHandle::new(),
            was_open: false,
            _subscriptions: vec![store_sub, overlay_sub, theme_sub, locale_sub],
        }
    }

    pub fn open_and_focus(
        &mut self,
        mode: OnboardingMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.was_open = true;
        self.mode = mode;
        self.step = OnboardingStep::Appearance;
        self.rows.clear();
        self.selected_default_key = None;
        self.not_detected_expanded = false;
        self.triggered_model_refreshes.clear();
        self.pending_model_refreshes.clear();
        self.scroll_handle.scroll_to_item(0);

        window.focus(&self.focus_handle, cx);

        self.start_harness_scan(false, cx);
    }

    #[cfg(test)]
    pub(crate) fn current_step(&self) -> OnboardingStep {
        self.step
    }

    #[cfg(test)]
    pub(crate) fn is_scanning(&self) -> bool {
        self.scanning
    }

    #[cfg(test)]
    pub(crate) fn advance_to_harnesses_for_test(&mut self, cx: &mut Context<Self>) {
        self.go_to_step(OnboardingStep::Harnesses, cx);
    }

    #[cfg(test)]
    pub(crate) fn commit_harnesses_and_advance_for_test(&mut self, cx: &mut Context<Self>) {
        self.commit_harnesses_and_advance(cx);
    }

    #[cfg(test)]
    pub(crate) fn skip_for_test(&mut self, cx: &mut Context<Self>) {
        self.skip_onboarding(cx);
    }

    #[cfg(test)]
    pub(crate) fn finish_for_test(&mut self, cx: &mut Context<Self>) {
        self.finish_onboarding(cx);
    }

    #[cfg(test)]
    pub(crate) fn toggle_row_for_test(&mut self, key: &str, enabled: bool, cx: &mut Context<Self>) {
        self.toggle_harness_row(key, enabled, cx);
    }

    #[cfg(test)]
    pub(crate) fn set_default_row_for_test(&mut self, key: &str, cx: &mut Context<Self>) {
        self.set_default_harness(key, cx);
    }

    #[cfg(test)]
    pub(crate) fn row_enabled_for_test(&self, key: &str) -> Option<bool> {
        self.rows
            .iter()
            .find(|row| row.key == key)
            .map(|row| row.enabled)
    }

    pub(super) fn go_to_step(&mut self, step: OnboardingStep, cx: &mut Context<Self>) {
        if self.step != step {
            self.step = step;
            self.scroll_handle.scroll_to_item(0);
            cx.notify();
        }
    }

    pub(super) fn finish_onboarding(&mut self, cx: &mut Context<Self>) {
        self.store.update(cx, |store, cx| {
            store.set_onboarding_completed(true, cx);
        });
        self.overlays.update(cx, |overlays, cx| {
            overlays.dismiss_onboarding(cx);
        });
    }

    pub(super) fn browse_and_add_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let prompt = tr!(cx, "onboarding.choose_folder");

        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(prompt),
            file_types: Vec::new(),
        });

        let store = self.store.clone();
        let overlays = self.overlays.clone();

        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = receiver.await else {
                return;
            };
            let Some(chosen) = paths.into_iter().next() else {
                return;
            };

            let _ = cx.update(|_window, cx| {
                let _ = AppActions::new(&store, &overlays).add_workspace(
                    chosen.to_string_lossy().into_owned(),
                    None,
                    false,
                    cx,
                );

                let _ = this.update(cx, |_this, cx| cx.notify());
            });
        })
        .detach();
    }

    fn render_stepper(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let current_idx = self.step.index();

        let mut row = div()
            .debug_selector(|| "onboarding-stepper".to_string())
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(px(8.0))
            .w_full()
            .pb(px(14.0))
            .border_b_1()
            .border_color(theme.border_subtle);

        for (idx, step) in OnboardingStep::ALL.iter().copied().enumerate() {
            let label = match step {
                OnboardingStep::Appearance => tr!(cx, "onboarding.step_welcome"),
                OnboardingStep::Harnesses => tr!(cx, "onboarding.step_harnesses"),
                OnboardingStep::Workspace => tr!(cx, "onboarding.step_workspace"),
            };

            let is_active = idx == current_idx;
            let is_completed = idx < current_idx;

            let badge_bg = if is_active || is_completed {
                theme.accent
            } else {
                theme.bg_control
            };

            let badge_fg = if is_active || is_completed {
                theme.accent_fg
            } else {
                theme.fg_muted
            };

            let label_color = if is_active {
                theme.fg_primary
            } else if is_completed {
                theme.fg_secondary
            } else {
                theme.fg_muted
            };

            let number_circle = center_box()
                .size(px(20.0))
                .rounded_full()
                .bg(badge_bg)
                .text_size(px(11.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(badge_fg)
                .child(if is_completed {
                    Icon::new(IconName::Check)
                        .size(px(12.0))
                        .color(badge_fg)
                        .into_any_element()
                } else {
                    div().child(format!("{}", idx + 1)).into_any_element()
                });

            let mut item = div()
                .id(SharedString::from(format!("onboarding-step-{}", idx + 1)))
                .debug_selector(move || format!("onboarding-step-{}", idx + 1))
                .flex()
                .items_center()
                .gap(px(8.0))
                .pad_xy(6.0, 4.0)
                .rounded(px(8.0))
                .child(number_circle)
                .child(text_el(12.5, label_color, label).font_weight(if is_active {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::MEDIUM
                }));

            if is_completed {
                let hover_bg = theme.bg_control;

                item = item
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.go_to_step(step, cx);
                    }));
            }

            row = row.child(item);

            if idx + 1 < OnboardingStep::ALL.len() {
                row = row.child(div().flex_1().h(px(1.0)).bg(if is_completed {
                    theme.accent_border
                } else {
                    theme.border_subtle
                }));
            }
        }

        if self.mode == OnboardingMode::Rerun {
            let overlays_close = self.overlays.clone();

            row = row.child(
                IconButton::new("onboarding-rerun-close", IconName::X)
                    .size(UiSize::Sm)
                    .outline()
                    .rounded_full()
                    .on_click(move |_event, _window, cx| {
                        overlays_close.update(cx, |overlays, cx| {
                            overlays.dismiss_onboarding(cx);
                        });
                    }),
            );
        }

        row.into_any_element()
    }

    fn render_footer(&self, cx: &Context<Self>) -> AnyElement {
        let mut left = h_stack(8.0);

        let back_step = match self.step {
            OnboardingStep::Appearance => None,
            OnboardingStep::Harnesses => Some(OnboardingStep::Appearance),
            OnboardingStep::Workspace => Some(OnboardingStep::Harnesses),
        };

        if let Some(prev) = back_step {
            left = left.child(
                Button::new("onboarding-back-btn", tr!(cx, "onboarding.back"))
                    .size(UiSize::Sm)
                    .secondary()
                    .icon(IconName::ArrowLeft)
                    .debug_selector(|| "onboarding-back".to_string())
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.go_to_step(prev, cx);
                    })),
            );
        }

        if self.step != OnboardingStep::Workspace {
            left = left.child(
                Button::new("onboarding-skip-btn", tr!(cx, "onboarding.skip"))
                    .size(UiSize::Sm)
                    .ghost()
                    .debug_selector(|| "onboarding-skip".to_string())
                    .on_click(cx.listener(|this, _event, _window, cx| {
                        this.skip_onboarding(cx);
                    })),
            );
        }

        let primary_btn = match self.step {
            OnboardingStep::Appearance => {
                Button::new("onboarding-next-btn", tr!(cx, "onboarding.next"))
                    .size(UiSize::Sm)
                    .primary()
                    .trailing_icon(IconName::ArrowRight)
                    .debug_selector(|| "onboarding-next".to_string())
                    .on_click(cx.listener(|this, _event, _window, cx| {
                        this.go_to_step(OnboardingStep::Harnesses, cx);
                    }))
            }
            OnboardingStep::Harnesses => {
                Button::new("onboarding-next-btn", tr!(cx, "onboarding.next"))
                    .size(UiSize::Sm)
                    .primary()
                    .trailing_icon(IconName::ArrowRight)
                    .disabled(self.scanning && self.rows.is_empty())
                    .debug_selector(|| "onboarding-next".to_string())
                    .on_click(cx.listener(|this, _event, _window, cx| {
                        this.commit_harnesses_and_advance(cx);
                    }))
            }
            OnboardingStep::Workspace => {
                Button::new("onboarding-finish-btn", tr!(cx, "onboarding.finish"))
                    .size(UiSize::Sm)
                    .primary()
                    .icon(IconName::Check)
                    .debug_selector(|| "onboarding-finish".to_string())
                    .on_click(cx.listener(|this, _event, _window, cx| {
                        this.finish_onboarding(cx);
                    }))
            }
        };

        div()
            .debug_selector(|| "onboarding-footer".to_string())
            .flex()
            .items_center()
            .justify_between()
            .w_full()
            .child(left)
            .child(h_stack(8.0).child(primary_btn))
            .into_any_element()
    }
}

impl Render for OnboardingDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_open = self.overlays.read(cx).is_onboarding_open();
        let is_rerun = self.mode == OnboardingMode::Rerun;

        let viewport = window.viewport_size();
        let modal_width = ONBOARDING_MODAL_WIDTH.min((f32::from(viewport.width) - 48.0).max(520.0));
        let modal_max_height =
            ONBOARDING_MODAL_MAX_HEIGHT.min((f32::from(viewport.height) - 48.0).max(420.0));
        let scroll_height =
            (modal_max_height - ONBOARDING_MODAL_CHROME_OVERHEAD).clamp(240.0, 584.0);

        let step_content = match self.step {
            OnboardingStep::Appearance => self.render_step_appearance(cx),
            OnboardingStep::Harnesses => self.render_step_harnesses(cx),
            OnboardingStep::Workspace => self.render_step_workspace(cx),
        };

        let body = v_flex()
            .w_full()
            .pt(px(20.0))
            .child(self.render_stepper(cx))
            .child(
                div()
                    .debug_selector(|| "onboarding-scroll-viewport".to_string())
                    .w_full()
                    .child(
                        ScrollArea::new("onboarding-step-scroll", self.scroll_handle.clone())
                            .h(px(scroll_height))
                            .child(div().w_full().pr(px(6.0)).pb(px(12.0)).child(step_content)),
                    ),
            );

        let mut modal = ModalDialog::new("onboarding-modal")
            .width(px(modal_width))
            .max_height(px(modal_max_height))
            .open(is_open)
            .show_close_button(false)
            .dismiss_on_backdrop(false)
            .focus_handle(self.focus_handle.clone())
            .body(body)
            .footer(self.render_footer(cx));

        if is_rerun {
            let overlays_close = self.overlays.clone();
            modal = modal.on_close(move |_window, cx| {
                overlays_close.update(cx, |overlays, cx| {
                    overlays.dismiss_onboarding(cx);
                });
            });
        }

        modal
    }
}
