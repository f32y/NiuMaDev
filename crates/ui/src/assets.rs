use std::borrow::Cow;

use gpui::{AssetSource, Result, SharedString};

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

/// Embedded Lucide SVG icon asset source registered on the GPUI application instance.
pub struct UiAssets;

impl AssetSource for UiAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        for icon in IconName::ALL {
            if icon.path() == path {
                return Ok(Some(Cow::Borrowed(icon.bytes())));
            }
        }

        Ok(None)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut results = Vec::new();

        for icon in IconName::ALL {
            if icon.path().starts_with(path) {
                results.push(SharedString::from(icon.path()));
            }
        }

        Ok(results)
    }
}
