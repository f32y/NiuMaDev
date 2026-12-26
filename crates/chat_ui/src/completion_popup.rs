//! Upward floating `@` file reference, `/` slash command, and `$` skill completion popup for `ComposerView`.

use std::ops::Range;
use std::rc::Rc;

use gpui::{
    Anchor, AnyElement, App, FontWeight, InteractiveElement, IntoElement, MouseButton,
    ParentElement, ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Window,
    anchored, deferred, div, point, px,
};
use nmd_chat_core::is_inline_sigil_boundary;
use nmd_i18n::tr;
use nmd_protocol::chat::{FileReference, FileReferenceType, SlashCommand, SlashCommandType};
use nmd_ui::{
    ActiveTheme, FileIcon, OVERLAY_PRIORITY_POPOVER, Scrollbar, StyledExt, Theme, h_between,
    h_stack, v_flex, v_stack,
};

use crate::client_commands::MergedSlashCommand;

pub const MAX_COMPLETION_ITEMS: usize = 12;

pub type CompletionSelectFn = Rc<dyn Fn(usize, &mut Window, &mut App)>;

pub type CompletionHoverFn = Rc<dyn Fn(usize, &mut Window, &mut App)>;

pub type CompletionDismissFn = Rc<dyn Fn(&mut Window, &mut App)>;

/// Active inline completion trigger detected around the composer cursor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompletionTrigger {
    Mention { range: Range<usize>, query: String },
    Slash { range: Range<usize>, query: String },
    Skill { range: Range<usize>, query: String },
}

impl CompletionTrigger {
    pub fn range(&self) -> Range<usize> {
        match self {
            Self::Mention { range, .. } | Self::Slash { range, .. } | Self::Skill { range, .. } => {
                range.clone()
            }
        }
    }

    pub fn query(&self) -> &str {
        match self {
            Self::Mention { query, .. } | Self::Slash { query, .. } | Self::Skill { query, .. } => {
                query.as_str()
            }
        }
    }

    pub fn is_mention(&self) -> bool {
        matches!(self, Self::Mention { .. })
    }

    pub fn is_slash(&self) -> bool {
        matches!(self, Self::Slash { .. })
    }

    pub fn is_skill(&self) -> bool {
        matches!(self, Self::Skill { .. })
    }
}

/// One candidate row inside the completion popup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompletionItem {
    File(FileReference),
    Command {
        command: SlashCommand,
        is_builtin: bool,
    },
}

/// Live state for the currently open `@` or `/` completion popup.
#[derive(Clone, Debug)]
pub struct CompletionPopupState {
    pub trigger: CompletionTrigger,
    pub items: Vec<CompletionItem>,
    pub selected_index: usize,
    pub loading: bool,
}

impl CompletionPopupState {
    pub fn new(trigger: CompletionTrigger, items: Vec<CompletionItem>, loading: bool) -> Self {
        Self {
            trigger,
            items,
            selected_index: 0,
            loading,
        }
    }

    fn step_selection(&mut self, delta: isize) {
        let len = self.items.len();
        self.selected_index = if len == 0 {
            0
        } else {
            (self.selected_index as isize + delta).rem_euclid(len as isize) as usize
        };
    }

    pub fn select_prev(&mut self) {
        self.step_selection(-1);
    }

    pub fn select_next(&mut self) {
        self.step_selection(1);
    }

    pub fn clamp_selection(&mut self) {
        self.selected_index = self.selected_index.min(self.items.len().saturating_sub(1));
    }
}

/// Detects an active `/` slash command, `@` file mention, or `$` skill trigger ending at `cursor_byte`.
pub fn detect_completion_trigger(text: &str, cursor_byte: usize) -> Option<CompletionTrigger> {
    let cursor = text.floor_char_boundary(cursor_byte);
    let before = &text[..cursor];

    // Slash commands only trigger on the first line before any whitespace after `/`.
    if !before.contains('\n') {
        let leading_ws = before.len() - before.trim_start_matches([' ', '\t']).len();

        if let Some(after_slash) = before[leading_ws..].strip_prefix('/')
            && !after_slash.chars().any(char::is_whitespace)
        {
            return Some(CompletionTrigger::Slash {
                range: leading_ws..cursor,
                query: after_slash.to_string(),
            });
        }
    }

    let line_start = before.rfind('\n').map_or(0, |idx| idx + 1);
    let mention = find_inline_sigil_trigger(before, line_start, '@');
    let skill = find_inline_sigil_trigger(before, line_start, '$').filter(|(_, query)| {
        // Ignore currency values like `$100` so numeric prose never opens the skill popup.
        !query.chars().next().is_some_and(|ch| ch.is_ascii_digit())
    });

    match (mention, skill) {
        (Some((m_range, _)), Some((s_range, s_query))) if s_range.start >= m_range.start => {
            Some(CompletionTrigger::Skill {
                range: s_range,
                query: s_query,
            })
        }
        (Some((range, query)), _) => Some(CompletionTrigger::Mention { range, query }),
        (None, Some((range, query))) => Some(CompletionTrigger::Skill { range, query }),
        (None, None) => None,
    }
}

fn find_inline_sigil_trigger(
    before: &str,
    line_start: usize,
    sigil: char,
) -> Option<(Range<usize>, String)> {
    let line_prefix = &before[line_start..];
    let rel = line_prefix.rfind(sigil)?;
    let abs = line_start + rel;
    let after = &before[abs + sigil.len_utf8()..];

    if after.chars().any(char::is_whitespace)
        || (rel > 0 && !is_inline_sigil_boundary(line_prefix[..rel].chars().next_back()?))
    {
        return None;
    }

    Some((abs..before.len(), after.to_string()))
}

fn format_inline_token_replacement(
    text: &str,
    range: Range<usize>,
    token: String,
) -> (Range<usize>, String) {
    let start = text.floor_char_boundary(range.start);
    let end = text.floor_char_boundary(range.end).max(start);
    let trailing = &text[end..];

    if trailing.starts_with(' ') {
        (start..(end + 1), format!("{token} "))
    } else if trailing.is_empty() || !trailing.starts_with(char::is_whitespace) {
        (start..end, format!("{token} "))
    } else {
        (start..end, token)
    }
}

fn rank_indexed_by_name_desc<T>(
    indexed: &[T],
    needle: &str,
    limit: usize,
    fields: impl Fn(&T) -> (&str, &str),
) -> Vec<usize> {
    if needle.is_empty() {
        return (0..indexed.len().min(limit)).collect();
    }

    let mut ranked: Vec<(u8, usize)> = indexed
        .iter()
        .enumerate()
        .filter_map(|(idx, item)| {
            let (name, desc) = fields(item);

            let tier = if name == needle {
                0
            } else if name.starts_with(needle) {
                1
            } else if name.contains(needle) {
                2
            } else if desc.contains(needle) {
                3
            } else {
                return None;
            };

            Some((tier, idx))
        })
        .collect();

    ranked.sort_by_key(|&(tier, idx)| (tier, idx));

    ranked.into_iter().take(limit).map(|(_, idx)| idx).collect()
}

/// Computes the byte range and replacement string for confirming a `$skill` trigger.
pub fn format_skill_replacement(
    text: &str,
    range: Range<usize>,
    skill_name: &str,
) -> (Range<usize>, String) {
    let clean = skill_name.trim().trim_start_matches(['/', '$']).trim();
    format_inline_token_replacement(text, range, format!("${clean}"))
}

/// Pre-lowercased skill entry reused across keystrokes without re-lowercasing per query.
#[derive(Clone, Debug)]
pub struct IndexedSkillCommand {
    pub command: SlashCommand,
    name_lower: String,
    desc_lower: String,
}

/// Builds a pre-lowercased skill index once when the session's skill list changes.
pub fn index_skill_commands(skills: &[SlashCommand]) -> Vec<IndexedSkillCommand> {
    skills
        .iter()
        .map(|skill| IndexedSkillCommand {
            name_lower: skill
                .name
                .trim_start_matches(['/', '$'])
                .to_ascii_lowercase(),
            desc_lower: skill.description.to_ascii_lowercase(),
            command: skill.clone(),
        })
        .collect()
}

/// Filters and ranks pre-indexed skills, returning matched indices without per-item lowercasing.
pub fn filter_indexed_skill_commands(
    indexed: &[IndexedSkillCommand],
    query: &str,
    limit: usize,
) -> Vec<usize> {
    let needle = query
        .trim()
        .trim_start_matches(['/', '$'])
        .to_ascii_lowercase();
    rank_indexed_by_name_desc(indexed, &needle, limit, |s| (&s.name_lower, &s.desc_lower))
}

/// Filters and ranks skills by exact name, prefix, name substring, and description substring.
pub fn filter_skill_commands(
    skills: &[SlashCommand],
    query: &str,
    limit: usize,
) -> Vec<SlashCommand> {
    let indexed = index_skill_commands(skills);
    filter_indexed_skill_commands(&indexed, query, limit)
        .into_iter()
        .map(|idx| indexed[idx].command.clone())
        .collect()
}

/// Formats a workspace-relative path as an inline `@mention` token, quoting paths with whitespace.
pub fn format_mention_token(relative_path: &str) -> String {
    if relative_path.chars().any(char::is_whitespace) {
        format!("@\"{relative_path}\"")
    } else {
        format!("@{relative_path}")
    }
}

/// Computes the byte range and replacement string for confirming an `@` file mention.
pub fn format_mention_replacement(
    text: &str,
    range: Range<usize>,
    relative_path: &str,
) -> (Range<usize>, String) {
    format_inline_token_replacement(text, range, format_mention_token(relative_path))
}

/// Pre-lowercased merged slash command entry reused across completion keystrokes.
#[derive(Clone, Debug)]
pub struct IndexedMergedSlashCommand {
    pub entry: MergedSlashCommand,
    name_lower: String,
    desc_lower: String,
}

/// Builds a pre-lowercased merged slash command index once when commands, capabilities, or locale change.
pub fn index_merged_slash_commands(
    commands: Vec<MergedSlashCommand>,
) -> Vec<IndexedMergedSlashCommand> {
    commands
        .into_iter()
        .map(|entry| IndexedMergedSlashCommand {
            name_lower: entry
                .command
                .name
                .trim_start_matches('/')
                .to_ascii_lowercase(),
            desc_lower: entry.command.description.to_ascii_lowercase(),
            entry,
        })
        .collect()
}

/// Filters and ranks pre-indexed slash commands, returning matched indices without per-item lowercasing.
pub fn filter_indexed_slash_commands(
    indexed: &[IndexedMergedSlashCommand],
    query: &str,
    limit: usize,
) -> Vec<usize> {
    let needle = query.trim().trim_start_matches('/').to_ascii_lowercase();
    rank_indexed_by_name_desc(indexed, &needle, limit, |c| (&c.name_lower, &c.desc_lower))
}

/// Filters and ranks merged built-in and agent slash commands by prefix, name, and description.
pub fn filter_merged_slash_commands(
    commands: &[MergedSlashCommand],
    query: &str,
    limit: usize,
) -> Vec<MergedSlashCommand> {
    let indexed = index_merged_slash_commands(commands.to_vec());
    filter_indexed_slash_commands(&indexed, query, limit)
        .into_iter()
        .map(|idx| indexed[idx].entry.clone())
        .collect()
}

/// Renders an upward-anchored floating completion sheet directly above the composer card.
pub fn render_completion_popup(
    state: &CompletionPopupState,
    scroll_handle: &ScrollHandle,
    on_select: CompletionSelectFn,
    on_hover: CompletionHoverFn,
    on_dismiss: CompletionDismissFn,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let is_mention = state.trigger.is_mention();
    let is_skill = state.trigger.is_skill();
    let command_prefix = if is_skill { '$' } else { '/' };

    let heading = if is_mention {
        tr!(cx, "composer.mention_heading")
    } else if is_skill {
        tr!(cx, "composer.skill_heading")
    } else {
        tr!(cx, "composer.slash_heading")
    };

    let header = h_between()
        .gap(px(8.0))
        .px(px(10.0))
        .py(px(6.0))
        .border_b_1()
        .border_color(theme.border_subtle)
        .child(
            div()
                .text_size(px(11.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.fg_secondary)
                .child(heading),
        )
        .child(
            div()
                .text_size(px(11.0))
                .text_color(theme.fg_muted)
                .child("↑↓  ↵ / Tab  Esc"),
        );

    let mut list = v_stack(2.0)
        .id("composer-completion-list")
        .p(px(5.0))
        .max_h(px(248.0))
        .overflow_y_scroll()
        .track_scroll(scroll_handle);

    if state.items.is_empty() {
        let empty_text = if state.loading && is_mention {
            tr!(cx, "composer.mention_searching")
        } else if is_mention {
            tr!(cx, "composer.mention_empty")
        } else if is_skill {
            tr!(cx, "composer.skill_empty")
        } else {
            tr!(cx, "composer.slash_empty")
        };

        list = list.child(
            div()
                .p(px(10.0))
                .text_size(px(12.0))
                .text_color(theme.fg_muted)
                .child(empty_text),
        );
    } else {
        let (active_bg, hover_bg) = (theme.bg_control_hover, theme.bg_control);

        for (idx, item) in state.items.iter().enumerate() {
            let selected = idx == state.selected_index;
            let select_cb = Rc::clone(&on_select);
            let hover_cb = Rc::clone(&on_hover);

            let content = match item {
                CompletionItem::File(file_ref) => render_file_row(file_ref, theme),
                CompletionItem::Command {
                    command,
                    is_builtin,
                } => render_command_row(command, command_prefix, *is_builtin, selected, cx),
            };

            let row = h_stack(8.0)
                .id(SharedString::from(format!("completion-row-{idx}")))
                .debug_selector(move || format!("completion-item:{idx}"))
                .w_full()
                .px(px(9.0))
                .py(px(6.0))
                .rounded(px(8.0))
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                    cx.stop_propagation();
                    select_cb(idx, window, cx);
                })
                .on_hover(move |hovered, window, cx| {
                    if *hovered {
                        hover_cb(idx, window, cx);
                    }
                })
                .child(content);

            list = list.child(if selected {
                row.bg(active_bg)
            } else {
                row.hover(move |s| s.bg(hover_bg))
            });
        }
    }

    let sheet = v_flex()
        .debug_selector(|| "composer-completion-popup".to_string())
        .w(px(440.0))
        .rounded(px(14.0))
        .border_1()
        .border_color(theme.border_strong)
        .bg(theme.bg_popover)
        .shadow(theme.shadow_popover.clone())
        .occlude()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down_out(move |_, window, cx| on_dismiss(window, cx))
        .child(header)
        .child(
            div()
                .relative()
                .w_full()
                .child(list)
                .child(Scrollbar::vertical(scroll_handle.clone())),
        );

    div()
        .relative()
        .size_0()
        .child(
            deferred(
                anchored()
                    .anchor(Anchor::BottomLeft)
                    .offset(point(px(0.0), px(-8.0)))
                    .snap_to_window_with_margin(px(8.0))
                    .child(sheet),
            )
            .with_priority(OVERLAY_PRIORITY_POPOVER),
        )
        .into_any_element()
}

fn render_file_row(file_ref: &FileReference, theme: &Theme) -> AnyElement {
    let is_dir = file_ref.reference_type == FileReferenceType::Directory;

    let (base, dir) = match file_ref.relative_path.rsplit_once('/') {
        Some((dir, base)) if !base.is_empty() => (base, dir),
        _ => (file_ref.relative_path.as_str(), ""),
    };

    let mut row = h_stack(8.0)
        .flex_1()
        .min_w_0()
        .child(FileIcon::from_path(&file_ref.relative_path, is_dir, false).size(px(14.0)))
        .child(
            div()
                .flex_shrink_0()
                .text_size(px(12.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.fg_primary)
                .child(base.to_string()),
        );

    if !dir.is_empty() {
        row = row.child(
            div()
                .ellipsis()
                .text_size(px(11.5))
                .text_color(theme.fg_muted)
                .child(dir.to_string()),
        );
    }

    row.into_any_element()
}

fn render_command_row(
    cmd: &SlashCommand,
    prefix: char,
    is_builtin: bool,
    selected: bool,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let trimmed_name = cmd.name.trim_start_matches(['/', '$']);
    let name_lower = trimmed_name.to_ascii_lowercase();
    let is_skill = !is_builtin && cmd.command_type == SlashCommandType::Skill;

    let mut name_group = h_stack(6.0).flex_shrink_0().child(
        div()
            .font_family(theme.mono_font_family.clone())
            .text_size(px(12.0))
            .font_weight(FontWeight::MEDIUM)
            .text_color(if selected {
                theme.accent
            } else {
                theme.fg_primary
            })
            .child(format!("{prefix}{trimmed_name}")),
    );

    if let Some(hint) = cmd
        .argument_hint
        .as_deref()
        .map(str::trim)
        .filter(|val| !val.is_empty())
    {
        let hint_name = name_lower.clone();

        name_group = name_group.child(
            div()
                .debug_selector(move || format!("completion-arg-hint:{hint_name}"))
                .font_family(theme.mono_font_family.clone())
                .text_size(px(11.0))
                .text_color(theme.fg_muted)
                .child(hint.to_string()),
        );
    }

    let mut row = h_stack(10.0).flex_1().min_w_0().child(name_group);

    if !cmd.description.trim().is_empty() {
        row = row.child(
            div()
                .ellipsis()
                .text_size(px(11.5))
                .text_color(theme.fg_muted)
                .child(cmd.description.clone()),
        );
    } else if is_builtin || is_skill {
        row = row.child(div().flex_1());
    }

    if is_builtin || is_skill {
        let (sel, label) = if is_builtin {
            (
                format!("completion-builtin-badge:{name_lower}"),
                tr!(cx, "composer.builtin_badge"),
            )
        } else {
            (
                format!("completion-skill-badge:{name_lower}"),
                tr!(cx, "composer.skill_badge"),
            )
        };

        let badge = div()
            .debug_selector(move || sel.clone())
            .flex_shrink_0()
            .px(px(5.0))
            .py(px(1.0))
            .rounded(px(4.0))
            .text_size(px(10.0))
            .font_weight(FontWeight::MEDIUM)
            .child(label);

        row = row.child(if is_builtin {
            badge.bg(theme.accent_soft).text_color(theme.accent)
        } else {
            badge
                .border_1()
                .border_color(theme.border_subtle)
                .bg(theme.bg_control)
                .text_color(theme.fg_secondary)
        });
    }

    row.into_any_element()
}

#[cfg(test)]
mod tests {
    use std::ops::Range;

    use nmd_protocol::chat::SlashCommand;

    use super::{
        CompletionTrigger, MergedSlashCommand, detect_completion_trigger,
        filter_merged_slash_commands, format_mention_replacement, format_mention_token,
        format_skill_replacement,
    };

    fn apply_replacement(
        text: &str,
        (range, replacement): (Range<usize>, String),
        expect_cleared: bool,
    ) -> String {
        let cursor_after = range.start + replacement.len();
        let mut updated = text.to_string();
        updated.replace_range(range, &replacement);

        if expect_cleared {
            assert!(detect_completion_trigger(&updated, cursor_after).is_none());
        }

        updated
    }

    #[test]
    fn format_mention_token_quotes_paths_with_whitespace() {
        assert_eq!(format_mention_token("src/main.rs"), "@src/main.rs");
        assert_eq!(
            format_mention_token("docs/design notes.md"),
            "@\"docs/design notes.md\""
        );
    }

    #[test]
    fn format_mention_replacement_preserves_inline_token_and_avoids_double_space() {
        for (input, range, path, expected, expect_cleared) in [
            (
                "inspect @alp",
                8..12,
                "src/alpha.rs",
                "inspect @src/alpha.rs ",
                true,
            ),
            (
                "Compare @alp and @bet",
                8..12,
                "src/alpha.rs",
                "Compare @src/alpha.rs and @bet",
                true,
            ),
            (
                "Read @des",
                5..9,
                "docs/design notes.md",
                "Read @\"docs/design notes.md\" ",
                true,
            ),
            (
                "Check @alp\nnext",
                6..10,
                "src/alpha.rs",
                "Check @src/alpha.rs\nnext",
                false,
            ),
        ] {
            assert_eq!(
                apply_replacement(
                    input,
                    format_mention_replacement(input, range, path),
                    expect_cleared,
                ),
                expected
            );
        }
    }

    #[test]
    fn detect_completion_trigger_supports_inline_skill_and_ignores_numeric_currency() {
        let skill = |range, query: &str| {
            Some(CompletionTrigger::Skill {
                range,
                query: query.to_string(),
            })
        };

        let mention = |range, query: &str| {
            Some(CompletionTrigger::Mention {
                range,
                query: query.to_string(),
            })
        };

        for (text, cursor, expected) in [
            ("$rev", 4, skill(0..4, "rev")),
            ("Check @Cargo.toml with $rev", 27, skill(23..27, "rev")),
            ("Use $review-pr on @src/m", 24, mention(18..24, "src/m")),
            ("Budget is $100", 14, None),
            ("foo$rev", 7, None),
            ("$rev ", 5, None),
        ] {
            assert_eq!(detect_completion_trigger(text, cursor), expected);
        }
    }

    #[test]
    fn format_skill_replacement_inserts_dollar_token_and_avoids_double_space() {
        for (input, range, skill, expected) in [
            ("Run $rev", 4..8, "review-pr", "Run $review-pr "),
            ("/rev on auth", 0..4, "/review-pr", "$review-pr on auth"),
        ] {
            assert_eq!(
                apply_replacement(input, format_skill_replacement(input, range, skill), true),
                expected
            );
        }
    }

    #[test]
    fn completion_trigger_detection_and_slash_filtering_handle_boundaries() {
        let slash = |range, query: &str| {
            Some(CompletionTrigger::Slash {
                range,
                query: query.to_string(),
            })
        };

        let mention = |range, query: &str| {
            Some(CompletionTrigger::Mention {
                range,
                query: query.to_string(),
            })
        };

        for (text, cursor, expected) in [
            ("/rev", 4, slash(0..4, "rev")),
            ("/rev arg", 8, None),
            ("hello\n/rev", 10, None),
            ("user@example.com", 16, None),
            ("check (@src/ma", 14, mention(7..14, "src/ma")),
            ("first line\n@Cargo", 17, mention(11..17, "Cargo")),
        ] {
            assert_eq!(detect_completion_trigger(text, cursor), expected);
        }

        let commands: Vec<MergedSlashCommand> = [
            ("compact", "Compress conversation history"),
            ("review", "Review git diff changes"),
            ("context-review", "Inspect context"),
        ]
        .into_iter()
        .map(|(name, desc)| MergedSlashCommand {
            command: SlashCommand::command(name, desc),
            is_builtin: false,
        })
        .collect();
        let filtered = filter_merged_slash_commands(&commands, "rev", 8);

        assert_eq!(filtered.len(), 2);
        assert_eq!(filtered[0].command.name, "review");
        assert_eq!(filtered[1].command.name, "context-review");
    }
}
