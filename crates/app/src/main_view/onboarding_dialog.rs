//! Centered multi-step first-launch onboarding wizard guiding language/appearance setup,
//! built-in + ACP Harness detection with automatic model list pre-warming, and first workspace
//! selection.

use std::collections::{HashMap, HashSet};
use std::mem;

use gpui::{
    AnyElement, App, Context, Entity, FocusHandle, Focusable, FontWeight, InteractiveElement,
    IntoElement, ParentElement, PathPromptOptions, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Window, div, img, px,
};
use nmd_chat_ui::{APP_ICON_ASSET_PATH, ProviderIcon, ProviderLogo};
use nmd_i18n::{UiLocale, tr};
use nmd_protocol::id::ProviderId;
use nmd_protocol::provider::{ProviderKind, ProviderOptions};
use nmd_protocol::state::{LocalePreference, ThemePreference};
use nmd_runtime::provider_ops::{
    OnboardingDetectState, OnboardingHarnessCandidate, build_acp_preset_provider_config,
};
use nmd_ui::{
    ActiveTheme, Badge, Banner, Button, Disableable, Icon, IconButton, IconName, ModalDialog,
    Scrollbar, SegmentOption, SegmentedControl, SettingGroup, SettingRow, Spinner, Theme,
    ToastTone, ToggleSwitch, UiSize, UiTone, tooltip_text,
};

use super::ShellOverlayState;
use crate::app_store::AppStore;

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

#[derive(Clone, Debug)]
struct HarnessRowState {
    key: String,
    existing_provider_id: Option<ProviderId>,
    acp_preset_id: Option<&'static str>,
    name: String,
    icon: String,
    kind: ProviderKind,
    is_builtin: bool,
    detect_state: OnboardingDetectState,
    resolved_path: Option<String>,
    version: Option<String>,
    enabled: bool,
    is_new_discovery: bool,
}

impl HarnessRowState {
    fn from_candidate(candidate: OnboardingHarnessCandidate, mode: OnboardingMode) -> Self {
        let key = if let Some(id) = &candidate.existing_provider_id {
            format!("existing:{}", id.as_str())
        } else if let Some(preset_id) = candidate.acp_preset_id {
            format!("preset:{preset_id}")
        } else {
            format!("name:{}", candidate.name)
        };

        let is_new_discovery =
            mode == OnboardingMode::Rerun && candidate.existing_provider_id.is_none();

        let enabled = match mode {
            OnboardingMode::FirstLaunch => {
                candidate.detect_state == OnboardingDetectState::Installed
            }
            OnboardingMode::Rerun => {
                if candidate.existing_provider_id.is_some() {
                    candidate.currently_enabled.unwrap_or(false)
                } else {
                    candidate.detect_state == OnboardingDetectState::Installed
                }
            }
        };

        Self {
            key,
            existing_provider_id: candidate.existing_provider_id,
            acp_preset_id: candidate.acp_preset_id,
            name: candidate.name,
            icon: candidate.icon,
            kind: candidate.kind,
            is_builtin: candidate.is_builtin,
            detect_state: candidate.detect_state,
            resolved_path: candidate.resolved_path,
            version: candidate.version,
            enabled,
            is_new_discovery,
        }
    }

    fn is_acp_preset(&self) -> bool {
        self.kind == ProviderKind::Acp && self.acp_preset_id.is_some()
    }
}

/// Centered multi-step onboarding wizard mounted in `MainView`'s `OverlayHost`.
pub(crate) struct OnboardingDialog {
    store: Entity<AppStore>,
    overlays: Entity<ShellOverlayState>,
    focus_handle: FocusHandle,
    mode: OnboardingMode,
    step: OnboardingStep,
    scanning: bool,
    scan_generation: u64,
    rows: Vec<HarnessRowState>,
    selected_default_key: Option<String>,
    not_detected_expanded: bool,
    triggered_model_refreshes: HashSet<ProviderId>,
    pending_model_refreshes: Vec<ProviderId>,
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
        store: Entity<AppStore>,
        overlays: Entity<ShellOverlayState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();

        let store_sub = cx.observe(&store, |this, store, cx| {
            let (runtime_ready, has_runtime_error) = {
                let state = store.read(cx);

                (state.runtime_ready(), state.runtime_error().is_some())
            };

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

        let theme_sub = cx.observe_global::<Theme>(|_this, cx| cx.notify());
        let locale_sub = cx.observe_global::<UiLocale>(|_this, cx| cx.notify());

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

    fn start_harness_scan(&mut self, preserve_toggles: bool, cx: &mut Context<Self>) {
        self.scan_generation = self.scan_generation.wrapping_add(1);

        let generation = self.scan_generation;

        self.scanning = true;

        cx.notify();

        let bridge = self.store.read(cx).bridge().clone();
        let dialog_weak = cx.entity().downgrade();

        bridge.detect_onboarding_harnesses(cx, move |candidates, async_cx| {
            let _ = dialog_weak.update(async_cx, |this, cx| {
                if this.scan_generation != generation {
                    return;
                }

                this.apply_scan_results(candidates, preserve_toggles, cx);
            });
        });
    }

    fn apply_scan_results(
        &mut self,
        candidates: Vec<OnboardingHarnessCandidate>,
        preserve_toggles: bool,
        cx: &mut Context<Self>,
    ) {
        let previous: HashMap<String, (bool, OnboardingDetectState, Option<ProviderId>)> =
            if preserve_toggles {
                self.rows
                    .iter()
                    .map(|row| {
                        (
                            row.key.clone(),
                            (
                                row.enabled,
                                row.detect_state,
                                row.existing_provider_id.clone(),
                            ),
                        )
                    })
                    .collect()
            } else {
                HashMap::new()
            };

        let mut next_rows = Vec::with_capacity(candidates.len());

        for candidate in candidates {
            let mut row = HarnessRowState::from_candidate(candidate, self.mode);

            if let Some((prev_enabled, prev_state, prev_id)) = previous.get(&row.key) {
                if row.existing_provider_id.is_none() {
                    row.existing_provider_id = prev_id.clone();
                }

                if *prev_state == OnboardingDetectState::NotFound
                    && row.detect_state == OnboardingDetectState::Installed
                {
                    row.enabled = true;
                } else {
                    row.enabled = *prev_enabled;
                }
            }

            next_rows.push(row);
        }

        self.rows = next_rows;
        self.scanning = false;

        self.ensure_valid_default_selection(cx);

        cx.notify();
    }

    fn ensure_valid_default_selection(&mut self, cx: &App) {
        if let Some(current_key) = &self.selected_default_key
            && self
                .rows
                .iter()
                .any(|row| &row.key == current_key && row.enabled)
        {
            return;
        }

        if self.mode == OnboardingMode::Rerun {
            let store_default = self.store.read(cx).default_provider_id().clone();

            if let Some(matched) = self.rows.iter().find(|row| {
                row.enabled && row.existing_provider_id.as_ref() == Some(&store_default)
            }) {
                self.selected_default_key = Some(matched.key.clone());

                return;
            }
        }

        self.selected_default_key = self
            .rows
            .iter()
            .find(|row| {
                row.enabled
                    && row.is_builtin
                    && row.detect_state == OnboardingDetectState::Installed
            })
            .or_else(|| {
                self.rows
                    .iter()
                    .find(|row| row.enabled && row.detect_state == OnboardingDetectState::Installed)
            })
            .or_else(|| self.rows.iter().find(|row| row.enabled))
            .map(|row| row.key.clone());
    }

    fn go_to_step(&mut self, step: OnboardingStep, cx: &mut Context<Self>) {
        if self.step != step {
            self.step = step;

            self.scroll_handle.scroll_to_item(0);

            cx.notify();
        }
    }

    fn toggle_harness_row(&mut self, key: &str, enabled: bool, cx: &mut Context<Self>) {
        if let Some(row) = self.rows.iter_mut().find(|row| row.key == key) {
            row.enabled = enabled;
        }

        self.ensure_valid_default_selection(cx);

        cx.notify();
    }

    fn set_default_harness(&mut self, key: &str, cx: &mut Context<Self>) {
        if let Some(row) = self.rows.iter_mut().find(|row| row.key == key) {
            if !row.enabled {
                row.enabled = true;
            }

            self.selected_default_key = Some(row.key.clone());

            cx.notify();
        }
    }

    fn commit_harnesses_and_advance(&mut self, cx: &mut Context<Self>) {
        let any_enabled = self.rows.iter().any(|row| row.enabled);

        let mut next_sort_order = self
            .store
            .read(cx)
            .providers()
            .iter()
            .map(|provider| provider.sort_order)
            .max()
            .unwrap_or(0)
            .saturating_add(1);

        // 1. Create any newly enabled ACP preset providers first so at least one provider is
        //    enabled before disabling uninstalled built-in providers.
        for row in &mut self.rows {
            if row.enabled && row.existing_provider_id.is_none() {
                let Some(preset_id) = row.acp_preset_id else {
                    continue;
                };

                // Deduplicate against store in case a matching ACP preset was added concurrently.
                let already_present =
                    self.store
                        .read(cx)
                        .providers()
                        .iter()
                        .find_map(|entry| match &entry.options {
                            ProviderOptions::Acp(opts)
                                if opts.preset.as_deref() == Some(preset_id) =>
                            {
                                Some(entry.id.clone())
                            }
                            _ => None,
                        });

                if let Some(existing_id) = already_present {
                    row.existing_provider_id = Some(existing_id);

                    continue;
                }

                if let Some(config) = build_acp_preset_provider_config(preset_id, next_sort_order) {
                    next_sort_order = next_sort_order.saturating_add(1);

                    let saved = self
                        .store
                        .update(cx, |store, cx| store.save_provider(config, cx));

                    if let Ok(saved) = saved {
                        row.existing_provider_id = Some(saved.id);
                    }
                }
            }
        }

        // 2. Enable all checked existing providers.
        for row in &self.rows {
            if row.enabled
                && let Some(provider_id) = &row.existing_provider_id
            {
                let _ = self.store.update(cx, |store, cx| {
                    store.set_provider_enabled(provider_id, true, cx)
                });
            }
        }

        // 3. Disable unchecked existing providers only when at least one provider remains enabled.
        if any_enabled {
            for row in &self.rows {
                if !row.enabled
                    && let Some(provider_id) = &row.existing_provider_id
                {
                    let _ = self.store.update(cx, |store, cx| {
                        store.set_provider_enabled(provider_id, false, cx)
                    });
                }
            }
        }

        // 4. Persist selected default provider.
        if let Some(default_key) = &self.selected_default_key
            && let Some(default_id) = self
                .rows
                .iter()
                .find(|row| &row.key == default_key && row.enabled)
                .and_then(|row| row.existing_provider_id.clone())
        {
            let _ = self.store.update(cx, |store, cx| {
                store.set_default_provider_id(default_id, cx)
            });
        }

        // 5. Silently kick off concurrent background model list discovery for every enabled
        //    runnable Harness whose model cache is still empty.
        let targets: Vec<ProviderId> = self
            .rows
            .iter()
            .filter(|row| row.enabled && row.detect_state != OnboardingDetectState::NotFound)
            .filter_map(|row| row.existing_provider_id.clone())
            .collect();

        for provider_id in targets {
            let already_cached_or_running = {
                let state = self.store.read(cx);

                !state.provider_models(&provider_id).is_empty()
                    || state.is_provider_models_refreshing(&provider_id)
            };

            if already_cached_or_running
                || !self.triggered_model_refreshes.insert(provider_id.clone())
            {
                continue;
            }

            self.enqueue_or_dispatch_model_refresh(provider_id, cx);
        }

        self.go_to_step(OnboardingStep::Workspace, cx);
    }

    fn enqueue_or_dispatch_model_refresh(
        &mut self,
        provider_id: ProviderId,
        cx: &mut Context<Self>,
    ) {
        let (runtime_ready, has_runtime_error) = {
            let state = self.store.read(cx);

            (state.runtime_ready(), state.runtime_error().is_some())
        };

        if runtime_ready {
            self.dispatch_model_refresh(provider_id, cx);
        } else if !has_runtime_error && !self.pending_model_refreshes.contains(&provider_id) {
            self.pending_model_refreshes.push(provider_id);
        }
    }

    fn dispatch_model_refresh(&mut self, provider_id: ProviderId, cx: &mut Context<Self>) {
        self.store.update(cx, |store, cx| {
            store.set_provider_models_refreshing(provider_id.clone(), true, cx);
        });

        let bridge = self.store.read(cx).bridge().clone();
        let store = self.store.clone();
        let target_id = provider_id.clone();

        bridge.refresh_provider_models(provider_id, cx, move |outcome, async_cx| {
            store.update(async_cx, |store, cx| {
                store.set_provider_models_refreshing(target_id.clone(), false, cx);

                if let Ok(models) = outcome
                    && !models.is_empty()
                {
                    store.set_provider_discovered_models(target_id.clone(), models, cx);
                }
            });
        });
    }

    fn skip_onboarding(&mut self, cx: &mut Context<Self>) {
        // Silently pre-warm the default provider's model cache if our scan already confirmed it
        // is locally installed and has no cached models yet.
        let default_target = {
            let store = self.store.read(cx);

            store.default_provider().and_then(|provider| {
                let installed = self.rows.iter().any(|row| {
                    row.existing_provider_id.as_ref() == Some(&provider.id)
                        && row.detect_state == OnboardingDetectState::Installed
                });

                (installed
                    && store.provider_models(&provider.id).is_empty()
                    && !store.is_provider_models_refreshing(&provider.id)
                    && store.runtime_ready())
                .then(|| provider.id.clone())
            })
        };

        if let Some(provider_id) = default_target {
            let store = self.store.clone();
            let bridge = self.store.read(cx).bridge().clone();
            let target_id = provider_id.clone();

            store.update(cx, |store, cx| {
                store.set_provider_models_refreshing(provider_id.clone(), true, cx);
            });

            bridge.refresh_provider_models(provider_id, cx, move |outcome, async_cx| {
                store.update(async_cx, |store, cx| {
                    store.set_provider_models_refreshing(target_id.clone(), false, cx);

                    if let Ok(models) = outcome
                        && !models.is_empty()
                    {
                        store.set_provider_discovered_models(target_id.clone(), models, cx);
                    }
                });
            });
        }

        self.store.update(cx, |store, cx| {
            store.set_onboarding_completed(true, cx);
        });

        self.overlays.update(cx, |overlays, cx| {
            overlays.dismiss_onboarding(cx);
        });
    }

    fn finish_onboarding(&mut self, cx: &mut Context<Self>) {
        self.store.update(cx, |store, cx| {
            store.set_onboarding_completed(true, cx);
        });

        self.overlays.update(cx, |overlays, cx| {
            overlays.dismiss_onboarding(cx);
        });
    }

    fn browse_and_add_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
                let result =
                    store.update(cx, |store, cx| store.open_permanent_directory(&chosen, cx));

                if let Err(err) = result {
                    overlays.update(cx, |overlays, cx| {
                        overlays.push_toast(
                            ToastTone::Error,
                            tr!(cx, "workspace.add"),
                            Some(SharedString::from(err.to_string())),
                            cx,
                        );
                    });
                }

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

            let number_circle = div()
                .flex()
                .items_center()
                .justify_center()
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
                .px(px(6.0))
                .py(px(4.0))
                .rounded(px(8.0))
                .child(number_circle)
                .child(
                    div()
                        .text_size(px(12.5))
                        .font_weight(if is_active {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::MEDIUM
                        })
                        .text_color(label_color)
                        .child(label),
                );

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

    fn render_step_appearance(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let prefs = self.store.read(cx).preferences();

        let locale_index = match prefs.locale {
            LocalePreference::System => 0,
            LocalePreference::En => 1,
            LocalePreference::ZhCn => 2,
        };

        let appearance_index = match prefs.theme {
            ThemePreference::System => 0,
            ThemePreference::Light => 1,
            ThemePreference::Dark => 2,
        };

        let store_locale = self.store.clone();
        let store_theme = self.store.clone();

        div()
            .flex()
            .flex_col()
            .gap(px(18.0))
            .pt(px(16.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(14.0))
                    .p(px(16.0))
                    .rounded(px(12.0))
                    .border_1()
                    .border_color(theme.border_subtle)
                    .bg(theme.bg_control)
                    .child(img(APP_ICON_ASSET_PATH).size(px(44.0)).flex_shrink_0())
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(px(17.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.fg_primary)
                                    .child(tr!(cx, "onboarding.title")),
                            )
                            .child(
                                div()
                                    .text_size(px(13.0))
                                    .text_color(theme.fg_muted)
                                    .child(tr!(cx, "onboarding.subtitle")),
                            ),
                    ),
            )
            .child(
                SettingGroup::new()
                    .row(
                        SettingRow::new(tr!(cx, "onboarding.language_label"))
                            .description(tr!(cx, "onboarding.language_desc"))
                            .control(
                                SegmentedControl::new(
                                    "onboarding-locale-select",
                                    vec![
                                        SegmentOption::text(tr!(cx, "settings.system_mode")),
                                        SegmentOption::text("English"),
                                        SegmentOption::text("简体中文"),
                                    ],
                                    locale_index,
                                )
                                .on_select(
                                    move |&index, _window, cx| {
                                        let next = match index {
                                            1 => LocalePreference::En,
                                            2 => LocalePreference::ZhCn,
                                            _ => LocalePreference::System,
                                        };

                                        store_locale.update(cx, |store, cx| {
                                            store.set_locale_preference(next, cx);
                                        });
                                    },
                                ),
                            ),
                    )
                    .row(
                        SettingRow::new(tr!(cx, "onboarding.appearance_label"))
                            .description(tr!(cx, "onboarding.appearance_desc"))
                            .control(
                                SegmentedControl::new(
                                    "onboarding-appearance-select",
                                    vec![
                                        SegmentOption::with_icon(
                                            IconName::Monitor,
                                            tr!(cx, "settings.system_mode"),
                                        ),
                                        SegmentOption::with_icon(
                                            IconName::Sun,
                                            tr!(cx, "settings.light_mode"),
                                        ),
                                        SegmentOption::with_icon(
                                            IconName::Moon,
                                            tr!(cx, "settings.dark_mode"),
                                        ),
                                    ],
                                    appearance_index,
                                )
                                .on_select(
                                    move |&index, _window, cx| {
                                        let next = match index {
                                            1 => ThemePreference::Light,
                                            2 => ThemePreference::Dark,
                                            _ => ThemePreference::System,
                                        };

                                        store_theme.update(cx, |store, cx| {
                                            store.set_theme_preference(next, cx);
                                        });
                                    },
                                ),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn render_step_harnesses(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();

        let installed_rows: Vec<&HarnessRowState> = self
            .rows
            .iter()
            .filter(|row| row.detect_state == OnboardingDetectState::Installed)
            .collect();

        let on_demand_rows: Vec<&HarnessRowState> = self
            .rows
            .iter()
            .filter(|row| row.detect_state == OnboardingDetectState::AvailableViaNpx)
            .collect();

        let not_detected_rows: Vec<&HarnessRowState> = self
            .rows
            .iter()
            .filter(|row| row.detect_state == OnboardingDetectState::NotFound)
            .collect();

        let mut header_bar = div()
            .flex()
            .items_start()
            .justify_between()
            .gap(px(12.0))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(3.0))
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .text_size(px(15.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.fg_primary)
                                    .child(tr!(cx, "onboarding.harnesses_heading")),
                            )
                            .child(
                                Badge::new(tr!(
                                    cx,
                                    "onboarding.detected_summary",
                                    count = installed_rows.len()
                                ))
                                .tone(
                                    if installed_rows.is_empty() {
                                        UiTone::Neutral
                                    } else {
                                        UiTone::Ok
                                    },
                                ),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(12.5))
                            .text_color(theme.fg_muted)
                            .child(tr!(cx, "onboarding.harnesses_subtitle")),
                    ),
            );

        header_bar = header_bar.child(
            div()
                .debug_selector(|| "onboarding-rescan".to_string())
                .child(
                    Button::new("onboarding-rescan-btn", tr!(cx, "onboarding.rescan"))
                        .size(UiSize::Xs)
                        .secondary()
                        .icon(IconName::RefreshCw)
                        .loading(self.scanning)
                        .disabled(self.scanning)
                        .on_click(cx.listener(|this, _event, _window, cx| {
                            this.start_harness_scan(true, cx);
                        })),
                ),
        );

        let mut content = div()
            .flex()
            .flex_col()
            .gap(px(14.0))
            .pt(px(14.0))
            .child(header_bar);

        if self.scanning && self.rows.is_empty() {
            content = content.child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap(px(10.0))
                    .py(px(40.0))
                    .rounded(px(12.0))
                    .border_1()
                    .border_color(theme.border_subtle)
                    .bg(theme.bg_control)
                    .child(Spinner::new().size(px(16.0)))
                    .child(
                        div()
                            .text_size(px(13.0))
                            .text_color(theme.fg_secondary)
                            .child(tr!(cx, "onboarding.scanning_harnesses")),
                    ),
            );

            return content.into_any_element();
        }

        if installed_rows.is_empty() {
            content = content.child(
                Banner::new(UiTone::Warn, tr!(cx, "onboarding.detected_none_desc"))
                    .title(tr!(cx, "onboarding.detected_none_title")),
            );
        } else {
            let mut list = div()
                .flex()
                .flex_col()
                .rounded(px(12.0))
                .border_1()
                .border_color(theme.border_subtle)
                .bg(theme.bg_control)
                .overflow_hidden();

            for (idx, row) in installed_rows.iter().enumerate() {
                list = list.child(self.render_harness_row(row, idx > 0, cx));
            }

            content = content.child(list);
        }

        if !on_demand_rows.is_empty() {
            let mut npx_section = div().flex().flex_col().gap(px(6.0)).child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.fg_secondary)
                            .child(tr!(cx, "onboarding.section_on_demand")),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(theme.fg_muted)
                            .child(tr!(cx, "onboarding.on_demand_npx_hint")),
                    ),
            );

            let mut list = div()
                .flex()
                .flex_col()
                .rounded(px(12.0))
                .border_1()
                .border_color(theme.border_subtle)
                .bg(theme.bg_control)
                .overflow_hidden();

            for (idx, row) in on_demand_rows.iter().enumerate() {
                list = list.child(self.render_harness_row(row, idx > 0, cx));
            }

            npx_section = npx_section.child(list);
            content = content.child(npx_section);
        }

        if !not_detected_rows.is_empty() {
            let expanded = self.not_detected_expanded;
            let hover_bg = theme.bg_control_hover;

            let toggle_header = div()
                .id("onboarding-not-detected-toggle")
                .flex()
                .items_center()
                .justify_between()
                .px(px(12.0))
                .py(px(8.0))
                .rounded(px(10.0))
                .bg(theme.bg_control)
                .border_1()
                .border_color(theme.border_subtle)
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.not_detected_expanded = !this.not_detected_expanded;

                    cx.notify();
                }))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            Icon::new(if expanded {
                                IconName::ChevronDown
                            } else {
                                IconName::ChevronRight
                            })
                            .size(px(14.0))
                            .color(theme.fg_muted),
                        )
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.fg_muted)
                                .child(tr!(
                                    cx,
                                    "onboarding.section_not_detected",
                                    count = not_detected_rows.len()
                                )),
                        ),
                );

            let mut collapsed_wrap = div().flex().flex_col().gap(px(6.0)).child(toggle_header);

            if expanded {
                let mut list = div()
                    .flex()
                    .flex_col()
                    .rounded(px(12.0))
                    .border_1()
                    .border_color(theme.border_subtle)
                    .bg(theme.bg_control)
                    .overflow_hidden();

                for (idx, row) in not_detected_rows.iter().enumerate() {
                    list = list.child(self.render_harness_row(row, idx > 0, cx));
                }

                collapsed_wrap = collapsed_wrap.child(list).child(
                    div()
                        .px(px(4.0))
                        .text_size(px(11.5))
                        .text_color(theme.fg_muted)
                        .child(tr!(cx, "onboarding.not_detected_hint")),
                );
            }

            content = content.child(collapsed_wrap);
        }

        content.into_any_element()
    }

    fn render_harness_row(
        &self,
        row: &HarnessRowState,
        with_top_border: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let is_default = self.selected_default_key.as_deref() == Some(row.key.as_str());
        let is_not_found = row.detect_state == OnboardingDetectState::NotFound;

        let logo = ProviderLogo::resolve(Some(row.kind), Some(&row.icon))
            .or_else(|| ProviderLogo::resolve(Some(row.kind), Some(&row.name)));

        let mut title_line = div().flex().items_center().gap(px(6.0)).min_w_0().child(
            div()
                .text_size(px(13.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(if is_not_found {
                    theme.fg_muted
                } else {
                    theme.fg_primary
                })
                .child(row.name.clone()),
        );

        if row.is_acp_preset() {
            title_line =
                title_line.child(Badge::new(tr!(cx, "onboarding.acp_badge")).tone(UiTone::Neutral));
        }

        if row.is_new_discovery {
            title_line =
                title_line.child(Badge::new(tr!(cx, "onboarding.new_badge")).tone(UiTone::Accent));
        }

        match row.detect_state {
            OnboardingDetectState::Installed => {
                let badge_label = row
                    .version
                    .as_ref()
                    .map(|ver| SharedString::from(format!("v{ver}")))
                    .unwrap_or_else(|| tr!(cx, "onboarding.ready_badge"));

                title_line = title_line.child(Badge::new(badge_label).tone(UiTone::Ok));
            }
            OnboardingDetectState::AvailableViaNpx => {
                title_line = title_line
                    .child(Badge::new(tr!(cx, "onboarding.npx_badge")).tone(UiTone::Warn));
            }
            OnboardingDetectState::NotFound => {
                title_line = title_line
                    .child(Badge::new(tr!(cx, "onboarding.not_found_badge")).tone(UiTone::Neutral));
            }
        }

        let mut info_col = div()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .flex_1()
            .min_w_0()
            .child(title_line);

        if let Some(path) = &row.resolved_path {
            let full_path = SharedString::from(path.clone());

            info_col = info_col.child(
                div()
                    .id(SharedString::from(format!("onboarding-path-{}", row.key)))
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .font_family(theme.mono_font_family.clone())
                    .text_size(px(11.0))
                    .text_color(theme.fg_muted)
                    .tooltip(tooltip_text(full_path))
                    .child(path.clone()),
            );
        }

        let mut right_controls = div().flex().items_center().gap(px(10.0)).flex_shrink_0();

        if row.enabled && !is_not_found {
            let key_for_default = row.key.clone();
            let debug_key = row.key.clone();

            let default_btn = if is_default {
                Button::new(
                    SharedString::from(format!("onboarding-default-{}", row.key)),
                    tr!(cx, "onboarding.default_badge"),
                )
                .size(UiSize::Xs)
                .secondary()
                .icon(IconName::Star)
            } else {
                Button::new(
                    SharedString::from(format!("onboarding-default-{}", row.key)),
                    tr!(cx, "onboarding.set_default"),
                )
                .size(UiSize::Xs)
                .ghost()
                .on_click(cx.listener(move |this, _event, _window, cx| {
                    this.set_default_harness(&key_for_default, cx);
                }))
            };

            right_controls = right_controls.child(
                div()
                    .debug_selector(move || format!("onboarding-harness-default:{debug_key}"))
                    .child(default_btn),
            );
        }

        let key_for_toggle = row.key.clone();
        let debug_toggle_key = row.key.clone();

        right_controls = right_controls.child(
            div()
                .debug_selector(move || format!("onboarding-harness-toggle:{debug_toggle_key}"))
                .child(
                    ToggleSwitch::new(
                        SharedString::from(format!("onboarding-toggle-{}", row.key)),
                        row.enabled,
                    )
                    .on_toggle(cx.listener(
                        move |this, &checked, _window, cx| {
                            this.toggle_harness_row(&key_for_toggle, checked, cx);
                        },
                    )),
                ),
        );

        let mut container = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .px(px(14.0))
            .py(px(11.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .flex_1()
                    .min_w_0()
                    .child(ProviderIcon::new(logo).size(px(20.0)))
                    .child(info_col),
            )
            .child(right_controls);

        if with_top_border {
            container = container.border_t_1().border_color(theme.border_subtle);
        }

        container.into_any_element()
    }

    fn render_step_workspace(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let workspaces = self.store.read(cx).workspaces().to_vec();

        let choose_label = if workspaces.is_empty() {
            tr!(cx, "onboarding.choose_folder")
        } else {
            tr!(cx, "onboarding.add_another_folder")
        };

        let mut ws_card = div()
            .debug_selector(|| "onboarding-workspace-card".to_string())
            .flex()
            .flex_col()
            .gap(px(14.0))
            .p(px(18.0))
            .rounded(px(12.0))
            .border_1()
            .border_color(theme.border_subtle)
            .bg(theme.bg_control)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(12.0))
                            .flex_1()
                            .min_w_0()
                            .child(
                                Icon::new(IconName::FolderOpen)
                                    .size(px(20.0))
                                    .color(theme.accent),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(3.0))
                                    .flex_1()
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_size(px(15.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme.fg_primary)
                                            .child(tr!(cx, "onboarding.workspace_heading")),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.5))
                                            .text_color(theme.fg_muted)
                                            .child(tr!(cx, "onboarding.workspace_desc")),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .debug_selector(|| "onboarding-choose-folder".to_string())
                            .flex_shrink_0()
                            .child(
                                Button::new("onboarding-choose-folder-btn", choose_label)
                                    .size(UiSize::Sm)
                                    .secondary()
                                    .icon(IconName::Folder)
                                    .on_click(cx.listener(|this, _event, window, cx| {
                                        this.browse_and_add_workspace(window, cx);
                                    })),
                            ),
                    ),
            );

        if workspaces.is_empty() {
            ws_card = ws_card.child(
                div()
                    .px(px(14.0))
                    .py(px(12.0))
                    .rounded(px(8.0))
                    .bg(theme.bg_panel)
                    .border_1()
                    .border_color(theme.border_subtle)
                    .text_size(px(12.5))
                    .text_color(theme.fg_muted)
                    .child(tr!(cx, "onboarding.no_workspace_added")),
            );
        } else {
            let mut ws_list = div().flex().flex_col().gap(px(8.0));

            for ws in &workspaces {
                let ws_id = ws.id.clone();
                let store_del = self.store.clone();

                ws_list = ws_list.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(10.0))
                        .px(px(14.0))
                        .py(px(10.0))
                        .rounded(px(8.0))
                        .bg(theme.bg_panel)
                        .border_1()
                        .border_color(theme.border_subtle)
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(10.0))
                                .flex_1()
                                .min_w_0()
                                .child(
                                    Icon::new(IconName::Folder)
                                        .size(px(15.0))
                                        .color(theme.fg_muted),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(2.0))
                                        .flex_1()
                                        .min_w_0()
                                        .child(
                                            div()
                                                .text_size(px(13.0))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(theme.fg_primary)
                                                .child(ws.name.clone()),
                                        )
                                        .child(
                                            div()
                                                .min_w_0()
                                                .overflow_hidden()
                                                .whitespace_nowrap()
                                                .text_ellipsis()
                                                .font_family(theme.mono_font_family.clone())
                                                .text_size(px(11.5))
                                                .text_color(theme.fg_muted)
                                                .child(ws.root_path.clone()),
                                        ),
                                ),
                        )
                        .child(
                            IconButton::new(
                                SharedString::from(format!(
                                    "onboarding-remove-ws-{}",
                                    ws.id.as_str()
                                )),
                                IconName::X,
                            )
                            .size(UiSize::Xs)
                            .ghost()
                            .on_click(move |_event, _window, cx| {
                                let _ = store_del
                                    .update(cx, |store, cx| store.delete_workspace(&ws_id, cx));
                            }),
                        ),
                );
            }

            ws_card = ws_card.child(ws_list);
        }

        div()
            .flex()
            .flex_col()
            .gap(px(16.0))
            .pt(px(16.0))
            .child(ws_card)
            .into_any_element()
    }

    fn render_footer(&self, cx: &Context<Self>) -> AnyElement {
        let mut left = div().flex().items_center().gap(px(8.0));
        let mut right = div().flex().items_center().gap(px(8.0));

        match self.step {
            OnboardingStep::Appearance => {
                left = left.child(
                    div()
                        .debug_selector(|| "onboarding-skip".to_string())
                        .child(
                            Button::new("onboarding-skip-btn", tr!(cx, "onboarding.skip"))
                                .size(UiSize::Sm)
                                .ghost()
                                .on_click(cx.listener(|this, _event, _window, cx| {
                                    this.skip_onboarding(cx);
                                })),
                        ),
                );

                right = right.child(
                    div()
                        .debug_selector(|| "onboarding-next".to_string())
                        .child(
                            Button::new("onboarding-next-btn", tr!(cx, "onboarding.next"))
                                .size(UiSize::Sm)
                                .primary()
                                .trailing_icon(IconName::ArrowRight)
                                .on_click(cx.listener(|this, _event, _window, cx| {
                                    this.go_to_step(OnboardingStep::Harnesses, cx);
                                })),
                        ),
                );
            }
            OnboardingStep::Harnesses => {
                left = left
                    .child(
                        div()
                            .debug_selector(|| "onboarding-back".to_string())
                            .child(
                                Button::new("onboarding-back-btn", tr!(cx, "onboarding.back"))
                                    .size(UiSize::Sm)
                                    .secondary()
                                    .icon(IconName::ArrowLeft)
                                    .on_click(cx.listener(|this, _event, _window, cx| {
                                        this.go_to_step(OnboardingStep::Appearance, cx);
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .debug_selector(|| "onboarding-skip".to_string())
                            .child(
                                Button::new("onboarding-skip-btn", tr!(cx, "onboarding.skip"))
                                    .size(UiSize::Sm)
                                    .ghost()
                                    .on_click(cx.listener(|this, _event, _window, cx| {
                                        this.skip_onboarding(cx);
                                    })),
                            ),
                    );

                right = right.child(
                    div()
                        .debug_selector(|| "onboarding-next".to_string())
                        .child(
                            Button::new("onboarding-next-btn", tr!(cx, "onboarding.next"))
                                .size(UiSize::Sm)
                                .primary()
                                .trailing_icon(IconName::ArrowRight)
                                .disabled(self.scanning && self.rows.is_empty())
                                .on_click(cx.listener(|this, _event, _window, cx| {
                                    this.commit_harnesses_and_advance(cx);
                                })),
                        ),
                );
            }
            OnboardingStep::Workspace => {
                left = left.child(
                    div()
                        .debug_selector(|| "onboarding-back".to_string())
                        .child(
                            Button::new("onboarding-back-btn", tr!(cx, "onboarding.back"))
                                .size(UiSize::Sm)
                                .secondary()
                                .icon(IconName::ArrowLeft)
                                .on_click(cx.listener(|this, _event, _window, cx| {
                                    this.go_to_step(OnboardingStep::Harnesses, cx);
                                })),
                        ),
                );

                right = right.child(
                    div()
                        .debug_selector(|| "onboarding-finish".to_string())
                        .child(
                            Button::new("onboarding-finish-btn", tr!(cx, "onboarding.finish"))
                                .size(UiSize::Sm)
                                .primary()
                                .icon(IconName::Check)
                                .on_click(cx.listener(|this, _event, _window, cx| {
                                    this.finish_onboarding(cx);
                                })),
                        ),
                );
            }
        }

        div()
            .debug_selector(|| "onboarding-footer".to_string())
            .flex()
            .items_center()
            .justify_between()
            .w_full()
            .child(left)
            .child(right)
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

        let body = div()
            .flex()
            .flex_col()
            .w_full()
            .pt(px(20.0))
            .child(self.render_stepper(cx))
            .child(
                div()
                    .debug_selector(|| "onboarding-scroll-viewport".to_string())
                    .relative()
                    .w_full()
                    .h(px(scroll_height))
                    .overflow_hidden()
                    .child(
                        div()
                            .id("onboarding-step-scroll")
                            .size_full()
                            .overflow_y_scroll()
                            .track_scroll(&self.scroll_handle)
                            .child(div().w_full().pr(px(6.0)).pb(px(12.0)).child(step_content)),
                    )
                    .child(Scrollbar::vertical(self.scroll_handle.clone())),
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
