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

            pub fn bytes_for_path(path: &str) -> Option<&'static [u8]> {
                match path {
                    $( concat!($prefix, $file, ".svg") => Some(Self::$variant.bytes()), )+
                    _ => None,
                }
            }
        }
    };
}

define_svg_enum!(
    IconName,
    "icons/lucide/",
    Activity => "activity",
    Archive => "archive",
    ArrowDown => "arrow-down",
    ArrowLeft => "arrow-left",
    ArrowRight => "arrow-right",
    ArrowUp => "arrow-up",
    ArrowUpLeft => "arrow-up-left",
    AtSign => "at-sign",
    BarChart3 => "bar-chart-3",
    Bell => "bell",
    Bot => "bot",
    Box => "box",
    CalendarDays => "calendar-days",
    Check => "check",
    ChevronDown => "chevron-down",
    ChevronLeft => "chevron-left",
    ChevronRight => "chevron-right",
    ChevronUp => "chevron-up",
    CircleAlert => "circle-alert",
    CircleCheck => "circle-check",
    Clock => "clock",
    Code2 => "code-2",
    Coins => "coins",
    Command => "command",
    Copy => "copy",
    Cpu => "cpu",
    DatabaseZap => "database-zap",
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
    Gauge => "gauge",
    GitBranch => "git-branch",
    GitFork => "git-fork",
    Globe => "globe",
    History => "history",
    Image => "image",
    Info => "info",
    Kanban => "kanban",
    KeyRound => "key-round",
    Keyboard => "keyboard",
    Layers => "layers",
    LiveHelp => "live-help",
    LoaderCircle => "loader-circle",
    Lock => "lock",
    Mail => "mail",
    Maximize2 => "maximize-2",
    Minimize2 => "minimize-2",
    Minus => "minus",
    Monitor => "monitor",
    Moon => "moon",
    Palette => "palette",
    PanelBottom => "panel-bottom",
    PanelLeft => "panel-left",
    PanelRight => "panel-right",
    Paperclip => "paperclip",
    Pencil => "pencil",
    Pin => "pin",
    PinOff => "pin-off",
    Play => "play",
    Plus => "plus",
    PowerOff => "power-off",
    Quote => "quote",
    Radio => "radio",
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
    UserX => "user-x",
    WrapText => "wrap-text",
    Wrench => "wrench",
    X => "x",
);

/// Embedded geometric SVG primitives used by GPU-animated indicators (`TimedTransformation`).
pub(crate) const PRIMITIVE_DOT_CIRCLE_SVG: &str = "primitives/dot-circle.svg";

pub(crate) const PRIMITIVE_TERMINAL_CHEVRON_SVG: &str = "primitives/terminal-chevron.svg";
pub(crate) const PRIMITIVE_TERMINAL_CARET_SVG: &str = "primitives/terminal-caret.svg";

const PRIMITIVE_SVG_ASSETS: &[(&str, &[u8])] = &[
    (
        PRIMITIVE_DOT_CIRCLE_SVG,
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><circle cx="8" cy="8" r="8" fill="currentColor"/></svg>"#,
    ),
    (
        PRIMITIVE_TERMINAL_CHEVRON_SVG,
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round"><path d="M3.7 5.2L6.7 8L3.7 10.8"/></svg>"#,
    ),
    (
        PRIMITIVE_TERMINAL_CARET_SVG,
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round"><path d="M8.3 10.8H12.3"/></svg>"#,
    ),
];

/// Embedded Lucide SVG icon asset source registered on the GPUI application instance.
pub struct UiAssets;

impl AssetSource for UiAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        for &(prim_path, bytes) in PRIMITIVE_SVG_ASSETS {
            if prim_path == path {
                return Ok(Some(Cow::Borrowed(bytes)));
            }
        }

        if let Some(bytes) = IconName::bytes_for_path(path) {
            return Ok(Some(Cow::Borrowed(bytes)));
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
