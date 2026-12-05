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
    pub workspaces: &'static str,
    pub add_workspace: &'static str,
    pub rename: &'static str,
    pub fork_chat: &'static str,
    pub hibernate: &'static str,
    pub resume_chat: &'static str,
    pub delete: &'static str,
    pub cancel: &'static str,
    pub confirm: &'static str,
    pub back: &'static str,
    pub forward: &'static str,
    pub welcome_title: &'static str,
    pub welcome_subtitle: &'static str,
    pub hibernated_title: &'static str,
    pub hibernated_subtitle: &'static str,
    pub no_chats_yet: &'static str,
    pub no_workspaces_yet: &'static str,
    pub provider_label: &'static str,
    pub workspace_path_placeholder: &'static str,
    pub workspace_name_placeholder: &'static str,
    pub delete_chat_title: &'static str,
    pub delete_chat_message: &'static str,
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
    workspaces: "Workspaces",
    add_workspace: "Add Workspace",
    rename: "Rename",
    fork_chat: "Fork Chat",
    hibernate: "Hibernate",
    resume_chat: "Resume Chat",
    delete: "Delete",
    cancel: "Cancel",
    confirm: "Confirm",
    back: "Back",
    forward: "Forward",
    welcome_title: "Start a conversation",
    welcome_subtitle: "Pick a workspace and provider to open a new session.",
    hibernated_title: "Session hibernated",
    hibernated_subtitle: "This conversation is resting to save memory. Resume to reconnect the agent.",
    no_chats_yet: "No conversations yet",
    no_workspaces_yet: "Add a workspace folder to start chatting.",
    provider_label: "Provider",
    workspace_path_placeholder: "/path/to/project",
    workspace_name_placeholder: "Project name (optional)",
    delete_chat_title: "Delete conversation?",
    delete_chat_message: "This removes the conversation and its saved transcript from SQLite.",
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
    workspaces: "工作区",
    add_workspace: "添加工作区",
    rename: "重命名",
    fork_chat: "创建分支",
    hibernate: "休眠释放内存",
    resume_chat: "恢复对话",
    delete: "删除",
    cancel: "取消",
    confirm: "确认",
    back: "后退",
    forward: "前进",
    welcome_title: "开始一段新对话",
    welcome_subtitle: "选择一个工作区与 AI 提供方即可开启会话。",
    hibernated_title: "会话已休眠",
    hibernated_subtitle: "该对话当前已释放后台进程以节省内存，点击恢复可重新连接。",
    no_chats_yet: "暂无对话",
    no_workspaces_yet: "添加一个本地项目目录即可开始对话。",
    provider_label: "提供方",
    workspace_path_placeholder: "/path/to/project",
    workspace_name_placeholder: "工作区名称（可选）",
    delete_chat_title: "删除此对话？",
    delete_chat_message: "此操作会从本地 SQLite 中永久删除该对话及历史记录。",
};

impl UiStrings {
    pub const fn for_locale(locale: ResolvedLocale) -> &'static Self {
        match locale {
            ResolvedLocale::En => &EN_STRINGS,
            ResolvedLocale::ZhCn => &ZH_CN_STRINGS,
        }
    }
}
