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
use nmd_ui::{ActiveTheme, FileIcon, OVERLAY_PRIORITY_POPOVER, Scrollbar};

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

    pub fn select_prev(&mut self) {
        if self.items.is_empty() {
            self.selected_index = 0;
            return;
        }

        if self.selected_index == 0 {
            self.selected_index = self.items.len() - 1;
        } else {
            self.selected_index -= 1;
        }
    }

    pub fn select_next(&mut self) {
        if self.items.is_empty() {
            self.selected_index = 0;
            return;
        }
        self.selected_index = (self.selected_index + 1) % self.items.len();
    }

    pub fn clamp_selection(&mut self) {
        if self.items.is_empty() {
            self.selected_index = 0;
        } else if self.selected_index >= self.items.len() {
            self.selected_index = self.items.len() - 1;
        }
    }
}

/// Detects an active `/` slash command, `@` file mention, or `$` skill trigger ending at `cursor_byte`.
pub fn detect_completion_trigger(text: &str, cursor_byte: usize) -> Option<CompletionTrigger> {
    let cursor = text.floor_char_boundary(cursor_byte);
    let before = &text[..cursor];

    // Slash commands only trigger on the first line before any whitespace after `/`.
    if !before.contains('\n') {
        let leading_ws = before.len() - before.trim_start_matches([' ', '\t']).len();
        let trimmed = &before[leading_ws..];

        if let Some(after_slash) = trimmed.strip_prefix('/')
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
        (Some((m_range, m_query)), Some((s_range, s_query))) => {
            if s_range.start >= m_range.start {
                Some(CompletionTrigger::Skill {
                    range: s_range,
                    query: s_query,
                })
            } else {
                Some(CompletionTrigger::Mention {
                    range: m_range,
                    query: m_query,
                })
            }
        }
        (Some((range, query)), None) => Some(CompletionTrigger::Mention { range, query }),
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

    if after.chars().any(char::is_whitespace) {
        return None;
    }

    if rel > 0 {
        let prev_char = line_prefix[..rel].chars().next_back()?;
        if !is_inline_sigil_boundary(prev_char) {
            return None;
        }
    }

    Some((abs..before.len(), after.to_string()))
}

/// Computes the byte range and replacement string for confirming a `$skill` trigger.
///
/// Inserts `$skill-name ` while avoiding a duplicate space when followed by `' '`.
pub fn format_skill_replacement(
    text: &str,
    range: Range<usize>,
    skill_name: &str,
) -> (Range<usize>, String) {
    let start = text.floor_char_boundary(range.start);
    let end = text.floor_char_boundary(range.end).max(start);
    let clean_name = skill_name.trim().trim_start_matches(['/', '$']).trim();
    let token = format!("${clean_name}");
    let trailing = &text[end..];

    if trailing.starts_with(' ') {
        (start..(end + 1), format!("{token} "))
    } else if trailing.is_empty() || !trailing.starts_with(char::is_whitespace) {
        (start..end, format!("{token} "))
    } else {
        (start..end, token)
    }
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

    if needle.is_empty() {
        return (0..indexed.len().min(limit)).collect();
    }

    let mut ranked: Vec<(u8, usize)> = Vec::new();

    for (idx, skill) in indexed.iter().enumerate() {
        let tier = if skill.name_lower == needle {
            0
        } else if skill.name_lower.starts_with(&needle) {
            1
        } else if skill.name_lower.contains(&needle) {
            2
        } else if skill.desc_lower.contains(&needle) {
            3
        } else {
            continue;
        };

        ranked.push((tier, idx));
    }

    ranked.sort_by_key(|&(tier, idx)| (tier, idx));

    ranked.into_iter().take(limit).map(|(_, idx)| idx).collect()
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
///
/// Preserves the inline `@path` token followed by a single space without duplicating an
/// immediately following space.
pub fn format_mention_replacement(
    text: &str,
    range: Range<usize>,
    relative_path: &str,
) -> (Range<usize>, String) {
    let start = text.floor_char_boundary(range.start);
    let end = text.floor_char_boundary(range.end).max(start);
    let token = format_mention_token(relative_path);
    let trailing = &text[end..];

    if trailing.starts_with(' ') {
        (start..(end + 1), format!("{token} "))
    } else if trailing.is_empty() || !trailing.starts_with(char::is_whitespace) {
        (start..end, format!("{token} "))
    } else {
        (start..end, token)
    }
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

    if needle.is_empty() {
        return (0..indexed.len().min(limit)).collect();
    }

    let mut ranked: Vec<(u8, usize)> = Vec::new();

    for (idx, item) in indexed.iter().enumerate() {
        let tier = if item.name_lower == needle {
            0
        } else if item.name_lower.starts_with(&needle) {
            1
        } else if item.name_lower.contains(&needle) {
            2
        } else if item.desc_lower.contains(&needle) {
            3
        } else {
            continue;
        };

        ranked.push((tier, idx));
    }

    ranked.sort_by_key(|&(tier, idx)| (tier, idx));

    ranked.into_iter().take(limit).map(|(_, idx)| idx).collect()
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

    let header = div()
        .flex()
        .items_center()
        .justify_between()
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

    let mut list = div()
        .id("composer-completion-list")
        .flex()
        .flex_col()
        .gap(px(2.0))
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
                .px(px(10.0))
                .py(px(10.0))
                .text_size(px(12.0))
                .text_color(theme.fg_muted)
                .child(empty_text),
        );
    } else {
        let active_bg = theme.bg_control_hover;
        let hover_bg = theme.bg_control;

        for (idx, item) in state.items.iter().enumerate() {
            let selected = idx == state.selected_index;
            let select_cb = Rc::clone(&on_select);
            let hover_cb = Rc::clone(&on_hover);

            let row_content = match item {
                CompletionItem::File(file_ref) => render_file_row(file_ref, cx),
                CompletionItem::Command {
                    command,
                    is_builtin,
                } => render_command_row(command, command_prefix, *is_builtin, selected, cx),
            };

            let mut row = div()
                .id(SharedString::from(format!("completion-row-{idx}")))
                .debug_selector(move || format!("completion-item:{idx}"))
                .flex()
                .items_center()
                .gap(px(8.0))
                .w_full()
                .px(px(9.0))
                .py(px(6.0))
                .rounded(px(8.0))
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, move |_event, window, cx| {
                    cx.stop_propagation();
                    select_cb(idx, window, cx);
                })
                .on_hover(move |hovered, window, cx| {
                    if *hovered {
                        hover_cb(idx, window, cx);
                    }
                })
                .child(row_content);

            if selected {
                row = row.bg(active_bg);
            } else {
                row = row.hover(move |s| s.bg(hover_bg));
            }

            list = list.child(row);
        }
    }

    let sheet = div()
        .debug_selector(|| "composer-completion-popup".to_string())
        .flex()
        .flex_col()
        .w(px(440.0))
        .rounded(px(14.0))
        .border_1()
        .border_color(theme.border_strong)
        .bg(theme.bg_popover)
        .shadow(theme.shadow_popover.clone())
        .occlude()
        .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
            cx.stop_propagation();
        })
        .on_mouse_down_out(move |_event, window, cx| {
            on_dismiss(window, cx);
        })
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

fn render_file_row(file_ref: &FileReference, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let is_dir = file_ref.reference_type == FileReferenceType::Directory;

    let (base, dir) = split_display_path(&file_ref.relative_path);

    let mut row = div()
        .flex()
        .items_center()
        .gap(px(8.0))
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
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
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
    let command_label = format!("{prefix}{trimmed_name}");
    let is_skill = !is_builtin && cmd.command_type == SlashCommandType::Skill;
    let has_badge = is_builtin || is_skill;

    let argument_hint = cmd
        .argument_hint
        .as_deref()
        .map(str::trim)
        .filter(|val| !val.is_empty());

    let mut name_group = div()
        .flex()
        .items_center()
        .gap(px(6.0))
        .flex_shrink_0()
        .child(
            div()
                .font_family(theme.mono_font_family.clone())
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(if selected {
                    theme.accent
                } else {
                    theme.fg_primary
                })
                .child(command_label),
        );

    if let Some(hint) = argument_hint {
        let hint_name = trimmed_name.to_ascii_lowercase();

        name_group = name_group.child(
            div()
                .debug_selector(move || format!("completion-arg-hint:{hint_name}"))
                .font_family(theme.mono_font_family.clone())
                .text_size(px(11.0))
                .text_color(theme.fg_muted)
                .child(hint.to_string()),
        );
    }

    let mut row = div()
        .flex()
        .items_center()
        .gap(px(10.0))
        .flex_1()
        .min_w_0()
        .child(name_group);

    if !cmd.description.trim().is_empty() {
        row = row.child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(px(11.5))
                .text_color(theme.fg_muted)
                .child(cmd.description.clone()),
        );
    } else if has_badge {
        row = row.child(div().flex_1());
    }

    if is_builtin {
        let badge_name = trimmed_name.to_ascii_lowercase();

        row = row.child(
            div()
                .debug_selector(move || format!("completion-builtin-badge:{badge_name}"))
                .flex_shrink_0()
                .px(px(5.0))
                .py(px(1.0))
                .rounded(px(4.0))
                .bg(theme.accent_soft)
                .text_size(px(10.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.accent)
                .child(tr!(cx, "composer.builtin_badge")),
        );
    } else if is_skill {
        let badge_name = trimmed_name.to_ascii_lowercase();

        row = row.child(
            div()
                .debug_selector(move || format!("completion-skill-badge:{badge_name}"))
                .flex_shrink_0()
                .px(px(5.0))
                .py(px(1.0))
                .rounded(px(4.0))
                .border_1()
                .border_color(theme.border_subtle)
                .bg(theme.bg_control)
                .text_size(px(10.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.fg_secondary)
                .child(tr!(cx, "composer.skill_badge")),
        );
    }

    row.into_any_element()
}

fn split_display_path(relative: &str) -> (&str, &str) {
    match relative.rsplit_once('/') {
        Some((dir, base)) if !base.is_empty() => (base, dir),
        _ => (relative, ""),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CompletionTrigger, detect_completion_trigger, format_mention_replacement,
        format_mention_token, format_skill_replacement,
    };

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
        let end_text = "inspect @alp";
        let (range, replacement) = format_mention_replacement(end_text, 8..12, "src/alpha.rs");
        let mut updated = end_text.to_string();
        updated.replace_range(range, &replacement);
        assert_eq!(updated, "inspect @src/alpha.rs ");
        assert!(detect_completion_trigger(&updated, updated.len()).is_none());

        let middle_text = "Compare @alp and @bet";
        let (range, replacement) = format_mention_replacement(middle_text, 8..12, "src/alpha.rs");
        let cursor_after = range.start + replacement.len();
        let mut updated_middle = middle_text.to_string();
        updated_middle.replace_range(range, &replacement);
        assert_eq!(updated_middle, "Compare @src/alpha.rs and @bet");
        assert!(detect_completion_trigger(&updated_middle, cursor_after).is_none());

        let spaced_path_text = "Read @des";
        let (range, replacement) =
            format_mention_replacement(spaced_path_text, 5..9, "docs/design notes.md");
        let mut updated_spaced = spaced_path_text.to_string();
        updated_spaced.replace_range(range, &replacement);
        assert_eq!(updated_spaced, "Read @\"docs/design notes.md\" ");
        assert!(detect_completion_trigger(&updated_spaced, updated_spaced.len()).is_none());
        let newline_text = "Check @alp\nnext";
        let (range, replacement) = format_mention_replacement(newline_text, 6..10, "src/alpha.rs");
        let mut updated_newline = newline_text.to_string();
        updated_newline.replace_range(range, &replacement);
        assert_eq!(updated_newline, "Check @src/alpha.rs\nnext");
    }

    #[test]
    fn detect_completion_trigger_supports_inline_skill_and_ignores_numeric_currency() {
        assert_eq!(
            detect_completion_trigger("$rev", 4),
            Some(CompletionTrigger::Skill {
                range: 0..4,
                query: "rev".to_string(),
            })
        );

        assert_eq!(
            detect_completion_trigger("Check @Cargo.toml with $rev", 27),
            Some(CompletionTrigger::Skill {
                range: 23..27,
                query: "rev".to_string(),
            })
        );

        assert_eq!(
            detect_completion_trigger("Use $review-pr on @src/m", 24),
            Some(CompletionTrigger::Mention {
                range: 18..24,
                query: "src/m".to_string(),
            })
        );

        assert_eq!(detect_completion_trigger("Budget is $100", 14), None);
        assert_eq!(detect_completion_trigger("foo$rev", 7), None);
        assert_eq!(detect_completion_trigger("$rev ", 5), None);
    }

    #[test]
    fn format_skill_replacement_inserts_dollar_token_and_avoids_double_space() {
        let inline = "Run $rev";
        let (range, replacement) = format_skill_replacement(inline, 4..8, "review-pr");
        let mut updated = inline.to_string();
        updated.replace_range(range, &replacement);
        assert_eq!(updated, "Run $review-pr ");
        assert!(detect_completion_trigger(&updated, updated.len()).is_none());

        let merged_slash = "/rev on auth";
        let (range, replacement) = format_skill_replacement(merged_slash, 0..4, "/review-pr");
        let cursor_after = range.start + replacement.len();
        let mut updated_slash = merged_slash.to_string();
        updated_slash.replace_range(range, &replacement);
        assert_eq!(updated_slash, "$review-pr on auth");
        assert!(detect_completion_trigger(&updated_slash, cursor_after).is_none());
    }

    #[test]
    fn completion_trigger_detection_and_slash_filtering_handle_boundaries() {
        use nmd_protocol::chat::SlashCommand;

        use super::{MergedSlashCommand, filter_merged_slash_commands};

        assert_eq!(
            detect_completion_trigger("/rev", 4),
            Some(CompletionTrigger::Slash {
                range: 0..4,
                query: "rev".to_string(),
            })
        );

        assert_eq!(detect_completion_trigger("/rev arg", 8), None);
        assert_eq!(detect_completion_trigger("hello\n/rev", 10), None);
        assert_eq!(detect_completion_trigger("user@example.com", 16), None);

        assert_eq!(
            detect_completion_trigger("check (@src/ma", 14),
            Some(CompletionTrigger::Mention {
                range: 7..14,
                query: "src/ma".to_string(),
            })
        );

        assert_eq!(
            detect_completion_trigger("first line\n@Cargo", 17),
            Some(CompletionTrigger::Mention {
                range: 11..17,
                query: "Cargo".to_string(),
            })
        );

        let commands = vec![
            MergedSlashCommand {
                command: SlashCommand::command("compact", "Compress conversation history"),
                is_builtin: false,
            },
            MergedSlashCommand {
                command: SlashCommand::command("review", "Review git diff changes"),
                is_builtin: false,
            },
            MergedSlashCommand {
                command: SlashCommand::command("context-review", "Inspect context"),
                is_builtin: false,
            },
        ];
        let filtered = filter_merged_slash_commands(&commands, "rev", 8);

        assert_eq!(filtered.len(), 2);
        assert_eq!(filtered[0].command.name, "review");
        assert_eq!(filtered[1].command.name, "context-review");
    }
}
