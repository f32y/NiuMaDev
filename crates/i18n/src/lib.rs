//! Application-wide localization table, optional GPUI `UiLocale` global (`gpui` feature), and
//! `tr!` macro.

use std::borrow::Cow;
use std::env::consts::OS;
#[cfg(feature = "gpui")]
use std::fmt::{self, Write as _};

#[cfg(feature = "gpui")]
use gpui::{App, Global, SharedString};
use rust_i18n::{i18n, set_locale, t};

i18n!("../../assets/locales", fallback = "en");

// Ensure rustc dep-info and sccache track locale JSON changes for the `i18n!` proc-macro.
const _LOCALE_WATCH: (&[u8], &[u8]) = (
    include_bytes!("../../../assets/locales/en.json"),
    include_bytes!("../../../assets/locales/zh-CN.json"),
);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ResolvedLocale {
    En,
    ZhCn,
}

pub const fn locale_code(locale: ResolvedLocale) -> &'static str {
    match locale {
        ResolvedLocale::En => "en",
        ResolvedLocale::ZhCn => "zh-CN",
    }
}

/// Updates the process-wide `rust-i18n` locale.
pub fn set_process_locale(locale: ResolvedLocale) {
    set_locale(locale_code(locale));
}

/// Looks up a static translation key for a specific locale via the compile-time `rust-i18n` table.
pub fn translate_for(locale: ResolvedLocale, key: &'static str) -> Cow<'static, str> {
    t!(key, locale = locale_code(locale))
}

/// Looks up a static translation key for a specific locale and replaces `%{name}` placeholders.
pub fn translate_args_for(
    locale: ResolvedLocale,
    key: &'static str,
    args: &[(&str, &str)],
) -> Cow<'static, str> {
    let template = translate_for(locale, key);

    if args.is_empty() || !template.contains("%{") {
        return template;
    }

    Cow::Owned(interpolate_template(&template, args))
}

/// Looks up a dynamic translation key for a specific locale.
pub fn translate_dynamic_for(locale: ResolvedLocale, key: &str) -> String {
    t!(key, locale = locale_code(locale)).into_owned()
}

/// Returns the locale key for revealing a file in the current OS's file manager.
pub const fn reveal_file_key() -> &'static str {
    reveal_file_key_for_os(OS)
}

/// Returns the locale key for revealing a file in the given `std::env::consts::OS` file manager.
pub const fn reveal_file_key_for_os(os: &str) -> &'static str {
    match os.as_bytes() {
        b"macos" => "common.reveal_file_macos",
        b"windows" => "common.reveal_file_windows",
        _ => "common.reveal_file_linux",
    }
}

/// Returns the locale key for opening a directory in the current OS's file manager.
pub const fn open_in_file_manager_key() -> &'static str {
    open_in_file_manager_key_for_os(OS)
}

/// Returns the locale key for opening a directory in the given `std::env::consts::OS` file manager.
pub const fn open_in_file_manager_key_for_os(os: &str) -> &'static str {
    match os.as_bytes() {
        b"macos" => "common.open_in_file_manager_macos",
        b"windows" => "common.open_in_file_manager_windows",
        _ => "common.open_in_file_manager_linux",
    }
}

fn interpolate_template(template: &str, args: &[(&str, &str)]) -> String {
    let mut output = String::with_capacity(template.len() + 16);
    let mut rest = template;

    while let Some(open) = rest.find("%{") {
        output.push_str(&rest[..open]);

        let after_open = &rest[open + 2..];

        if let Some(close) = after_open.find('}') {
            let name = &after_open[..close];

            if let Some((_, value)) = args.iter().find(|(arg_name, _)| *arg_name == name) {
                output.push_str(value);
            } else {
                output.push_str("%{");
                output.push_str(name);
                output.push('}');
            }

            rest = &after_open[close + 1..];
        } else {
            output.push_str("%{");

            rest = after_open;
        }
    }

    output.push_str(rest);

    output
}

#[cfg(feature = "gpui")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct UiLocale(pub ResolvedLocale);

#[cfg(feature = "gpui")]
impl Default for UiLocale {
    fn default() -> Self {
        Self(ResolvedLocale::En)
    }
}

#[cfg(feature = "gpui")]
impl Global for UiLocale {}

#[cfg(feature = "gpui")]
pub trait ActiveLocale {
    fn ui_locale(&self) -> ResolvedLocale;

    fn t(&self, key: &'static str) -> SharedString;

    fn t_args(&self, key: &'static str, args: &[(&str, &str)]) -> SharedString;
}

#[cfg(feature = "gpui")]
impl ActiveLocale for App {
    fn ui_locale(&self) -> ResolvedLocale {
        self.try_global::<UiLocale>()
            .map_or(ResolvedLocale::En, |locale| locale.0)
    }

    fn t(&self, key: &'static str) -> SharedString {
        translate_shared_for(self.ui_locale(), key)
    }

    fn t_args(&self, key: &'static str, args: &[(&str, &str)]) -> SharedString {
        translate_shared_args_for(self.ui_locale(), key, args)
    }
}

#[cfg(feature = "gpui")]
impl UiLocale {
    pub fn init(cx: &mut App, locale: ResolvedLocale) {
        Self::set(cx, locale);
    }

    pub fn set(cx: &mut App, locale: ResolvedLocale) {
        set_process_locale(locale);

        cx.set_global(Self(locale));
    }
}

/// Converts a `rust-i18n` `Cow<'static, str>` into a GPUI `SharedString` without copying static entries.
#[cfg(feature = "gpui")]
pub fn cow_to_shared(value: Cow<'static, str>) -> SharedString {
    match value {
        Cow::Borrowed(static_str) => SharedString::new_static(static_str),
        Cow::Owned(owned) => SharedString::from(owned),
    }
}

/// Looks up a static translation key for a specific locale as a GPUI `SharedString`.
#[cfg(feature = "gpui")]
fn translate_shared_for(locale: ResolvedLocale, key: &'static str) -> SharedString {
    cow_to_shared(translate_for(locale, key))
}

/// Looks up a static translation key for the current process locale as a GPUI `SharedString`.
#[cfg(feature = "gpui")]
pub fn translate_shared(key: &'static str) -> SharedString {
    cow_to_shared(t!(key))
}

/// Looks up a static translation key for a specific locale and replaces `%{name}` placeholders.
#[cfg(feature = "gpui")]
pub fn translate_shared_args_for(
    locale: ResolvedLocale,
    key: &'static str,
    args: &[(&str, &str)],
) -> SharedString {
    cow_to_shared(translate_args_for(locale, key, args))
}

/// Looks up a static translation key for the current process locale and replaces `%{name}`
/// placeholders directly from `Display` values without temporary per-argument `String`/`Vec` allocations.
#[cfg(feature = "gpui")]
pub fn translate_shared_display_args(
    key: &'static str,
    args: &[(&str, &dyn fmt::Display)],
) -> SharedString {
    translate_template_display_args(t!(key), args)
}

/// Looks up a static translation key for the active GPUI `UiLocale` and replaces `%{name}`
/// placeholders directly from `Display` values without temporary per-argument `String`/`Vec` allocations.
#[cfg(feature = "gpui")]
pub fn translate_in_app_display_args(
    cx: &App,
    key: &'static str,
    args: &[(&str, &dyn fmt::Display)],
) -> SharedString {
    translate_template_display_args(translate_for(cx.ui_locale(), key), args)
}

#[cfg(feature = "gpui")]
fn translate_template_display_args(
    template: Cow<'static, str>,
    args: &[(&str, &dyn fmt::Display)],
) -> SharedString {
    if args.is_empty() || !template.contains("%{") {
        return cow_to_shared(template);
    }

    let mut output = String::with_capacity(template.len() + 16);
    let mut rest = template.as_ref();

    while let Some(open) = rest.find("%{") {
        output.push_str(&rest[..open]);

        let after_open = &rest[open + 2..];

        if let Some(close) = after_open.find('}') {
            let name = &after_open[..close];

            if let Some((_, value)) = args.iter().find(|(arg_name, _)| *arg_name == name) {
                let _ = write!(&mut output, "{value}");
            } else {
                output.push_str("%{");
                output.push_str(name);
                output.push('}');
            }

            rest = &after_open[close + 1..];
        } else {
            output.push_str("%{");

            rest = after_open;
        }
    }

    output.push_str(rest);

    SharedString::from(output)
}

/// Looks up a static translation key for the active GPUI `UiLocale` as a `SharedString`.
#[cfg(feature = "gpui")]
pub fn translate_in_app(cx: &App, key: &'static str) -> SharedString {
    translate_shared_for(cx.ui_locale(), key)
}

/// Returns the OS-appropriate localized label for revealing a file in the system file manager.
#[cfg(feature = "gpui")]
pub fn reveal_file_label(cx: &App) -> SharedString {
    translate_in_app(cx, reveal_file_key())
}

/// Returns the OS-appropriate localized label for opening a directory in the system file manager.
#[cfg(feature = "gpui")]
pub fn open_in_file_manager_label(cx: &App) -> SharedString {
    translate_in_app(cx, open_in_file_manager_key())
}

/// Translates a key from the workspace locale table into a GPUI `SharedString`.
///
/// Forms:
/// - `tr!(cx, "nav.new_chat")`
/// - `tr!(cx, "workspace.count", count = n)`
/// - `tr!("nav.new_chat")`
/// - `tr!("workspace.count", count = n)`
#[cfg(feature = "gpui")]
#[macro_export]
macro_rules! tr {
    ($key:literal) => {
        $crate::translate_shared($key)
    };
    ($key:literal, $( $name:ident = $value:expr ),+ $(,)?) => {{
        let args: &[(&str, &dyn ::std::fmt::Display)] = &[
            $( (stringify!($name), &($value)), )+
        ];

        $crate::translate_shared_display_args($key, args)
    }};
    ($cx:expr, $key:literal) => {
        $crate::translate_in_app($cx, $key)
    };
    ($cx:expr, $key:literal, $( $name:ident = $value:expr ),+ $(,)?) => {{
        let args: &[(&str, &dyn ::std::fmt::Display)] = &[
            $( (stringify!($name), &($value)), )+
        ];

        $crate::translate_in_app_display_args($cx, $key, args)
    }};
}
