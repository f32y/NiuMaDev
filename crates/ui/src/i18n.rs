use gpui::{App, Global};
use nmt_protocol::state::ResolvedLocale;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct UiLocale(pub ResolvedLocale);

impl Default for UiLocale {
    fn default() -> Self {
        Self(ResolvedLocale::En)
    }
}

impl Global for UiLocale {}

pub trait ActiveLocale {
    fn ui_locale(&self) -> ResolvedLocale;

    fn strings(&self) -> &'static UiStrings;
}

impl ActiveLocale for App {
    fn ui_locale(&self) -> ResolvedLocale {
        self.try_global::<UiLocale>()
            .map_or(ResolvedLocale::En, |locale| locale.0)
    }

    fn strings(&self) -> &'static UiStrings {
        UiStrings::for_locale(self.ui_locale())
    }
}

impl UiLocale {
    pub fn init(cx: &mut App, locale: ResolvedLocale) {
        cx.set_global(Self(locale));
    }

    pub fn set(cx: &mut App, locale: ResolvedLocale) {
        cx.set_global(Self(locale));
    }
}

/// Static zero-allocation string table for core desktop chrome and UI controls.
pub struct UiStrings {
    pub new_chat: &'static str,
    pub settings: &'static str,
    pub appearance: &'static str,
    pub general: &'static str,
    pub gallery: &'static str,
    pub baseline: &'static str,
    pub theme: &'static str,
    pub contrast: &'static str,
    pub contrast_default: &'static str,
    pub contrast_strong: &'static str,
    pub language: &'static str,
    pub light_mode: &'static str,
    pub dark_mode: &'static str,
    pub system_mode: &'static str,
    pub send_message: &'static str,
    pub queued_messages: &'static str,
    pub queue_option: &'static str,
    pub steer_option: &'static str,
    pub refresh_rss: &'static str,
    pub reclaim_memory: &'static str,
}

const EN_STRINGS: UiStrings = UiStrings {
    new_chat: "New Chat",
    settings: "Settings",
    appearance: "Appearance",
    general: "General",
    gallery: "UI Gallery",
    baseline: "Baseline",
    theme: "Theme",
    contrast: "Contrast",
    contrast_default: "Default",
    contrast_strong: "Strong",
    language: "Language",
    light_mode: "Light",
    dark_mode: "Dark",
    system_mode: "System",
    send_message: "Send message",
    queued_messages: "Queued messages",
    queue_option: "Queue",
    steer_option: "Send Immediately",
    refresh_rss: "Refresh RSS",
    reclaim_memory: "Reclaim Memory",
};

const ZH_CN_STRINGS: UiStrings = UiStrings {
    new_chat: "新建对话",
    settings: "设置",
    appearance: "外观",
    general: "通用",
    gallery: "组件画廊",
    baseline: "性能基线",
    theme: "主题",
    contrast: "对比度",
    contrast_default: "默认",
    contrast_strong: "增强",
    language: "语言",
    light_mode: "浅色",
    dark_mode: "深色",
    system_mode: "跟随系统",
    send_message: "发送快捷键",
    queued_messages: "忙碌时提交行为",
    queue_option: "排队发送",
    steer_option: "立即插队",
    refresh_rss: "刷新内存",
    reclaim_memory: "回收内存",
};

impl UiStrings {
    pub const fn for_locale(locale: ResolvedLocale) -> &'static Self {
        match locale {
            ResolvedLocale::En => &EN_STRINGS,
            ResolvedLocale::ZhCn => &ZH_CN_STRINGS,
        }
    }
}
