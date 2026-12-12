//! Application-wide localization table, GPUI `UiLocale` global, and `tr!` macro.

use std::borrow::Cow;
use std::fmt::{self, Write as _};

use gpui::{App, Global, SharedString};
use nmd_protocol::state::ResolvedLocale;
use rust_i18n::{i18n, set_locale, t};

i18n!("../../assets/locales", fallback = "en");

// Ensure rustc dep-info and sccache track locale JSON changes for the `i18n!` proc-macro.
const _LOCALE_WATCH: (&[u8], &[u8]) = (
    include_bytes!("../../../assets/locales/en.json"),
    include_bytes!("../../../assets/locales/zh-CN.json"),
);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct UiLocale(pub ResolvedLocale);

impl Default for UiLocale {
    fn default() -> Self {
        Self(ResolvedLocale::En)
    }
}

impl Global for UiLocale {}

pub const fn locale_code(locale: ResolvedLocale) -> &'static str {
    match locale {
        ResolvedLocale::En => "en",
        ResolvedLocale::ZhCn => "zh-CN",
    }
}

pub trait ActiveLocale {
    fn ui_locale(&self) -> ResolvedLocale;

    fn t(&self, key: &'static str) -> SharedString;

    fn t_args(&self, key: &'static str, args: &[(&str, &str)]) -> SharedString;
}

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

impl UiLocale {
    pub fn init(cx: &mut App, locale: ResolvedLocale) {
        Self::set(cx, locale);
    }

    pub fn set(cx: &mut App, locale: ResolvedLocale) {
        set_locale(locale_code(locale));

        cx.set_global(Self(locale));
    }
}

/// Looks up a static translation key for a specific locale via the compile-time `rust-i18n` table.
pub fn translate_for(locale: ResolvedLocale, key: &'static str) -> Cow<'static, str> {
    t!(key, locale = locale_code(locale))
}

/// Looks up a dynamic translation key for a specific locale.
pub fn translate_dynamic_for(locale: ResolvedLocale, key: &str) -> String {
    t!(key, locale = locale_code(locale)).into_owned()
}

/// Converts a `rust-i18n` `Cow<'static, str>` into a GPUI `SharedString` without copying static entries.
pub fn cow_to_shared(value: Cow<'static, str>) -> SharedString {
    match value {
        Cow::Borrowed(static_str) => SharedString::new_static(static_str),
        Cow::Owned(owned) => SharedString::from(owned),
    }
}

/// Looks up a static translation key for a specific locale as a GPUI `SharedString`.
pub fn translate_shared_for(locale: ResolvedLocale, key: &'static str) -> SharedString {
    cow_to_shared(translate_for(locale, key))
}

/// Looks up a static translation key for the current process locale as a GPUI `SharedString`.
pub fn translate_shared(key: &'static str) -> SharedString {
    cow_to_shared(t!(key))
}

/// Looks up a static translation key for a specific locale and replaces `%{name}` placeholders.
pub fn translate_shared_args_for(
    locale: ResolvedLocale,
    key: &'static str,
    args: &[(&str, &str)],
) -> SharedString {
    translate_template_args(translate_for(locale, key), args)
}

/// Looks up a static translation key for the current process locale and replaces `%{name}` placeholders.
pub fn translate_shared_args(key: &'static str, args: &[(&str, &str)]) -> SharedString {
    translate_template_args(t!(key), args)
}

/// Looks up a static translation key for the current process locale and replaces `%{name}`
/// placeholders directly from `Display` values without temporary per-argument `String`/`Vec` allocations.
pub fn translate_shared_display_args(
    key: &'static str,
    args: &[(&str, &dyn fmt::Display)],
) -> SharedString {
    translate_template_display_args(t!(key), args)
}

/// Looks up a static translation key for the active GPUI `UiLocale` and replaces `%{name}`
/// placeholders directly from `Display` values without temporary per-argument `String`/`Vec` allocations.
pub fn translate_in_app_display_args(
    cx: &App,
    key: &'static str,
    args: &[(&str, &dyn fmt::Display)],
) -> SharedString {
    translate_template_display_args(translate_for(cx.ui_locale(), key), args)
}

fn translate_template_args(template: Cow<'static, str>, args: &[(&str, &str)]) -> SharedString {
    if args.is_empty() || !template.contains("%{") {
        return cow_to_shared(template);
    }

    SharedString::from(interpolate_template(&template, args))
}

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

/// Looks up a static translation key for the active GPUI `UiLocale` as a `SharedString`.
pub fn translate_in_app(cx: &App, key: &'static str) -> SharedString {
    translate_shared_for(cx.ui_locale(), key)
}

/// Looks up a static translation key for the active GPUI `UiLocale` and replaces `%{name}` tokens.
pub fn translate_in_app_args(cx: &App, key: &'static str, args: &[(&str, &str)]) -> SharedString {
    translate_shared_args_for(cx.ui_locale(), key, args)
}

/// Translates a key from the workspace locale table into a GPUI `SharedString`.
///
/// Forms:
/// - `tr!(cx, "nav.new_chat")`
/// - `tr!(cx, "workspace.count", count = n)`
/// - `tr!("nav.new_chat")`
/// - `tr!("workspace.count", count = n)`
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
