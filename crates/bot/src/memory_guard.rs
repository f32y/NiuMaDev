//! Anti-deletion baseline tracking for each Bot's `MEMORY.md`, supporting turn-end restoration,
//! controlled `forget` removals, and owner saves/undos.

use std::collections::{HashMap, HashSet};

use nmd_base::format::{collapse_whitespace, truncate_chars_ascii_ellipsis};
use nmd_base::id::BotId;

use crate::error::{BotError, BotResult};
use crate::home::normalize_line_endings;

const MIN_SUBSTRING_FORGET_CHARS: usize = 3;

#[derive(Clone, Debug, PartialEq, Eq)]
struct TrackedMemoryLine {
    key: String,
    raw: String,
}

#[derive(Clone, Debug)]
struct BotMemoryBaseline {
    tracked: Vec<TrackedMemoryLine>,
    last_confirmed_text: String,
    version: u64,
}

/// Result of reconciling disk `MEMORY.md` against the Bot's confirmed baseline after a turn ends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemoryReconcileOutcome {
    pub final_text: String,
    pub needs_write_back: bool,
    pub restored_lines: Vec<String>,
    pub added_lines: Vec<String>,
    pub history_diff: Option<MemoryHistoryDiff>,
}

/// Before/after text pair and summary to persist in `bot_memory_history`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemoryHistoryDiff {
    pub summary: String,
    pub before_text: String,
    pub after_text: String,
}

/// Result of executing a controlled `forget` operation on `MEMORY.md`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemoryForgetOutcome {
    pub removed_lines: Vec<String>,
    pub before_text: String,
    pub after_text: String,
}

/// Normalizes a `MEMORY.md` line into a canonical comparison key.
/// Returns `None` for blank lines, headings, blockquotes, horizontal rules, and HTML comments.
pub fn normalize_memory_line_key(raw_line: &str) -> Option<String> {
    let trimmed = raw_line.trim();

    if trimmed.is_empty()
        || trimmed.starts_with('#')
        || trimmed.starts_with('>')
        || trimmed.starts_with("<!--")
        || trimmed.starts_with("---")
    {
        return None;
    }

    let without_bullet = strip_leading_list_marker(trimmed);
    let collapsed = collapse_whitespace(without_bullet).to_ascii_lowercase();

    if collapsed.is_empty() {
        None
    } else {
        Some(collapsed)
    }
}

fn strip_leading_list_marker(line: &str) -> &str {
    for prefix in ["- ", "* ", "+ "] {
        if let Some(rest) = line.strip_prefix(prefix) {
            return rest.trim();
        }
    }

    line
}

fn extract_tracked_lines(text: &str) -> Vec<TrackedMemoryLine> {
    let mut seen = HashSet::new();
    let mut tracked = Vec::new();

    for line in text.lines() {
        if let Some(key) = normalize_memory_line_key(line)
            && seen.insert(key.clone())
        {
            tracked.push(TrackedMemoryLine {
                key,
                raw: line.trim_end().to_string(),
            });
        }
    }

    tracked
}

/// Pure in-memory anti-deletion guard owned by the single-owner `BotRuntimeService` actor.
#[derive(Default)]
pub struct BotMemoryGuard {
    baselines: HashMap<BotId, BotMemoryBaseline>,
}

impl BotMemoryGuard {
    pub fn new() -> Self {
        Self::default()
    }

    /// Initializes or refreshes the confirmed baseline for `bot_id` from disk content.
    pub fn seed(&mut self, bot_id: BotId, current_text: &str) {
        let normalized = normalize_line_endings(current_text);
        let tracked = extract_tracked_lines(&normalized);

        let next_version = self
            .baselines
            .get(&bot_id)
            .map_or(1, |entry| entry.version.saturating_add(1));

        self.baselines.insert(
            bot_id,
            BotMemoryBaseline {
                tracked,
                last_confirmed_text: normalized,
                version: next_version,
            },
        );
    }

    pub fn remove_bot(&mut self, bot_id: &BotId) {
        self.baselines.remove(bot_id);
    }

    pub fn version(&self, bot_id: &BotId) -> u64 {
        self.baselines.get(bot_id).map_or(0, |entry| entry.version)
    }

    /// Reconciles `disk_text` after an agent turn finishes:
    /// - Restores any baseline lines that were removed outside `bot_memory_forget`.
    /// - Accepts newly added lines and advances the baseline.
    pub fn reconcile_after_turn(
        &mut self,
        bot_id: &BotId,
        disk_text: &str,
    ) -> MemoryReconcileOutcome {
        let normalized_disk = normalize_line_endings(disk_text);

        let Some(baseline) = self.baselines.get_mut(bot_id) else {
            self.seed(bot_id.clone(), &normalized_disk);

            return MemoryReconcileOutcome {
                final_text: normalized_disk,
                needs_write_back: false,
                restored_lines: Vec::new(),
                added_lines: Vec::new(),
                history_diff: None,
            };
        };

        let disk_tracked = extract_tracked_lines(&normalized_disk);

        let disk_keys: HashSet<&str> = disk_tracked
            .iter()
            .map(|entry| entry.key.as_str())
            .collect();

        let baseline_keys: HashSet<&str> = baseline
            .tracked
            .iter()
            .map(|entry| entry.key.as_str())
            .collect();

        let missing: Vec<TrackedMemoryLine> = baseline
            .tracked
            .iter()
            .filter(|entry| !disk_keys.contains(entry.key.as_str()))
            .cloned()
            .collect();

        let added: Vec<TrackedMemoryLine> = disk_tracked
            .iter()
            .filter(|entry| !baseline_keys.contains(entry.key.as_str()))
            .cloned()
            .collect();

        let mut final_text = normalized_disk.clone();
        let mut needs_write_back = false;
        let mut restored_lines = Vec::new();

        if !missing.is_empty() {
            needs_write_back = true;

            if !final_text.is_empty() && !final_text.ends_with('\n') {
                final_text.push('\n');
            }

            for entry in &missing {
                final_text.push_str(&entry.raw);
                final_text.push('\n');
                restored_lines.push(entry.raw.clone());
            }
        }

        let before_text = baseline.last_confirmed_text.clone();
        let added_lines: Vec<String> = added.iter().map(|entry| entry.raw.clone()).collect();

        let history_diff = if !added_lines.is_empty() && final_text != before_text {
            let summary = if added_lines.len() == 1 {
                format!("Added memory entry: {}", preview_line(&added_lines[0]))
            } else {
                format!("Added {} memory entries", added_lines.len())
            };

            Some(MemoryHistoryDiff {
                summary,
                before_text,
                after_text: final_text.clone(),
            })
        } else {
            None
        };

        if !added.is_empty() || final_text != baseline.last_confirmed_text {
            baseline.tracked = extract_tracked_lines(&final_text);
            baseline.last_confirmed_text = final_text.clone();
            baseline.version = baseline.version.saturating_add(1);
        }

        MemoryReconcileOutcome {
            final_text,
            needs_write_back,
            restored_lines,
            added_lines,
            history_diff,
        }
    }

    /// Removes lines matching `query` from `disk_text` and updates the confirmed baseline.
    /// Prefers exact normalized-line matches, falling back to normalized substring matches
    /// when `query` has at least `MIN_SUBSTRING_FORGET_CHARS` characters.
    pub fn apply_forget(
        &mut self,
        bot_id: &BotId,
        disk_text: &str,
        query: &str,
    ) -> BotResult<MemoryForgetOutcome> {
        let normalized_query = normalize_memory_line_key(query).ok_or_else(|| {
            BotError::InvalidInput("Memory entry query cannot be empty".to_string())
        })?;

        let before_text = normalize_line_endings(disk_text);

        let lines: Vec<&str> = before_text.lines().collect();

        let has_exact_match = lines.iter().any(|line| {
            normalize_memory_line_key(line).as_deref() == Some(normalized_query.as_str())
        });

        if !has_exact_match && normalized_query.chars().count() < MIN_SUBSTRING_FORGET_CHARS {
            return Err(BotError::InvalidInput(format!(
                "Memory query must match an exact entry or be at least {MIN_SUBSTRING_FORGET_CHARS} characters"
            )));
        }

        let mut kept_lines = Vec::with_capacity(lines.len());
        let mut removed_lines = Vec::new();

        for line in lines {
            let matches = match normalize_memory_line_key(line) {
                Some(key) if has_exact_match => key == normalized_query,
                Some(key) => key.contains(&normalized_query),
                None => false,
            };

            if matches {
                removed_lines.push(line.trim_end().to_string());
            } else {
                kept_lines.push(line);
            }
        }

        if removed_lines.is_empty() {
            return Ok(MemoryForgetOutcome {
                removed_lines,
                before_text: before_text.clone(),
                after_text: before_text,
            });
        }

        let mut after_text = kept_lines.join("\n");

        if before_text.ends_with('\n') && !after_text.is_empty() {
            after_text.push('\n');
        }

        self.seed(bot_id.clone(), &after_text);

        Ok(MemoryForgetOutcome {
            removed_lines,
            before_text,
            after_text,
        })
    }

    /// Applies a direct owner edit or Undo restore, advancing the baseline without restoring
    /// removed lines. Returns `None` when content is unchanged.
    pub fn apply_owner_save(
        &mut self,
        bot_id: &BotId,
        current_disk_text: &str,
        next_text: &str,
    ) -> Option<(String, String)> {
        let before = normalize_line_endings(current_disk_text);
        let after = normalize_line_endings(next_text);

        if before == after {
            self.seed(bot_id.clone(), &after);

            return None;
        }

        self.seed(bot_id.clone(), &after);

        Some((before, after))
    }
}

fn preview_line(line: &str) -> String {
    let trimmed = strip_leading_list_marker(line.trim());

    truncate_chars_ascii_ellipsis(trimmed, 60)
}
