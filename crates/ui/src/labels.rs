//! Localized built-in labels injected into pure design-system controls (`TextInput`, `TextArea`,
//! `FontSelect`). Defaults to English so `nmd_ui` has zero application i18n dependency.

use std::sync::LazyLock;

use gpui::{App, Global, SharedString};

static DEFAULT_UI_LABELS: LazyLock<UiLabels> = LazyLock::new(UiLabels::default);

/// GPUI global supplying user-facing strings for built-in design-system controls.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiLabels {
    pub menu_cut: SharedString,
    pub menu_copy: SharedString,
    pub menu_paste: SharedString,
    pub menu_select_all: SharedString,
    pub font_search_placeholder: SharedString,
    pub font_system_default: SharedString,

    /// Template containing `%{name}` placeholder, e.g. `"Default (%{name})"`.
    pub font_default_with_name: SharedString,

    pub font_refresh: SharedString,
    pub font_no_results: SharedString,
    pub font_loading: SharedString,
    pub font_not_installed: SharedString,
    pub font_group_recommended: SharedString,

    /// Template containing `%{count}` placeholder, e.g. `"System Fonts (%{count})"`.
    pub font_group_all: SharedString,
}

impl Default for UiLabels {
    fn default() -> Self {
        Self {
            menu_cut: SharedString::new_static("Cut"),
            menu_copy: SharedString::new_static("Copy"),
            menu_paste: SharedString::new_static("Paste"),
            menu_select_all: SharedString::new_static("Select All"),
            font_search_placeholder: SharedString::new_static("Search fonts..."),
            font_system_default: SharedString::new_static("System Default"),
            font_default_with_name: SharedString::new_static("Default (%{name})"),
            font_refresh: SharedString::new_static("Refresh installed fonts"),
            font_no_results: SharedString::new_static("No matching fonts found"),
            font_loading: SharedString::new_static("Loading system fonts..."),
            font_not_installed: SharedString::new_static("Not installed"),
            font_group_recommended: SharedString::new_static("Recommended"),
            font_group_all: SharedString::new_static("System Fonts (%{count})"),
        }
    }
}

impl Global for UiLabels {}

impl UiLabels {
    pub fn init(cx: &mut App) {
        cx.set_global(Self::default());
    }

    pub fn set(cx: &mut App, labels: Self) {
        cx.set_global(labels);
    }

    pub fn format_font_default_with_name(&self, name: &str) -> SharedString {
        SharedString::from(self.font_default_with_name.replace("%{name}", name))
    }

    pub fn format_font_group_all(&self, count: usize) -> SharedString {
        SharedString::from(self.font_group_all.replace("%{count}", &count.to_string()))
    }
}

pub trait ActiveUiLabels {
    fn ui_labels(&self) -> &UiLabels;
}

impl ActiveUiLabels for App {
    fn ui_labels(&self) -> &UiLabels {
        self.try_global::<UiLabels>().unwrap_or(&DEFAULT_UI_LABELS)
    }
}
