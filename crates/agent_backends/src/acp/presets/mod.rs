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
use crate::acp::preset::AcpPresetPlugin;

static GEMINI_CLI_PRESET: GeminiCliPresetPlugin = GeminiCliPresetPlugin;
static OPENCODE_PRESET: OpenCodePresetPlugin = OpenCodePresetPlugin;
static CURSOR_PRESET: CursorPresetPlugin = CursorPresetPlugin;

pub(crate) static SPECIAL_ACP_PLUGINS: &[&dyn AcpPresetPlugin] =
    &[&GEMINI_CLI_PRESET, &OPENCODE_PRESET, &CURSOR_PRESET];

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

pub(crate) fn find_acp_template(id: &str) -> Option<&'static HarnessTemplate> {
    ACP_TEMPLATES
        .iter()
        .find(|template| template.preset_id == Some(id))
}

pub(crate) fn find_acp_preset_plugin(id: &str) -> Option<&'static dyn AcpPresetPlugin> {
    SPECIAL_ACP_PLUGINS
        .iter()
        .copied()
        .find(|plugin| plugin.preset_id() == id)
}
