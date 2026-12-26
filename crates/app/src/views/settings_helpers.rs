//! Shared helpers for settings panels and dialogs: toast dispatch, enum segmented controls,
//! boolean preference rows, file/directory pickers, provider model warm-up, and inline footers.

pub(super) use crate::settings_group;

use std::path::PathBuf;
use std::rc::Rc;

use gpui::{
    AnyElement, App, AppContext, AsyncApp, ClickEvent, Context, ElementId, Entity,
    FileDialogFilter, Focusable, Hsla, InteractiveElement, IntoElement, ParentElement,
    PathPromptOptions, Pixels, SharedString, StatefulInteractiveElement, Styled, Subscription,
    Task, WeakEntity, Window, div, px,
};
use nmd_base::id::{ChatId, ProviderId, WorkspaceId};
use nmd_chat_ui::{ImageActionNotice, ProviderIcon, ProviderLogo};
use nmd_i18n::{UiLocale, tr, translate_in_app};
use nmd_protocol::provider::{ModelDiscoverySource, ProviderStatus, ProviderType};
use nmd_protocol::terminal::{TerminalPreferences, TerminalPreferencesPatch};
use nmd_storage::preferences::{AppPreferences, AppPreferencesPatch, SendShortcut};
use nmd_storage::records::ChatRecord;
use nmd_ui::{
    Button, Disableable, Icon, IconName, ModalDialog, OVERLAY_PRIORITY_DIALOG_SELECT,
    SegmentOption, SegmentedControl, Select, SelectAlign, SelectOption, SettingRow, StyledExt,
    TextInputView, Theme, ToastTone, ToggleSwitch, UiSize, ValueStepper, center_box, h_between_gap,
    h_stack, text_el,
};
use tokio::sync::watch;

use super::ShellOverlayState;
use super::settings_dialog::SettingsSection;
use crate::app_state::{AppState, ProviderModelNotice};
use crate::shortcuts::send_shortcut_label;
use crate::utils::{resolve_provider_config_logo, resolve_provider_logo};

pub(super) const SETTINGS_SELECT_PRIORITY: usize = OVERLAY_PRIORITY_DIALOG_SELECT;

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

    fn toast_image_action(&self, notice: &ImageActionNotice, cx: &mut App) {
        match notice {
            ImageActionNotice::Copied => {
                let title = tr!(cx, "lightbox.image_copied");
                self.toast_ok(title, None, cx);
            }
            ImageActionNotice::CopyFailed(err) => {
                let title = tr!(cx, "lightbox.image_copy_failed");
                self.toast_err(title, Some(err.clone()), cx);
            }
            ImageActionNotice::Saved(filename) => {
                let title = tr!(cx, "lightbox.image_saved", filename = filename.as_ref());
                self.toast_ok(title, None, cx);
            }
            ImageActionNotice::SaveFailed(err) => {
                let title = tr!(cx, "lightbox.image_save_failed");
                self.toast_err(title, Some(err.clone()), cx);
            }
        }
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
        if let Some(&value) = values.get(index)
            && value != current
        {
            on_change(value, window, cx);
        }
    })
}

/// Builds a standard boolean `SettingRow` connected to an arbitrary toggle callback.
pub(super) fn toggle_setting_row(
    id: &'static str,
    title: impl Into<SharedString>,
    description: Option<SharedString>,
    checked: bool,
    debug_selector: Option<&'static str>,
    on_toggle: impl Fn(&bool, &mut Window, &mut App) + 'static,
) -> SettingRow {
    let toggle = ToggleSwitch::new(id, checked).on_toggle(on_toggle);

    build_setting_row(
        title,
        toggle.into_any_element(),
        RowOpts {
            description,
            debug_selector,
            ..RowOpts::default()
        },
    )
}

type PatchDispatcher<P> = Rc<dyn Fn(P, &mut Window, &mut App)>;

pub(super) type SelectOpenChangeHandler = Rc<dyn Fn(&bool, &mut Window, &mut App)>;

/// Optional row chrome shared across declarative `PrefsBinder` controls.
#[derive(Default)]
pub(super) struct RowOpts {
    pub(super) description: Option<SharedString>,
    pub(super) debug_selector: Option<&'static str>,
    pub(super) disabled: bool,
    pub(super) compact: bool,
    pub(super) leading_control: Option<AnyElement>,
}

/// Configuration for `PrefsBinder::select` and `PrefsBinder::select_indexed`.
pub(super) struct SelectOpts {
    pub(super) row: RowOpts,
    pub(super) min_width: Pixels,
    pub(super) menu_width: Option<Pixels>,
    pub(super) priority: usize,
    pub(super) on_open_change: Option<SelectOpenChangeHandler>,
}

impl Default for SelectOpts {
    fn default() -> Self {
        Self {
            row: RowOpts::default(),
            min_width: px(164.0),
            menu_width: None,
            priority: SETTINGS_SELECT_PRIORITY,
            on_open_change: None,
        }
    }
}

/// Numeric bounds and stepping operations for `PrefsBinder::stepper`.
pub(super) trait StepperValue: Copy + 'static {
    fn step_clamped(self, dir: i8, step: Self, min: Self, max: Self) -> Self;

    fn bounds_state(self, min: Self, max: Self, default: Self, eps: Self) -> (bool, bool, bool);
}

impl StepperValue for u8 {
    fn step_clamped(self, dir: i8, step: Self, min: Self, max: Self) -> Self {
        (i16::from(self) + i16::from(dir) * i16::from(step)).clamp(i16::from(min), i16::from(max))
            as u8
    }

    fn bounds_state(self, min: Self, max: Self, default: Self, _eps: Self) -> (bool, bool, bool) {
        (self <= min, self >= max, self == default)
    }
}

impl StepperValue for f32 {
    fn step_clamped(self, dir: i8, step: Self, min: Self, max: Self) -> Self {
        (((self + f32::from(dir) * step) / step).round() * step).clamp(min, max)
    }

    fn bounds_state(self, min: Self, max: Self, default: Self, eps: Self) -> (bool, bool, bool) {
        (
            self <= min + eps,
            self >= max - eps,
            (self - default).abs() < eps,
        )
    }
}

/// Static range and label formatter specification for a `ValueStepper` preference row.
#[derive(Clone, Copy)]
pub(super) struct StepperSpec<T> {
    pub(super) min: T,
    pub(super) max: T,
    pub(super) step: T,
    pub(super) default: T,
    pub(super) epsilon: T,
    pub(super) format: fn(T) -> SharedString,
}

/// Reusable specification for a boolean preference row shared across multiple settings sections.
#[derive(Clone, Copy)]
pub(super) struct TogglePrefSpec<S, P> {
    pub(super) title_key: &'static str,
    pub(super) desc_key: Option<&'static str>,
    pub(super) get: fn(&S) -> bool,
    pub(super) set: fn(&mut P, bool),
}

pub(super) const AUTO_PRE_TRUST_PREF: TogglePrefSpec<AppPreferences, AppPreferencesPatch> =
    TogglePrefSpec {
        title_key: "settings.auto_pre_trust",
        desc_key: Some("settings.auto_pre_trust_desc"),
        get: |p| p.auto_pre_trust_workspaces,
        set: |p, enabled| p.auto_pre_trust_workspaces = Some(enabled),
    };

pub(super) const MONITOR_EXTERNAL_SESSIONS_PREF: TogglePrefSpec<
    AppPreferences,
    AppPreferencesPatch,
> = TogglePrefSpec {
    title_key: "settings.monitor_external_session_changes",
    desc_key: Some("settings.monitor_external_session_changes_desc"),
    get: |p| p.monitor_external_session_changes,
    set: |p, enabled| p.monitor_external_session_changes = Some(enabled),
};

#[cfg(test)]
const SHARED_TOGGLE_PREFS: &[TogglePrefSpec<AppPreferences, AppPreferencesPatch>] =
    &[AUTO_PRE_TRUST_PREF, MONITOR_EXTERNAL_SESSIONS_PREF];

fn build_setting_row(
    title: impl Into<SharedString>,
    control: AnyElement,
    opts: RowOpts,
) -> SettingRow {
    let primary: AnyElement = match opts.debug_selector {
        Some(sel) => div()
            .debug_selector(move || sel.to_string())
            .child(control)
            .into_any_element(),
        None => control,
    };

    let control_el: AnyElement = match opts.leading_control {
        Some(leading) => h_stack(8.0)
            .child(leading)
            .child(primary)
            .into_any_element(),
        None => primary,
    };

    let mut row = SettingRow::new(title);

    if let Some(desc) = opts.description {
        row = row.description(desc);
    }
    if opts.compact {
        row = row.compact();
    }

    row.control(control_el)
}

fn dispatch_field<P: Default, T>(
    dispatch: &PatchDispatcher<P>,
    set_field: fn(&mut P, T),
    value: T,
    window: &mut Window,
    cx: &mut App,
) {
    let mut patch = P::default();
    set_field(&mut patch, value);
    dispatch(patch, window, cx);
}

/// Declarative row builder binding settings controls to a snapshot `S` and patch dispatcher `P`.
pub(super) struct PrefsBinder<'a, S, P> {
    snapshot: &'a S,
    dispatch: PatchDispatcher<P>,
}

impl<'a> PrefsBinder<'a, AppPreferences, AppPreferencesPatch> {
    pub(super) fn app(store: &Entity<AppState>, prefs: &'a AppPreferences) -> Self {
        let store = store.clone();
        Self::custom(prefs, move |patch, _, cx| {
            store.update(cx, |s, cx| s.patch_preferences(patch, cx));
        })
    }
}

impl<'a> PrefsBinder<'a, TerminalPreferences, TerminalPreferencesPatch> {
    pub(super) fn terminal(store: &Entity<AppState>, prefs: &'a TerminalPreferences) -> Self {
        let store = store.clone();
        Self::custom(prefs, move |patch, _, cx| {
            store.update(cx, |s, cx| s.patch_terminal_preferences(patch, cx));
        })
    }
}

impl<'a, S, P> PrefsBinder<'a, S, P> {
    pub(super) fn custom(
        snapshot: &'a S,
        dispatch: impl Fn(P, &mut Window, &mut App) + 'static,
    ) -> Self {
        Self {
            snapshot,
            dispatch: Rc::new(dispatch),
        }
    }
}

impl<'a, S, P: Default + 'static> PrefsBinder<'a, S, P> {
    pub(super) fn toggle(
        &self,
        id: &'static str,
        title: impl Into<SharedString>,
        read: fn(&S) -> bool,
        set_field: fn(&mut P, bool),
        opts: RowOpts,
    ) -> SettingRow {
        let dispatch = Rc::clone(&self.dispatch);

        let toggle = ToggleSwitch::new(id, read(self.snapshot))
            .disabled(opts.disabled)
            .on_toggle(move |&checked, window, cx| {
                dispatch_field(&dispatch, set_field, checked, window, cx);
            });

        build_setting_row(title, toggle.into_any_element(), opts)
    }

    pub(super) fn toggle_spec(
        &self,
        id: &'static str,
        spec: TogglePrefSpec<S, P>,
        mut opts: RowOpts,
        cx: &App,
    ) -> SettingRow {
        if opts.description.is_none()
            && let Some(desc_key) = spec.desc_key
        {
            opts.description = Some(translate_in_app(cx, desc_key));
        }

        self.toggle(
            id,
            translate_in_app(cx, spec.title_key),
            spec.get,
            spec.set,
            opts,
        )
    }

    pub(super) fn segmented_control<T: Copy + PartialEq + 'static>(
        &self,
        id: impl Into<SharedString>,
        items: &[(T, SharedString)],
        read: fn(&S) -> T,
        set_field: fn(&mut P, T),
        compact: bool,
    ) -> SegmentedControl {
        let dispatch = Rc::clone(&self.dispatch);

        enum_segmented_control(id, items, read(self.snapshot), move |next, window, cx| {
            dispatch_field(&dispatch, set_field, next, window, cx);
        })
        .compact(compact)
    }

    pub(super) fn segmented<T: Copy + PartialEq + 'static>(
        &self,
        id: impl Into<SharedString>,
        title: impl Into<SharedString>,
        items: &[(T, SharedString)],
        read: fn(&S) -> T,
        set_field: fn(&mut P, T),
        mut opts: RowOpts,
    ) -> SettingRow {
        let control_compact = opts.compact;
        opts.compact = false;
        let control = self.segmented_control(id, items, read, set_field, control_compact);

        build_setting_row(title, control.into_any_element(), opts)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn select<T: Clone + PartialEq + 'static>(
        &self,
        id: &'static str,
        title: impl Into<SharedString>,
        values: Vec<T>,
        options: Vec<SelectOption>,
        read: fn(&S) -> &T,
        set_field: fn(&mut P, T),
        opts: SelectOpts,
    ) -> SettingRow {
        let current = read(self.snapshot);
        let selected_index = values.iter().position(|v| v == current).unwrap_or(0);

        self.select_indexed(id, title, values, options, selected_index, set_field, opts)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn select_indexed<T: Clone + 'static>(
        &self,
        id: &'static str,
        title: impl Into<SharedString>,
        values: Vec<T>,
        options: Vec<SelectOption>,
        selected_index: usize,
        set_field: fn(&mut P, T),
        opts: SelectOpts,
    ) -> SettingRow {
        let dispatch = Rc::clone(&self.dispatch);

        let mut select = Select::auto(id, options, selected_index)
            .align(SelectAlign::Right)
            .min_width(opts.min_width)
            .priority(opts.priority)
            .disabled(opts.row.disabled)
            .on_select(move |&index, window, cx| {
                if let Some(next) = values.get(index).cloned() {
                    dispatch_field(&dispatch, set_field, next, window, cx);
                }
            });

        if let Some(menu_width) = opts.menu_width {
            select = select.menu_width(menu_width);
        }
        if let Some(on_open_change) = opts.on_open_change {
            select = select.on_open_change(move |open, w, cx| on_open_change(open, w, cx));
        }

        build_setting_row(title, select.into_any_element(), opts.row)
    }

    pub(super) fn stepper<T: StepperValue>(
        &self,
        id: &'static str,
        title: impl Into<SharedString>,
        read: fn(&S) -> T,
        spec: StepperSpec<T>,
        set_field: fn(&mut P, T),
        opts: RowOpts,
    ) -> SettingRow {
        let current = read(self.snapshot);
        let (at_min, at_max, is_default) =
            current.bounds_state(spec.min, spec.max, spec.default, spec.epsilon);
        let dec_next = current.step_clamped(-1, spec.step, spec.min, spec.max);
        let inc_next = current.step_clamped(1, spec.step, spec.min, spec.max);

        let on_step = |next: T| {
            let dispatch = Rc::clone(&self.dispatch);
            move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                dispatch_field(&dispatch, set_field, next, window, cx);
            }
        };

        let stepper = ValueStepper::new(id, (spec.format)(current))
            .disabled(opts.disabled)
            .decrement_disabled(at_min)
            .increment_disabled(at_max)
            .on_decrement(on_step(dec_next))
            .on_increment(on_step(inc_next))
            .show_reset(!is_default)
            .on_reset(on_step(spec.default));

        build_setting_row(title, stepper.into_any_element(), opts)
    }
}

/// Shared send-message shortcut preference row reused across `General` and `Shortcuts`.
pub(super) fn send_shortcut_row(
    bind: &PrefsBinder<'_, AppPreferences, AppPreferencesPatch>,
    id: &'static str,
    cx: &App,
) -> SettingRow {
    let mod_label = send_shortcut_label(SendShortcut::ModEnter, cx);

    bind.segmented(
        id,
        tr!(cx, "settings.send_message"),
        &[
            (SendShortcut::Enter, SharedString::new_static("Enter")),
            (SendShortcut::ModEnter, mod_label),
        ],
        |p| p.send_shortcut,
        |p, value| p.send_shortcut = Some(value),
        RowOpts::default(),
    )
}

/// Declarative builder for `SettingGroup` cards backed by a `PrefsBinder`.
#[macro_export]
macro_rules! settings_group {
    ($bind:expr, $cx:expr $(, title: $title:literal)? ; $($items:tt)*) => {{
        #[allow(unused_imports)]
        use $crate::views::settings_helpers::{RowOpts, SelectOpts};
        #[allow(unused_imports)]
        use gpui::{IntoElement, SharedString};
        #[allow(unused_imports)]
        use nmd_i18n::translate_in_app;
        use nmd_ui::SettingGroup;

        let mut __group = SettingGroup::new();
        $( __group = __group.title(translate_in_app($cx, $title)); )?
        settings_group!(@push __group, $bind, $cx; $($items)*);
        __group
    }};
    (@push $g:ident, $b:expr, $cx:expr;) => {};
    (@push $g:ident, $b:expr, $cx:expr; row($row:expr $(,)?) ; $($rest:tt)*) => {
        $g = $g.row($row);
        settings_group!(@push $g, $b, $cx; $($rest)*);
    };
    (@push $g:ident, $b:expr, $cx:expr; when ($cond:expr) => { $($inner:tt)* } $(;)? $($rest:tt)*) => {
        if $cond { settings_group!(@push $g, $b, $cx; $($inner)*); }
        settings_group!(@push $g, $b, $cx; $($rest)*);
    };
    (@push $g:ident, $b:expr, $cx:expr; toggle($id:expr, $f:ident, $t:literal $(, $($k:ident : $v:expr),* $(,)?)?) ; $($rest:tt)*) => {
        $g = $g.row($b.toggle($id, translate_in_app($cx, $t), |s| s.$f, |p, v| p.$f = Some(v), settings_group!(@row_opts $cx $(, $($k : $v),*)?)));
        settings_group!(@push $g, $b, $cx; $($rest)*);
    };
    (@push $g:ident, $b:expr, $cx:expr; toggle_spec($id:expr, $spec:expr $(, $($k:ident : $v:expr),* $(,)?)?) ; $($rest:tt)*) => {
        $g = $g.row($b.toggle_spec($id, $spec, settings_group!(@row_opts $cx $(, $($k : $v),*)?), $cx));
        settings_group!(@push $g, $b, $cx; $($rest)*);
    };
    (@push $g:ident, $b:expr, $cx:expr; nested_toggle($id:expr, $get:expr, $set:expr, $t:literal $(, $($k:ident : $v:expr),* $(,)?)?) ; $($rest:tt)*) => {
        $g = $g.row($b.toggle($id, translate_in_app($cx, $t), $get, $set, settings_group!(@row_opts $cx $(, $($k : $v),*)?)));
        settings_group!(@push $g, $b, $cx; $($rest)*);
    };
    (@push $g:ident, $b:expr, $cx:expr; segmented($id:expr, $f:ident, $t:literal, [ $( ( $($seg:tt)+ ) ),* $(,)? ] $(, $($k:ident : $v:expr),* $(,)?)?) ; $($rest:tt)*) => {
        $g = $g.row($b.segmented($id, translate_in_app($cx, $t), &[ $( settings_group!(@seg $cx; $($seg)+) ),* ], |s| s.$f, |p, v| p.$f = Some(v), settings_group!(@row_opts $cx $(, $($k : $v),*)?)));
        settings_group!(@push $g, $b, $cx; $($rest)*);
    };
    (@push $g:ident, $b:expr, $cx:expr; select($id:expr, $f:ident, $t:literal, $vals:expr, $opts:expr, selected: $idx:expr $(, $($k:ident : $v:expr),* $(,)?)?) ; $($rest:tt)*) => {
        $g = $g.row($b.select_indexed($id, translate_in_app($cx, $t), $vals, $opts, $idx, |p, v| p.$f = Some(v), settings_group!(@select_opts $cx $(, $($k : $v),*)?)));
        settings_group!(@push $g, $b, $cx; $($rest)*);
    };
    (@push $g:ident, $b:expr, $cx:expr; select($id:expr, $f:ident, $t:literal, $vals:expr, $opts:expr $(, $($k:ident : $v:expr),* $(,)?)?) ; $($rest:tt)*) => {
        $g = $g.row($b.select($id, translate_in_app($cx, $t), $vals, $opts, |s| &s.$f, |p, v| p.$f = Some(v), settings_group!(@select_opts $cx $(, $($k : $v),*)?)));
        settings_group!(@push $g, $b, $cx; $($rest)*);
    };
    (@push $g:ident, $b:expr, $cx:expr; stepper($id:expr, $f:ident, $t:literal, $spec:expr $(, $($k:ident : $v:expr),* $(,)?)?) ; $($rest:tt)*) => {
        $g = $g.row($b.stepper($id, translate_in_app($cx, $t), |s| s.$f, $spec, |p, v| p.$f = Some(v), settings_group!(@row_opts $cx $(, $($k : $v),*)?)));
        settings_group!(@push $g, $b, $cx; $($rest)*);
    };
    (@seg $cx:expr; $val:expr, $key:literal) => { ($val, translate_in_app($cx, $key)) };
    (@seg $cx:expr; $val:expr => $label:expr) => { ($val, SharedString::from($label)) };
    (@row_opts $cx:expr $(, $($k:ident : $v:expr),* $(,)?)?) => {{
        #[allow(unused_mut)]
        let mut __o = RowOpts::default();
        $( $( settings_group!(@set_row __o, $cx, $k: $v); )* )?
        __o
    }};
    (@set_row $o:ident, $cx:expr, desc: $v:expr) => { $o.description = Some(translate_in_app($cx, $v)); };
    (@set_row $o:ident, $cx:expr, desc_expr: $v:expr) => { $o.description = Some(SharedString::from($v)); };
    (@set_row $o:ident, $cx:expr, debug: $v:expr) => { $o.debug_selector = Some($v); };
    (@set_row $o:ident, $cx:expr, disabled: $v:expr) => { $o.disabled = $v; };
    (@set_row $o:ident, $cx:expr, compact: $v:expr) => { $o.compact = $v; };
    (@set_row $o:ident, $cx:expr, leading: $v:expr) => { $o.leading_control = Some(IntoElement::into_any_element($v)); };
    (@set_row $o:ident, $cx:expr, leading_opt: $v:expr) => { $o.leading_control = $v; };
    (@select_opts $cx:expr $(, $($k:ident : $v:expr),* $(,)?)?) => {{
        #[allow(unused_mut)]
        let mut __o = SelectOpts::default();
        $( $( settings_group!(@set_sel __o, $cx, $k: $v); )* )?
        __o
    }};
    (@set_sel $o:ident, $cx:expr, desc: $v:expr) => { $o.row.description = Some(translate_in_app($cx, $v)); };
    (@set_sel $o:ident, $cx:expr, debug: $v:expr) => { $o.row.debug_selector = Some($v); };
    (@set_sel $o:ident, $cx:expr, disabled: $v:expr) => { $o.row.disabled = $v; };
    (@set_sel $o:ident, $cx:expr, min_width: $v:expr) => { $o.min_width = $v; };
    (@set_sel $o:ident, $cx:expr, menu_width: $v:expr) => { $o.menu_width = Some($v); };
    (@set_sel $o:ident, $cx:expr, priority: $v:expr) => { $o.priority = $v; };
    (@set_sel $o:ident, $cx:expr, on_open_change: $v:expr) => { $o.on_open_change = Some($v); };
}

/// Builds a right-aligned settings `Select::for_value` backed by parallel typed values and options.
pub(super) fn value_select<T: PartialEq + 'static>(
    id: &'static str,
    values: Vec<T>,
    options: Vec<SelectOption>,
    current: &T,
    min_width: Pixels,
    on_select: impl Fn(&T, &mut Window, &mut App) + 'static,
) -> Select {
    Select::for_value(id, values, options, current, on_select)
        .align(SelectAlign::Right)
        .min_width(min_width)
        .priority(SETTINGS_SELECT_PRIORITY)
}

/// Creates a rounded-rectangle `TextInputView` initialized with `placeholder` and `value`.
pub(super) fn rounded_text_input(
    placeholder: impl Into<SharedString>,
    value: impl AsRef<str>,
    cx: &mut App,
) -> Entity<TextInputView> {
    let placeholder = placeholder.into();
    let initial = value.as_ref().to_string();

    cx.new(|cx| {
        TextInputView::new(cx)
            .rounded_rect()
            .placeholder(placeholder)
            .value(initial)
    })
}

/// Prompts for a single file (`files = true`) or directory (`files = false`) and writes it to `input`.
pub(super) fn pick_path_into_input<V: 'static>(
    input: Option<Entity<TextInputView>>,
    files: bool,
    prompt: SharedString,
    cx: &mut Context<V>,
) {
    let Some(input) = input else {
        return;
    };

    pick_single_path(
        files,
        !files,
        prompt,
        Vec::new(),
        cx,
        move |_this, path, cx| {
            let text = path.to_string_lossy().into_owned();
            input.update(cx, |input, cx| input.set_value(text, cx));
        },
    );
}

/// Renders a 30px square selectable icon chip for profile and provider icon pickers.
pub(super) fn icon_choice_chip(
    id: impl Into<ElementId>,
    selected: bool,
    content: impl IntoElement,
    theme: &Theme,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let hover_bg = theme.bg_control_hover;

    let mut chip = center_box()
        .id(id)
        .size(px(30.0))
        .surface(
            8.0,
            if selected {
                theme.accent_border
            } else {
                theme.border_subtle
            },
            if selected {
                theme.accent_soft
            } else {
                theme.bg_control
            },
        )
        .cursor_pointer()
        .hover(move |style| style.bg(hover_bg))
        .on_click(on_click)
        .child(content);

    if selected {
        chip = chip.text_color(theme.accent);
    }

    chip.into_any_element()
}

/// Subscribes a settings panel to `Theme` and `UiLocale` updates only while `section` is active.
pub(super) fn observe_section_theme_and_locale<V: 'static>(
    overlays: &Entity<ShellOverlayState>,
    section: SettingsSection,
    cx: &mut Context<V>,
) -> [Subscription; 2] {
    let overlays_for_theme = overlays.clone();
    let overlays_for_locale = overlays.clone();

    let theme_sub = cx.observe_global::<Theme>(move |_this, cx| {
        if overlays_for_theme
            .read(cx)
            .is_settings_section_active(section)
        {
            cx.notify();
        }
    });

    let locale_sub = cx.observe_global::<UiLocale>(move |_this, cx| {
        if overlays_for_locale
            .read(cx)
            .is_settings_section_active(section)
        {
            cx.notify();
        }
    });

    [theme_sub, locale_sub]
}

/// Subscribes an always-visible view to `Theme` and `UiLocale` updates.
pub(crate) fn observe_theme_locale<V: 'static>(cx: &mut Context<V>) -> [Subscription; 2] {
    [
        cx.observe_global::<Theme>(|_this, cx| cx.notify()),
        cx.observe_global::<UiLocale>(|_this, cx| cx.notify()),
    ]
}

/// Subscribes a view with an explicit `active` flag to `Theme` and `UiLocale` changes.
pub(crate) fn observe_active_theme_locale<V: 'static>(
    cx: &mut Context<V>,
    is_active: fn(&V) -> bool,
) -> [Subscription; 2] {
    observe_active_theme_locale_with(cx, is_active, |_this, cx| cx.notify())
}

pub(crate) fn observe_active_theme_locale_with<V: 'static>(
    cx: &mut Context<V>,
    is_active: fn(&V) -> bool,
    on_locale: fn(&mut V, &mut Context<V>),
) -> [Subscription; 2] {
    let theme_sub = cx.observe_global::<Theme>(move |this, cx| {
        if is_active(this) {
            cx.notify();
        }
    });

    let locale_sub = cx.observe_global::<UiLocale>(move |this, cx| {
        if is_active(this) {
            on_locale(this, cx);
        }
    });

    [theme_sub, locale_sub]
}

/// Subscribes a settings panel to an entity's revision key (or every notification when `read_rev`
/// is `None`), firing `on_change` and `cx.notify()` only while `section` is active.
pub(super) fn observe_section_entity_revisions<
    V: 'static,
    E: 'static,
    R: Copy + PartialEq + 'static,
>(
    entity: &Entity<E>,
    overlays: &Entity<ShellOverlayState>,
    section: SettingsSection,
    read_rev: Option<fn(&E) -> R>,
    cx: &mut Context<V>,
    mut on_change: impl FnMut(&mut V, &Entity<E>, &mut Context<V>) + 'static,
) -> Subscription {
    let overlays = overlays.clone();
    let mut last_revision = read_rev.map(|read| read(entity.read(cx)));

    cx.observe(entity, move |this, entity, cx| {
        if !overlays.read(cx).is_settings_section_active(section) {
            return;
        }

        if let Some(read) = read_rev {
            let revision = read(entity.read(cx));

            if last_revision == Some(revision) {
                return;
            }

            last_revision = Some(revision);
        }

        on_change(this, &entity, cx);
        cx.notify();
    })
}

/// Subscribes a settings panel to an unversioned entity, notifying only while `section` is active.
pub(super) fn observe_section_entity<V: 'static, E: 'static>(
    entity: &Entity<E>,
    overlays: &Entity<ShellOverlayState>,
    section: SettingsSection,
    cx: &mut Context<V>,
) -> Subscription {
    observe_section_entity_revisions::<_, _, ()>(entity, overlays, section, None, cx, |_, _, _| {})
}

/// Subscribes a settings panel to active-section `settings_revision`, `Theme`, and `UiLocale` changes.
pub(super) fn observe_settings_section<V: 'static>(
    store: &Entity<AppState>,
    overlays: &Entity<ShellOverlayState>,
    section: SettingsSection,
    cx: &mut Context<V>,
    on_settings_change: impl FnMut(&mut V, &Entity<AppState>, &mut Context<V>) + 'static,
) -> Vec<Subscription> {
    observe_section_revisions(
        store,
        overlays,
        section,
        AppState::settings_revision,
        cx,
        on_settings_change,
    )
}

/// Subscribes a settings panel to an arbitrary revision tuple on `entity` plus `Theme` and
/// `UiLocale`, skipping `cx.notify()` whenever the section is inactive or revisions are unchanged.
pub(super) fn observe_section_revisions<V: 'static, E: 'static, R: Copy + PartialEq + 'static>(
    entity: &Entity<E>,
    overlays: &Entity<ShellOverlayState>,
    section: SettingsSection,
    read_rev: fn(&E) -> R,
    cx: &mut Context<V>,
    on_change: impl FnMut(&mut V, &Entity<E>, &mut Context<V>) + 'static,
) -> Vec<Subscription> {
    let entity_sub =
        observe_section_entity_revisions(entity, overlays, section, Some(read_rev), cx, on_change);
    let [theme_sub, locale_sub] = observe_section_theme_and_locale(overlays, section, cx);
    vec![entity_sub, theme_sub, locale_sub]
}

/// Reusable state holder for a validated inline text input paired with a persisted scalar value
/// (such as quiet-hour time inputs or font-size steppers).
pub(super) struct ValidatedInputSlot<T: Copy + PartialEq> {
    pub(super) input: Entity<TextInputView>,
    blur_sub: Option<Subscription>,
    pub(super) last_synced: T,
    pub(super) invalid: bool,
}

impl<T: Copy + PartialEq> ValidatedInputSlot<T> {
    pub(super) fn new(input: Entity<TextInputView>, initial: T) -> Self {
        Self {
            input,
            blur_sub: None,
            last_synced: initial,
            invalid: false,
        }
    }

    pub(super) fn ensure_blur_subscription<V: 'static>(
        &mut self,
        window: &mut Window,
        cx: &mut Context<V>,
        on_blur: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
    ) {
        if self.blur_sub.is_some() {
            return;
        }

        let focus = self.input.read(cx).focus_handle(cx);

        self.blur_sub = Some(
            cx.on_focus_out(&focus, window, move |this, _event, window, cx| {
                on_blur(this, window, cx);
            }),
        );
    }

    pub(super) fn sync_from_saved(
        &mut self,
        saved: T,
        format: impl FnOnce(T) -> String,
        cx: &mut App,
    ) {
        if self.last_synced == saved && !self.invalid {
            return;
        }

        self.last_synced = saved;
        self.invalid = false;
        let formatted = format(saved);

        self.input.update(cx, |input, cx| {
            if input.text() != formatted {
                input.set_value(formatted, cx);
            }
        });
    }

    pub(super) fn commit(
        &mut self,
        parse: impl FnOnce(&str) -> Option<T>,
        format: impl FnOnce(T) -> String,
        cx: &mut App,
    ) -> Option<T> {
        let raw = self.input.read(cx).text().trim().to_string();

        let Some(parsed) = parse(&raw) else {
            self.invalid = true;
            return None;
        };

        self.invalid = false;
        self.last_synced = parsed;
        let formatted = format(parsed);

        self.input.update(cx, |input, cx| {
            if input.text() != formatted {
                input.set_value(formatted, cx);
            }
        });

        Some(parsed)
    }

    pub(super) fn clear_invalid(&mut self) -> bool {
        let was_invalid = self.invalid;
        self.invalid = false;
        was_invalid
    }
}

/// Splits a raw search query into lowercase whitespace-separated tokens.
pub(super) fn tokenize_search_query(query: &str) -> Vec<String> {
    query
        .split_whitespace()
        .map(str::to_ascii_lowercase)
        .filter(|tok| !tok.is_empty())
        .collect()
}

/// Returns whether every lowercase search token appears in at least one pre-lowercased field.
pub(super) fn tokens_match_any(fields: &[&str], tokens: &[String]) -> bool {
    tokens
        .iter()
        .all(|tok| fields.iter().any(|field| field.contains(tok.as_str())))
}

/// Revision- and query-keyed cache of filtered row indices plus caller-defined summary payload `M`.
pub(super) struct IndexedFilterCache<K: PartialEq, M = ()> {
    key: Option<(K, String)>,
    indices: Vec<usize>,
    meta: M,
}

impl<K: PartialEq, M: Default> Default for IndexedFilterCache<K, M> {
    fn default() -> Self {
        Self {
            key: None,
            indices: Vec::new(),
            meta: M::default(),
        }
    }
}

impl<K: PartialEq, M: Default> IndexedFilterCache<K, M> {
    pub(super) fn invalidate(&mut self) {
        self.key = None;
    }

    pub(super) fn get_or_compute(
        &mut self,
        key: K,
        query: &str,
        compute: impl FnOnce(&[String]) -> (Vec<usize>, M),
    ) -> (&[usize], &M) {
        let hit = self
            .key
            .as_ref()
            .is_some_and(|(cached_key, cached_query)| *cached_key == key && cached_query == query);

        if !hit {
            let tokens = tokenize_search_query(query);
            let (indices, meta) = compute(&tokens);
            self.indices = indices;
            self.meta = meta;
            self.key = Some((key, query.to_string()));
        }

        (&self.indices, &self.meta)
    }
}

/// Spawns a watch-channel observer for a settings panel, updating state unconditionally and
/// calling `cx.notify()` only while `section` is currently active.
pub(super) fn spawn_section_watch<V, T>(
    mut rx: watch::Receiver<T>,
    overlays: Entity<ShellOverlayState>,
    section: SettingsSection,
    cx: &mut Context<V>,
    mut apply: impl FnMut(&mut V, T) -> bool + 'static,
) -> Task<()>
where
    V: 'static,
    T: Clone + Send + Sync + 'static,
{
    cx.spawn(async move |this, cx| {
        while rx.changed().await.is_ok() {
            let next = rx.borrow_and_update().clone();

            let alive = this
                .update(cx, |this, cx| {
                    if apply(this, next) && overlays.read(cx).is_settings_section_active(section) {
                        cx.notify();
                    }
                })
                .is_ok();

            if !alive {
                break;
            }
        }
    })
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

/// Patches terminal preferences through `AppState` with a single field-mutation closure.
pub(super) fn patch_terminal_prefs(
    store: &Entity<AppState>,
    cx: &mut App,
    configure: impl FnOnce(&mut TerminalPreferencesPatch),
) {
    let mut patch = TerminalPreferencesPatch::default();
    configure(&mut patch);
    store.update(cx, |store, cx| store.patch_terminal_preferences(patch, cx));
}

/// Silently refreshes a provider's discovered model catalog and updates `AppState` in place.
pub(super) fn refresh_provider_models_silently(
    store: &Entity<AppState>,
    provider_id: ProviderId,
    cx: &mut App,
) {
    let bridge = store.read(cx).runtime().clone();
    let store_ref = store.clone();
    let target_id = provider_id.clone();
    store.update(cx, |store, cx| {
        store.set_provider_models_refreshing(provider_id.clone(), true, cx);
    });

    bridge.refresh_provider_models(provider_id, cx, move |outcome, async_cx| {
        store_ref.update(async_cx, |store, cx| match outcome {
            Ok(result) => {
                let notice =
                    (result.source == ModelDiscoverySource::HarnessCliFallback).then(|| {
                        ProviderModelNotice::FallbackWarning(
                            result
                                .endpoint_error
                                .unwrap_or_else(|| "Unsupported model list endpoint".to_string()),
                        )
                    });

                store.complete_provider_models_refresh(
                    target_id.clone(),
                    Some(result.models),
                    notice,
                    cx,
                );
            }
            Err(_) => {
                store.set_provider_models_refreshing(target_id.clone(), false, cx);
            }
        });
    });
}

/// Probes a provider's local installation/auth status and optionally warms its empty model cache
/// once the probe reports `ProviderStatus::Ready`.
pub(super) fn probe_provider_and_warm_models(
    store: &Entity<AppState>,
    provider_id: ProviderId,
    warm_if_ready: bool,
    cx: &mut App,
) {
    let bridge = store.read(cx).runtime().clone();
    let store_ref = store.clone();

    bridge.probe_provider(provider_id, cx, move |snapshot, async_cx| {
        let Some(snap) = snapshot else {
            return;
        };

        let ready_id = (warm_if_ready && snap.installed && snap.status == ProviderStatus::Ready)
            .then(|| snap.provider_id.clone());
        store_ref.update(async_cx, |store, cx| {
            store.apply_provider_status(snap, cx);
        });

        let Some(ready_id) = ready_id else {
            return;
        };

        let should_refresh = store_ref.read_with(async_cx, |store, app| {
            store.runtime_ready()
                && store.provider_models(&ready_id).is_empty()
                && !store.is_provider_models_refreshing(&ready_id, app)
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
    let mut row = h_between_gap(8.0);

    if let Some(err) = error {
        row = row.child(text_el(11.5, theme.danger, err.to_string()).flex_min_w_0());
    } else {
        row = row.child(div().flex_1());
    }

    row.child(
        h_stack(8.0)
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

/// Reopens a historical chat (optionally replacing an empty source tab), dismisses active modal
/// dialogs on success, and emits an optional success or error toast.
pub(super) fn reopen_chat_and_dismiss<V: 'static>(
    store: &Entity<AppState>,
    overlays: &Entity<ShellOverlayState>,
    chat_id: &ChatId,
    replace_chat_id: Option<&ChatId>,
    success_toast_key: Option<&'static str>,
    error_title_key: &'static str,
    cx: &mut Context<V>,
) {
    let task = store.update(cx, |store, cx| match replace_chat_id {
        Some(replace_id) => {
            store.reopen_chat_from_history_replacing_empty(chat_id, Some(replace_id), cx)
        }
        None => store.reopen_chat_from_history(chat_id, cx),
    });

    let overlays = overlays.clone();

    cx.spawn(async move |_this, cx| {
        let result = task.await;

        cx.update(|cx| match result {
            Ok(_) => {
                overlays.update(cx, |overlays, cx| {
                    overlays.dismiss_dialogs(cx);

                    if let Some(toast_key) = success_toast_key {
                        let msg = translate_in_app(cx, toast_key);
                        overlays.push_toast(ToastTone::Success, msg, None, cx);
                    }
                });
            }
            Err(err) => {
                let title = translate_in_app(cx, error_title_key);
                overlays.toast_err(title, Some(SharedString::from(err.to_string())), cx);
            }
        });
    })
    .detach();
}

/// Checks whether `raw.trim()` matches `cached_lower` ASCII case-insensitively without allocating.
pub(super) fn eq_trimmed_ascii_lower(raw: &str, cached_lower: &str) -> bool {
    let trimmed = raw.trim();
    trimmed.len() == cached_lower.len()
        && trimmed
            .bytes()
            .zip(cached_lower.bytes())
            .all(|(lhs, rhs)| lhs.to_ascii_lowercase() == rhs)
}

/// Formats a byte count using integer bytes, integer KB, and one-decimal MB.
///
/// Unlike `nmd_base::format::format_byte_size` (which formats KB with one decimal place and
/// scales up to GB), settings progress bars and session badges keep whole-number KB to reduce
/// width jitter on live download rates and compact metadata rows.
pub(super) fn format_compact_byte_size(bytes: f64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;

    if !bytes.is_finite() || bytes <= 0.0 {
        return "0 B".to_string();
    }

    if bytes >= MIB {
        format!("{:.1} MB", bytes / MIB)
    } else if bytes >= KIB {
        format!("{:.0} KB", bytes / KIB)
    } else {
        format!("{bytes:.0} B")
    }
}

#[cfg(test)]
mod tests {
    use std::iter;

    use nmd_i18n::{ResolvedLocale, translate_for};

    use super::{SHARED_TOGGLE_PREFS, format_compact_byte_size};

    #[test]
    fn format_compact_byte_size_formats_bounds_and_units() {
        assert_eq!(format_compact_byte_size(0.0), "0 B");
        assert_eq!(format_compact_byte_size(-12.5), "0 B");
        assert_eq!(format_compact_byte_size(f64::NAN), "0 B");
        assert_eq!(format_compact_byte_size(f64::INFINITY), "0 B");
        assert_eq!(format_compact_byte_size(512.0), "512 B");
        assert_eq!(format_compact_byte_size(1024.0), "1 KB");
        assert_eq!(format_compact_byte_size(2560.0), "2 KB");
        assert_eq!(format_compact_byte_size(1024.0 * 1024.0), "1.0 MB");
        assert_eq!(format_compact_byte_size(1.5 * 1024.0 * 1024.0), "1.5 MB");
    }

    #[test]
    fn shared_toggle_pref_specs_resolve_in_all_locales() {
        for spec in SHARED_TOGGLE_PREFS {
            for key in iter::once(spec.title_key).chain(spec.desc_key) {
                for locale in [ResolvedLocale::En, ResolvedLocale::ZhCn] {
                    let translated = translate_for(locale, key);
                    assert!(
                        !translated.trim().is_empty() && translated.as_ref() != key,
                        "missing translation for `{key}` in {locale:?}"
                    );
                }
            }
        }
    }
}
