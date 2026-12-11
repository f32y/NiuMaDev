use std::borrow::Cow;

use gpui::{AssetSource, Result, SharedString};
use nmd_protocol::provider::ProviderKind;

/// Embedded brand application icon rendered in the About panel.
pub const APP_ICON_ASSET_PATH: &str = "brand/app-icon.png";

const APP_ICON_ASSET_BYTES: &[u8] = include_bytes!("../../../assets/brand/app-icon.png");

macro_rules! define_svg_enum {
    ($enum_name:ident, $prefix:literal, $( $variant:ident => $file:literal ),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum $enum_name {
            $( $variant, )+
        }

        impl $enum_name {
            pub const ALL: &'static [Self] = &[ $( Self::$variant, )+ ];

            pub const fn path(self) -> &'static str {
                match self {
                    $( Self::$variant => concat!($prefix, $file, ".svg"), )+
                }
            }

            pub const fn bytes(self) -> &'static [u8] {
                match self {
                    $( Self::$variant => include_bytes!(concat!("../../../assets/", $prefix, $file, ".svg")), )+
                }
            }
        }
    };
}

define_svg_enum!(
    IconName,
    "icons/lucide/",
    Archive => "archive",
    ArrowDown => "arrow-down",
    ArrowLeft => "arrow-left",
    ArrowRight => "arrow-right",
    ArrowUp => "arrow-up",
    ArrowUpLeft => "arrow-up-left",
    AtSign => "at-sign",
    Bell => "bell",
    Bot => "bot",
    Box => "box",
    Briefcase => "briefcase",
    Check => "check",
    ChevronDown => "chevron-down",
    ChevronLeft => "chevron-left",
    ChevronRight => "chevron-right",
    ChevronUp => "chevron-up",
    CircleAlert => "circle-alert",
    CircleCheck => "circle-check",
    Clock => "clock",
    Code2 => "code-2",
    Command => "command",
    Copy => "copy",
    Cpu => "cpu",
    Download => "download",
    EllipsisVertical => "ellipsis-vertical",
    ExternalLink => "external-link",
    Eye => "eye",
    EyeOff => "eye-off",
    FileCode => "file-code",
    FileText => "file-text",
    Folder => "folder",
    FolderClock => "folder-clock",
    FolderOpen => "folder-open",
    FolderOpenClock => "folder-open-clock",
    GitBranch => "git-branch",
    GitFork => "git-fork",
    Globe => "globe",
    History => "history",
    Image => "image",
    Info => "info",
    KeyRound => "key-round",
    Keyboard => "keyboard",
    Layers => "layers",
    LiveHelp => "live-help",
    LoaderCircle => "loader-circle",
    Lock => "lock",
    Mail => "mail",
    Minus => "minus",
    Monitor => "monitor",
    Moon => "moon",
    Palette => "palette",
    PanelBottom => "panel-bottom",
    PanelLeft => "panel-left",
    PanelRight => "panel-right",
    Paperclip => "paperclip",
    Pencil => "pencil",
    Play => "play",
    Plus => "plus",
    Quote => "quote",
    RefreshCw => "refresh-cw",
    RotateCcw => "rotate-ccw",
    Search => "search",
    Settings => "settings",
    Shield => "shield",
    SlidersHorizontal => "sliders-horizontal",
    Sparkles => "sparkles",
    Square => "square",
    SquareTerminal => "square-terminal",
    Star => "star",
    Sun => "sun",
    Terminal => "terminal",
    Trash => "trash-2",
    TriangleAlert => "triangle-alert",
    Upload => "upload",
    Wrench => "wrench",
    X => "x",
);

define_svg_enum!(
    ProviderLogo,
    "icons/providers/",
    Amp => "amp",
    Antigravity => "antigravity",
    ClaudeCode => "claudecode",
    Cline => "cline",
    Codex => "codex",
    Cursor => "cursor",
    DeepSeek => "deepseek",
    GeminiCli => "geminicli",
    GitHubCopilot => "githubcopilot",
    Goose => "goose",
    Kiro => "kiro",
    OpenCode => "opencode",
    RooCode => "roocode",
    Windsurf => "windsurf",
);

impl ProviderLogo {
    pub fn resolve(kind: Option<ProviderKind>, hint: Option<&str>) -> Option<Self> {
        if let Some(kind) = kind {
            match kind {
                ProviderKind::Antigravity => return Some(Self::Antigravity),
                ProviderKind::Claude => return Some(Self::ClaudeCode),
                ProviderKind::Codex => return Some(Self::Codex),
                ProviderKind::Dsh => return Some(Self::DeepSeek),
                ProviderKind::Acp => {}
            }
        }

        let lower = hint?.trim().to_ascii_lowercase();

        if lower.contains("antigravity") || lower == "agy" {
            Some(Self::Antigravity)
        } else if lower.contains("claude") {
            Some(Self::ClaudeCode)
        } else if lower.contains("codex") || lower.contains("openai") {
            Some(Self::Codex)
        } else if lower.contains("deepseek") || lower == "dsh" {
            Some(Self::DeepSeek)
        } else if lower.contains("gemini") {
            Some(Self::GeminiCli)
        } else if lower.contains("opencode") {
            Some(Self::OpenCode)
        } else if lower.contains("cursor") {
            Some(Self::Cursor)
        } else if lower.contains("copilot") {
            Some(Self::GitHubCopilot)
        } else if lower.contains("kiro") {
            Some(Self::Kiro)
        } else if lower.contains("goose") {
            Some(Self::Goose)
        } else if lower == "amp" || lower.contains("amp-") {
            Some(Self::Amp)
        } else if lower.contains("cline") {
            Some(Self::Cline)
        } else if lower.contains("roo") {
            Some(Self::RooCode)
        } else if lower.contains("windsurf") {
            Some(Self::Windsurf)
        } else {
            None
        }
    }
}

/// Embedded SVG icon asset source registered on the GPUI application instance.
pub struct UiAssets;

impl AssetSource for UiAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if path == APP_ICON_ASSET_PATH {
            return Ok(Some(Cow::Borrowed(APP_ICON_ASSET_BYTES)));
        }

        for icon in IconName::ALL {
            if icon.path() == path {
                return Ok(Some(Cow::Borrowed(icon.bytes())));
            }
        }

        for logo in ProviderLogo::ALL {
            if logo.path() == path {
                return Ok(Some(Cow::Borrowed(logo.bytes())));
            }
        }

        Ok(None)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut results = Vec::new();

        if APP_ICON_ASSET_PATH.starts_with(path) {
            results.push(SharedString::from(APP_ICON_ASSET_PATH));
        }

        for icon in IconName::ALL {
            if icon.path().starts_with(path) {
                results.push(SharedString::from(icon.path()));
            }
        }

        for logo in ProviderLogo::ALL {
            if logo.path().starts_with(path) {
                results.push(SharedString::from(logo.path()));
            }
        }

        Ok(results)
    }
}
