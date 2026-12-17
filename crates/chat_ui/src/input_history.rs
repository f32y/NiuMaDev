//! Reusable per-chat prompt history navigator shared by main and side chat composers.

use std::mem;

use gpui::{App, Entity, Window};
use nmd_chat_core::{push_prompt_history_dedup, push_prompt_history_entry};
use nmd_ui::{TextAreaSnapshot, TextAreaView};

/// Maximum number of recent user prompts retained in memory per conversation.
pub const MAX_PROMPT_HISTORY_ENTRIES: usize = 200;

/// Result of stepping backward (older) through input history.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HistoryStepUp<'a> {
    pub text: &'a str,
    pub cursor_at_start: bool,
}

/// Result of stepping forward (newer) through input history.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HistoryStepDown<'a, D> {
    Entry { text: &'a str },
    RestoreDraft(D),
}

/// Stateful Up/Down prompt history browser with lossless draft stashing and consecutive dedup.
///
/// Entries are stored chronologically from oldest (`0`) to newest (`len - 1`).
#[derive(Clone, Debug)]
pub struct InputHistoryNavigator<D> {
    entries: Vec<String>,
    max_entries: usize,
    cursor: Option<usize>,
    stashed_draft: Option<D>,
}

impl<D> Default for InputHistoryNavigator<D> {
    fn default() -> Self {
        Self::new(MAX_PROMPT_HISTORY_ENTRIES)
    }
}

impl<D> InputHistoryNavigator<D> {
    pub fn new(max_entries: usize) -> Self {
        Self {
            entries: Vec::new(),
            max_entries: max_entries.max(1),
            cursor: None,
            stashed_draft: None,
        }
    }

    pub fn entries(&self) -> &[String] {
        &self.entries
    }

    pub fn is_browsing(&self) -> bool {
        self.cursor.is_some()
    }

    pub fn can_step_up(&self) -> bool {
        if self.entries.is_empty() {
            return false;
        }

        match self.cursor {
            None => true,
            Some(idx) => idx > 0,
        }
    }

    pub fn can_step_down(&self) -> bool {
        self.cursor.is_some()
    }

    /// Steps one entry older. On the first step from draft mode, captures and stashes the
    /// current draft via `capture_draft` so stepping back down restores it losslessly.
    pub fn step_up(&mut self, capture_draft: impl FnOnce() -> D) -> Option<HistoryStepUp<'_>> {
        if self.entries.is_empty() {
            return None;
        }

        let next_idx = match self.cursor {
            None => {
                self.stashed_draft = Some(capture_draft());

                self.entries.len() - 1
            }
            Some(0) => return None,
            Some(idx) => idx - 1,
        };

        self.cursor = Some(next_idx);

        let text = self.entries[next_idx].as_str();

        Some(HistoryStepUp {
            text,
            cursor_at_start: text.contains('\n'),
        })
    }

    /// Steps one entry newer, or restores the stashed draft when moving past the newest entry.
    pub fn step_down(&mut self) -> Option<HistoryStepDown<'_, D>> {
        let idx = self.cursor?;

        if idx + 1 < self.entries.len() {
            let next = idx + 1;

            self.cursor = Some(next);

            Some(HistoryStepDown::Entry {
                text: self.entries[next].as_str(),
            })
        } else {
            self.cursor = None;

            self.stashed_draft.take().map(HistoryStepDown::RestoreDraft)
        }
    }

    /// Records a newly submitted prompt, ignoring empty/whitespace-only strings and consecutive
    /// duplicates, and exits any active browsing state.
    pub fn record_submitted(&mut self, raw: &str) -> bool {
        self.cursor = None;
        self.stashed_draft = None;

        push_prompt_history_entry(&mut self.entries, raw, self.max_entries)
    }

    /// Exits browsing mode when the user edits the recalled prompt (keeping the edited content
    /// as the active draft and discarding the stashed draft).
    pub fn on_user_edit(&mut self) -> bool {
        let was_browsing = self.cursor.take().is_some();

        self.stashed_draft = None;

        was_browsing
    }

    /// Exits browsing mode and returns any stashed draft so callers can restore it (for example
    /// before switching tabs while unmodified in history browse mode).
    pub fn cancel_browsing(&mut self) -> Option<D> {
        self.cursor = None;

        self.stashed_draft.take()
    }

    /// Exits browsing mode and moves the stored entries out for per-chat caching.
    pub fn take_entries(&mut self) -> Vec<String> {
        self.cursor = None;
        self.stashed_draft = None;

        mem::take(&mut self.entries)
    }

    /// Replaces the history list and resets browsing state.
    pub fn reset_with_entries(&mut self, entries: Vec<String>) {
        self.cursor = None;
        self.stashed_draft = None;
        self.entries = normalize_entries(entries, self.max_entries);
    }

    /// Merges asynchronously loaded history entries ahead of any optimistically recorded
    /// entries from the current session, deduplicating boundary overlap and preserving the
    /// active browse cursor if the user was already navigating.
    pub fn hydrate_loaded_entries(&mut self, loaded: Vec<String>) {
        let normalized_loaded = normalize_entries(loaded, self.max_entries);

        if self.entries.is_empty() {
            self.entries = normalized_loaded;

            return;
        }

        if normalized_loaded.is_empty() {
            return;
        }

        let local = mem::take(&mut self.entries);

        // If the DB snapshot strictly extends or matches our cached entries (e.g. external sync
        // or remote mobile prompt), adopt the fresher DB snapshot directly while keeping the
        // browse cursor pointed at the same entry.
        if normalized_loaded.starts_with(&local) {
            if let Some(idx) = self.cursor
                && idx >= normalized_loaded.len()
            {
                self.cursor = None;
                self.stashed_draft = None;
            }

            self.entries = normalized_loaded;

            return;
        }

        let max_overlap = normalized_loaded.len().min(local.len());

        let mut overlap = 0;

        for k in (1..=max_overlap).rev() {
            if normalized_loaded[normalized_loaded.len() - k..] == local[..k] {
                overlap = k;

                break;
            }
        }

        let loaded_len = normalized_loaded.len();

        let mut merged = normalized_loaded;

        merged.extend(local.into_iter().skip(overlap));

        let excess = merged.len().saturating_sub(self.max_entries);

        if excess > 0 {
            merged.drain(0..excess);
        }

        if let Some(local_idx) = self.cursor {
            let shifted = (loaded_len - overlap) + local_idx;

            if shifted >= excess && shifted - excess < merged.len() {
                self.cursor = Some(shifted - excess);
            } else {
                self.cursor = None;
                self.stashed_draft = None;
            }
        }

        self.entries = merged;
    }
}

impl InputHistoryNavigator<TextAreaSnapshot> {
    /// Synchronizes `TextAreaView`'s boundary arrow-key capture flags without triggering redraws.
    pub fn sync_text_area_capture(
        &self,
        input: &Entity<TextAreaView>,
        allowed: bool,
        cx: &mut App,
    ) {
        let up = allowed && self.can_step_up();
        let down = allowed && self.can_step_down();

        input.update(cx, |input, _| {
            input.set_boundary_navigation_capture(up, down);
        });
    }

    /// Steps one entry older and applies the recalled text directly to `input` without emitting
    /// `TextInputEvent::Changed`, returning `true` when the input changed.
    pub fn step_up_text_area(
        &mut self,
        input: &Entity<TextAreaView>,
        window: Option<&Window>,
        cx: &mut App,
    ) -> bool {
        let captured = (!self.is_browsing()).then(|| input.read(cx).snapshot());

        let Some(step) = self.step_up(|| captured.unwrap_or_default()) else {
            return false;
        };

        input.update(cx, |input, cx| {
            input.set_text_with_cursor(step.text, step.cursor_at_start, window, cx);
        });

        true
    }

    /// Steps one entry newer (or restores the stashed `TextAreaSnapshot`) directly into `input`
    /// without emitting `TextInputEvent::Changed`, returning `true` when the input changed.
    pub fn step_down_text_area(
        &mut self,
        input: &Entity<TextAreaView>,
        window: Option<&Window>,
        cx: &mut App,
    ) -> bool {
        match self.step_down() {
            None => false,
            Some(HistoryStepDown::Entry { text }) => {
                input.update(cx, |input, cx| {
                    input.set_text_with_cursor(text, false, window, cx);
                });

                true
            }
            Some(HistoryStepDown::RestoreDraft(snapshot)) => {
                input.update(cx, |input, cx| {
                    input.restore_snapshot(snapshot, window, cx);
                });

                true
            }
        }
    }
}

fn normalize_entries(raw: Vec<String>, max_entries: usize) -> Vec<String> {
    let mut normalized: Vec<String> = Vec::with_capacity(raw.len().min(max_entries));

    for entry in raw {
        push_prompt_history_dedup(&mut normalized, &entry);
    }

    if normalized.len() > max_entries {
        let excess = normalized.len() - max_entries;

        normalized.drain(0..excess);
    }

    normalized
}

#[cfg(test)]
mod tests {
    use super::{HistoryStepDown, HistoryStepUp, InputHistoryNavigator};

    #[test]
    fn steps_up_and_down_and_restores_stashed_draft() {
        let mut nav: InputHistoryNavigator<String> = InputHistoryNavigator::new(10);

        assert!(!nav.can_step_up());
        assert!(!nav.can_step_down());
        assert!(nav.step_up(|| "draft".to_string()).is_none());

        assert!(nav.record_submitted("first"));
        assert!(nav.record_submitted("second\nline 2"));
        assert!(nav.record_submitted("third"));

        assert!(nav.can_step_up());
        assert!(!nav.can_step_down());

        assert_eq!(
            nav.step_up(|| "unsent draft".to_string()),
            Some(HistoryStepUp {
                text: "third",
                cursor_at_start: false,
            })
        );
        assert!(nav.is_browsing());
        assert!(nav.can_step_up());
        assert!(nav.can_step_down());

        assert_eq!(
            nav.step_up(|| unreachable!("draft must only be captured once")),
            Some(HistoryStepUp {
                text: "second\nline 2",
                cursor_at_start: true,
            })
        );
        assert_eq!(
            nav.step_up(|| unreachable!()),
            Some(HistoryStepUp {
                text: "first",
                cursor_at_start: false,
            })
        );
        assert!(!nav.can_step_up());
        assert!(nav.step_up(|| unreachable!()).is_none());

        assert_eq!(
            nav.step_down(),
            Some(HistoryStepDown::Entry {
                text: "second\nline 2"
            })
        );
        assert_eq!(
            nav.step_down(),
            Some(HistoryStepDown::Entry { text: "third" })
        );
        assert_eq!(
            nav.step_down(),
            Some(HistoryStepDown::RestoreDraft("unsent draft".to_string()))
        );
        assert!(!nav.is_browsing());
        assert!(!nav.can_step_down());
        assert!(nav.can_step_up());
    }

    #[test]
    fn deduplicates_consecutive_entries_ignores_whitespace_and_respects_cap() {
        let mut nav: InputHistoryNavigator<String> = InputHistoryNavigator::new(3);

        assert!(!nav.record_submitted("   \n\t  "));
        assert!(nav.record_submitted("  alpha  "));
        assert!(!nav.record_submitted("alpha"));
        assert!(nav.record_submitted("beta"));
        assert!(nav.record_submitted("alpha"));
        assert!(nav.record_submitted("gamma"));

        assert_eq!(nav.entries(), &["beta", "alpha", "gamma"]);
    }

    #[test]
    fn user_edit_detaches_from_browsing_and_discards_stash() {
        let mut nav: InputHistoryNavigator<String> = InputHistoryNavigator::new(10);

        nav.record_submitted("one");
        nav.record_submitted("two");

        assert!(nav.step_up(|| "draft".to_string()).is_some());
        assert!(nav.on_user_edit());
        assert!(!nav.is_browsing());
        assert!(nav.step_down().is_none());
        assert!(nav.cancel_browsing().is_none());
    }

    #[test]
    fn hydrate_loaded_entries_merges_overlap_and_preserves_cursor() {
        let mut nav: InputHistoryNavigator<String> = InputHistoryNavigator::new(10);

        nav.record_submitted("p3");
        nav.record_submitted("p4");

        // User stepped up onto "p3" before async DB read returned ["p1", "p2", "p3"].
        assert_eq!(
            nav.step_up(|| "draft".to_string()),
            Some(HistoryStepUp {
                text: "p4",
                cursor_at_start: false,
            })
        );
        assert_eq!(
            nav.step_up(|| unreachable!()),
            Some(HistoryStepUp {
                text: "p3",
                cursor_at_start: false,
            })
        );

        nav.hydrate_loaded_entries(vec!["p1".to_string(), "p2".to_string(), "p3".to_string()]);

        assert_eq!(nav.entries(), &["p1", "p2", "p3", "p4"]);
        assert!(nav.can_step_up());
        assert_eq!(
            nav.step_up(|| unreachable!()),
            Some(HistoryStepUp {
                text: "p2",
                cursor_at_start: false,
            })
        );
        assert_eq!(nav.step_down(), Some(HistoryStepDown::Entry { text: "p3" }));
        assert_eq!(nav.step_down(), Some(HistoryStepDown::Entry { text: "p4" }));
        assert_eq!(
            nav.step_down(),
            Some(HistoryStepDown::RestoreDraft("draft".to_string()))
        );
    }

    #[test]
    fn hydrate_loaded_entries_adopts_superset_from_external_or_remote_updates() {
        let mut nav: InputHistoryNavigator<String> = InputHistoryNavigator::new(10);

        nav.reset_with_entries(vec!["p1".to_string()]);

        assert_eq!(
            nav.step_up(|| "draft".to_string()),
            Some(HistoryStepUp {
                text: "p1",
                cursor_at_start: false,
            })
        );

        nav.hydrate_loaded_entries(vec!["p1".to_string(), "p2".to_string()]);

        assert_eq!(nav.entries(), &["p1", "p2"]);
        assert_eq!(nav.step_down(), Some(HistoryStepDown::Entry { text: "p2" }));
        assert_eq!(
            nav.step_down(),
            Some(HistoryStepDown::RestoreDraft("draft".to_string()))
        );
    }
}
