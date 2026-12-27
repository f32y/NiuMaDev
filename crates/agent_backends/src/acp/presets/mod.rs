//! Built-in ACP CLI presets and plugin lookup table.

pub(crate) mod cognition;
pub(crate) mod cursor;
pub(crate) mod gemini_cli;
pub(crate) mod opencode;

use nmd_agent_core::harness::{HarnessTemplate, HarnessTemplateGroup};
use nmd_protocol::provider::HarnessType;

use self::cursor::CursorPresetPlugin;
use self::gemini_cli::GeminiCliPresetPlugin;
use self::opencode::OpenCodePresetPlugin;
use crate::acp::preset::{AcpPresetPlugin, StaticAcpPreset};

static GEMINI_CLI_PRESET: GeminiCliPresetPlugin = GeminiCliPresetPlugin;
static OPENCODE_PRESET: OpenCodePresetPlugin = OpenCodePresetPlugin;
static CURSOR_PRESET: CursorPresetPlugin = CursorPresetPlugin;

static GITHUB_COPILOT_PRESET: StaticAcpPreset = StaticAcpPreset {
    id: "github-copilot",
    label: "GitHub Copilot",
    icon: "github-copilot",
    default_command: "copilot",
    default_args: &["--acp"],
};

static KIRO_PRESET: StaticAcpPreset = StaticAcpPreset {
    id: "kiro",
    label: "Kiro",
    icon: "kiro",
    default_command: "kiro-cli",
    default_args: &["acp"],
};

static GOOSE_PRESET: StaticAcpPreset = StaticAcpPreset {
    id: "goose",
    label: "Goose",
    icon: "goose",
    default_command: "goose",
    default_args: &["acp"],
};

static AMP_PRESET: StaticAcpPreset = StaticAcpPreset {
    id: "amp",
    label: "Amp",
    icon: "amp",
    default_command: "amp",
    default_args: &["acp"],
};

static CLINE_PRESET: StaticAcpPreset = StaticAcpPreset {
    id: "cline",
    label: "Cline",
    icon: "cline",
    default_command: "cline",
    default_args: &["acp"],
};

static ROO_CODE_PRESET: StaticAcpPreset = StaticAcpPreset {
    id: "roo-code",
    label: "Roo Code",
    icon: "roo-code",
    default_command: "roo",
    default_args: &["acp"],
};

static WINDSURF_PRESET: StaticAcpPreset = StaticAcpPreset {
    id: "windsurf",
    label: "Windsurf",
    icon: "windsurf",
    default_command: "windsurf",
    default_args: &["acp"],
};

static CUSTOM_PRESET: StaticAcpPreset = StaticAcpPreset {
    id: "custom",
    label: "Custom",
    icon: "acp",
    default_command: "",
    default_args: &[],
};

pub(crate) static ALL_ACP_PRESETS: &[&dyn AcpPresetPlugin] = &[
    &GEMINI_CLI_PRESET,
    &OPENCODE_PRESET,
    &CURSOR_PRESET,
    &GITHUB_COPILOT_PRESET,
    &KIRO_PRESET,
    &GOOSE_PRESET,
    &AMP_PRESET,
    &CLINE_PRESET,
    &ROO_CODE_PRESET,
    &WINDSURF_PRESET,
    &CUSTOM_PRESET,
];

pub(crate) const ACP_TEMPLATES: &[HarnessTemplate] = &[
    HarnessTemplate {
        ty: HarnessType::Acp,
        preset_id: Some("gemini-cli"),
        group: HarnessTemplateGroup::AcpPreset,
        label: "Gemini CLI",
        icon: "gemini-cli",
        default_command: "gemini",
        default_args: &["--acp"],
    },
    HarnessTemplate {
        ty: HarnessType::Acp,
        preset_id: Some("opencode"),
        group: HarnessTemplateGroup::AcpPreset,
        label: "OpenCode",
        icon: "opencode",
        default_command: "opencode",
        default_args: &["acp"],
    },
    HarnessTemplate {
        ty: HarnessType::Acp,
        preset_id: Some("cursor"),
        group: HarnessTemplateGroup::AcpPreset,
        label: "Cursor",
        icon: "cursor",
        default_command: "cursor-agent",
        default_args: &["acp"],
    },
    HarnessTemplate {
        ty: HarnessType::Acp,
        preset_id: Some("github-copilot"),
        group: HarnessTemplateGroup::AcpPreset,
        label: "GitHub Copilot",
        icon: "github-copilot",
        default_command: "copilot",
        default_args: &["--acp"],
    },
    HarnessTemplate {
        ty: HarnessType::Acp,
        preset_id: Some("kiro"),
        group: HarnessTemplateGroup::AcpPreset,
        label: "Kiro",
        icon: "kiro",
        default_command: "kiro-cli",
        default_args: &["acp"],
    },
    HarnessTemplate {
        ty: HarnessType::Acp,
        preset_id: Some("goose"),
        group: HarnessTemplateGroup::AcpPreset,
        label: "Goose",
        icon: "goose",
        default_command: "goose",
        default_args: &["acp"],
    },
    HarnessTemplate {
        ty: HarnessType::Acp,
        preset_id: Some("amp"),
        group: HarnessTemplateGroup::AcpPreset,
        label: "Amp",
        icon: "amp",
        default_command: "amp",
        default_args: &["acp"],
    },
    HarnessTemplate {
        ty: HarnessType::Acp,
        preset_id: Some("cline"),
        group: HarnessTemplateGroup::AcpPreset,
        label: "Cline",
        icon: "cline",
        default_command: "cline",
        default_args: &["acp"],
    },
    HarnessTemplate {
        ty: HarnessType::Acp,
        preset_id: Some("roo-code"),
        group: HarnessTemplateGroup::AcpPreset,
        label: "Roo Code",
        icon: "roo-code",
        default_command: "roo",
        default_args: &["acp"],
    },
    HarnessTemplate {
        ty: HarnessType::Acp,
        preset_id: Some("windsurf"),
        group: HarnessTemplateGroup::AcpPreset,
        label: "Windsurf",
        icon: "windsurf",
        default_command: "windsurf",
        default_args: &["acp"],
    },
    HarnessTemplate {
        ty: HarnessType::Acp,
        preset_id: Some("custom"),
        group: HarnessTemplateGroup::AcpPreset,
        label: "Custom",
        icon: "acp",
        default_command: "",
        default_args: &[],
    },
];

pub(crate) fn find_acp_preset(id: &str) -> Option<&'static dyn AcpPresetPlugin> {
    ALL_ACP_PRESETS
        .iter()
        .copied()
        .find(|preset| preset.preset_id() == id)
}
