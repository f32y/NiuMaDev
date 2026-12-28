//! Cached row indexing and lifecycle/query filtering for `WorkspaceHistoryDialog`.

use gpui::{App, SharedString};
use nmd_chat_ui::{ProviderLogo, chat_lifecycle_badge_label};
use nmd_i18n::{ResolvedLocale, UiLocale};
use nmd_protocol::workspace::ChatLifecycle;
use nmd_ui::tokens_match_any;

use crate::app_state::display_chat_title;
use crate::views::picker_helpers::resolve_chat_provider_meta;
use crate::views::workspace_history_dialog::{HistoryDialogMode, WorkspaceHistoryDialog};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum HistoryFilter {
    #[default]
    All,
    Open,
    Closed,
    Archived,
}

impl HistoryFilter {
    pub(super) fn matches(self, lifecycle: ChatLifecycle) -> bool {
        match self {
            Self::All => true,
            Self::Open => lifecycle == ChatLifecycle::Open,
            Self::Closed => lifecycle == ChatLifecycle::Closed,
            Self::Archived => lifecycle == ChatLifecycle::Archived,
        }
    }
}

pub(super) struct IndexedHistoryRow {
    pub(super) lifecycle: ChatLifecycle,
    pub(super) is_active: bool,
    pub(super) display_title: SharedString,
    pub(super) title_lower: String,
    pub(super) provider_name: SharedString,
    pub(super) provider_name_lower: String,
    pub(super) provider_logo: Option<ProviderLogo>,
    pub(super) provider_accent: Option<String>,
}

pub(super) type HistoryFilterKey = (u64, u64, ResolvedLocale, HistoryFilter);

pub(super) struct IndexedHistoryCache {
    pub(super) records_rev: u64,
    pub(super) providers_rev: u64,
    pub(super) locale: ResolvedLocale,
    pub(super) rows: Vec<IndexedHistoryRow>,
}

pub(super) fn filter_history_rows(
    mode: HistoryDialogMode,
    filter: HistoryFilter,
    indexed_rows: &[IndexedHistoryRow],
    tokens: &[String],
    cx: &App,
) -> Vec<usize> {
    match mode {
        HistoryDialogMode::ProjectHistory => indexed_rows
            .iter()
            .enumerate()
            .filter(|(_, row)| filter.matches(row.lifecycle))
            .filter(|(_, row)| {
                tokens.is_empty()
                    || tokens_match_any(&[&row.title_lower, &row.provider_name_lower], tokens)
            })
            .map(|(idx, _)| idx)
            .collect(),
        HistoryDialogMode::ResumeSession => {
            if tokens.is_empty() {
                return (0..indexed_rows.len()).collect();
            }

            // Precompute the 4 lifecycle status badge strings once per query change.
            let active_lower =
                chat_lifecycle_badge_label(ChatLifecycle::Open, true, cx).to_ascii_lowercase();
            let open_lower =
                chat_lifecycle_badge_label(ChatLifecycle::Open, false, cx).to_ascii_lowercase();
            let closed_lower =
                chat_lifecycle_badge_label(ChatLifecycle::Closed, false, cx).to_ascii_lowercase();
            let archived_lower =
                chat_lifecycle_badge_label(ChatLifecycle::Archived, false, cx).to_ascii_lowercase();

            indexed_rows
                .iter()
                .enumerate()
                .filter(|(_, row)| {
                    let status = match (row.lifecycle, row.is_active) {
                        (_, true) => active_lower.as_str(),
                        (ChatLifecycle::Open, false) => open_lower.as_str(),
                        (ChatLifecycle::Closed, false) => closed_lower.as_str(),
                        (ChatLifecycle::Archived, false) => archived_lower.as_str(),
                    };

                    tokens_match_any(
                        &[&row.title_lower, &row.provider_name_lower, status],
                        tokens,
                    )
                })
                .map(|(idx, _)| idx)
                .collect()
        }
    }
}

impl WorkspaceHistoryDialog {
    pub(super) fn build_indexed_rows(&self, cx: &App) -> Vec<IndexedHistoryRow> {
        let store_ref = self.store.read(cx);
        let active_chat_id = store_ref.active_chat_id();

        self.records
            .iter()
            .map(|record| {
                let display_title = display_chat_title(record.effective_title(), cx);
                let title_lower = display_title.to_ascii_lowercase();

                let (provider_name, provider_logo, provider_accent) = resolve_chat_provider_meta(
                    store_ref,
                    record.provider_id.as_ref(),
                    record.provider_type,
                );
                let provider_name_lower = provider_name.to_ascii_lowercase();

                IndexedHistoryRow {
                    lifecycle: record.lifecycle,
                    is_active: active_chat_id == Some(&record.chat_id),
                    display_title,
                    title_lower,
                    provider_name: SharedString::from(provider_name),
                    provider_name_lower,
                    provider_logo,
                    provider_accent,
                }
            })
            .collect()
    }

    pub(super) fn ensure_indexed_rows(&mut self, cx: &App) -> HistoryFilterKey {
        let providers_rev = self.store.read(cx).providers_revision();
        let locale = cx.global::<UiLocale>().0;
        let key = (self.records_rev, providers_rev, locale, self.filter);

        let valid = self.indexed_cache.as_ref().is_some_and(|cache| {
            cache.records_rev == self.records_rev
                && cache.providers_rev == providers_rev
                && cache.locale == locale
        });

        if valid {
            return key;
        }

        let rows = self.build_indexed_rows(cx);

        self.indexed_cache = Some(IndexedHistoryCache {
            records_rev: self.records_rev,
            providers_rev,
            locale,
            rows,
        });

        self.filtered_cache.invalidate();

        key
    }

    pub(super) fn ensure_filtered_indices(&mut self, cx: &App) -> &[usize] {
        let key = self.ensure_indexed_rows(cx);

        let indexed_rows = &self
            .indexed_cache
            .as_ref()
            .expect("indexed cache populated above")
            .rows;

        let mode = self.mode;
        let filter = self.filter;

        self.filtered_cache
            .get_or_compute(key, &self.query, |tokens| {
                (
                    filter_history_rows(mode, filter, indexed_rows, tokens, cx),
                    (),
                )
            })
            .0
    }
}
