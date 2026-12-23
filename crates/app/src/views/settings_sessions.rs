//! Master-detail External Sessions settings panel for discovering, previewing, and importing
//! conversations from Claude Code, Codex, Antigravity, and ACP/DSH harnesses.

use std::collections::{HashMap, HashSet};

use gpui::{
    AnyElement, App, AppContext, ClickEvent, Context, Entity, FontWeight, InteractiveElement,
    IntoElement, MouseButton, ParentElement, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Window, div, px,
};
use nmd_base::id::{ExternalChatId, ProviderId, WorkspaceId};
use nmd_chat::drivers::does_backend_require_cwd_match;
use nmd_chat::external_sessions::DEFAULT_PREVIEW_MAX_MESSAGES;
use nmd_chat_ui::ProviderIcon;
use nmd_i18n::{UiLocale, tr};
use nmd_protocol::provider::ProviderKind;
use nmd_protocol::workspace::{
    ChatLifecycle, ExternalChatCandidate, ExternalChatPreview, ExternalChatPreviewRole,
    ExternalChatSource,
};
use nmd_storage::provider::ProviderConfig;
use nmd_storage::records::WorkspaceConfig;
use nmd_ui::{
    ActiveTheme, Badge, Button, Checkbox, Disableable, Divider, Icon, IconName,
    OVERLAY_PRIORITY_DIALOG, Scrollbar, Select, SelectAlign, SelectOption, Spinner, TextInputEvent,
    TextInputView, Theme, ToastTone, ToggleSwitch, UiSize, UiTone,
};

use super::ShellOverlayState;
use crate::app_runtime::now_ms;
use crate::app_state::{AppState, format_relative_time};
use crate::utils::resolve_provider_logo;

const SESSIONS_SELECT_PRIORITY: usize = OVERLAY_PRIORITY_DIALOG + 5;
const MAX_PREVIEW_CACHE: usize = 30;

type CandidateKey = (ProviderKind, ExternalChatId);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum SourceFilter {
    #[default]
    All,
    Antigravity,
    Claude,
    Codex,
    Acp,
}

impl SourceFilter {
    fn matches(self, candidate: &ExternalChatCandidate) -> bool {
        match self {
            Self::All => true,
            Self::Antigravity => candidate.source == ExternalChatSource::Antigravity,
            Self::Claude => candidate.source == ExternalChatSource::Claude,
            Self::Codex => candidate.source == ExternalChatSource::Codex,
            Self::Acp => candidate.source == ExternalChatSource::Acp,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OpenSessionsSelect {
    Workspace,
    Provider,
}

struct CandidateSearchText {
    title_lower: String,
    id_lower: String,
    backend_lower: String,
    cwd_lower: String,
    snippet_lower: String,
}

impl CandidateSearchText {
    fn from_candidate(candidate: &ExternalChatCandidate) -> Self {
        Self {
            title_lower: candidate.title.to_ascii_lowercase(),
            id_lower: candidate.external_chat_id.as_str().to_ascii_lowercase(),
            backend_lower: candidate.backend_id.to_ascii_lowercase(),
            cwd_lower: candidate
                .cwd
                .as_deref()
                .unwrap_or_default()
                .to_ascii_lowercase(),
            snippet_lower: candidate
                .preview_snippet
                .as_deref()
                .unwrap_or_default()
                .to_ascii_lowercase(),
        }
    }

    fn matches_all(&self, tokens: &[String]) -> bool {
        tokens.iter().all(|tok| {
            self.title_lower.contains(tok)
                || self.id_lower.contains(tok)
                || self.backend_lower.contains(tok)
                || self.cwd_lower.contains(tok)
                || self.snippet_lower.contains(tok)
        })
    }
}

struct FilteredSessionsCache {
    candidates_rev: u64,
    providers_rev: u64,
    query: String,
    source_filter: SourceFilter,
    show_all_folders: bool,
    filtered_indices: Vec<usize>,
    source_counts: [usize; 5],
    has_provider_by_kind: [bool; 5],
    importable_all_count: usize,
}

pub(crate) struct ExternalSessionsSettingsPanel {
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    target_workspace_id: Option<WorkspaceId>,
    search_input: Entity<TextInputView>,
    query: String,
    source_filter: SourceFilter,
    show_all_folders: bool,
    candidates: Vec<ExternalChatCandidate>,
    candidate_search_index: Vec<CandidateSearchText>,
    candidates_rev: u64,
    filtered_cache: Option<FilteredSessionsCache>,
    scanning: bool,
    syncing_remote: bool,
    importing: bool,
    scan_generation: u64,
    selected_key: Option<CandidateKey>,
    checked_keys: HashSet<CandidateKey>,
    last_checked_anchor: Option<usize>,
    preview_cache: HashMap<CandidateKey, ExternalChatPreview>,
    preview_loading_key: Option<CandidateKey>,
    chosen_provider_by_kind: [Option<ProviderId>; 5],
    tombstone_count: u64,
    tombstone_refresh_gen: u64,
    open_select: Option<OpenSessionsSelect>,
    list_scroll: ScrollHandle,
    preview_scroll: ScrollHandle,
    _subscriptions: Vec<Subscription>,
}

const fn provider_kind_index(kind: ProviderKind) -> usize {
    match kind {
        ProviderKind::Antigravity => 0,
        ProviderKind::Claude => 1,
        ProviderKind::Codex => 2,
        ProviderKind::Dsh => 3,
        ProviderKind::Acp => 4,
    }
}

impl ExternalSessionsSettingsPanel {
    pub fn new(
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let initial_workspace_id = {
            let store_ref = store.read(cx);

            store_ref
                .active_workspace_id()
                .cloned()
                .or_else(|| store_ref.workspaces().first().map(|ws| ws.id.clone()))
        };

        let search_input = cx.new(|cx| {
            TextInputView::new(cx)
                .search()
                .placeholder(tr!(cx, "external_sessions.search_placeholder"))
        });

        let search_sub = cx.subscribe(&search_input, |this, _input, event, cx| match event {
            TextInputEvent::Changed(value) => {
                this.query = value.to_string();
                this.last_checked_anchor = None;

                cx.notify();
            }
            TextInputEvent::Submit(_) | TextInputEvent::Escape => {}
        });

        let mut last_catalog_revs = {
            let s = store.read(cx);

            (s.chats_catalog_revision(), s.settings_revision())
        };

        let store_sub = cx.observe(&store, move |this, store, cx| {
            if !this
                .overlays
                .read(cx)
                .is_settings_section_active(super::settings_dialog::SettingsSection::Sessions)
            {
                return;
            }

            let store_ref = store.read(cx);

            let revs = (
                store_ref.chats_catalog_revision(),
                store_ref.settings_revision(),
            );

            if revs == last_catalog_revs {
                return;
            }

            last_catalog_revs = revs;

            if this
                .target_workspace_id
                .as_ref()
                .is_none_or(|id| !store_ref.workspaces().iter().any(|ws| &ws.id == id))
            {
                this.target_workspace_id = store_ref
                    .active_workspace_id()
                    .cloned()
                    .or_else(|| store_ref.workspaces().first().map(|ws| ws.id.clone()));
            }

            this.refresh_tombstone_count_async(cx);

            cx.notify();
        });

        let theme_sub = cx.observe_global::<Theme>(|this, cx| {
            if this
                .overlays
                .read(cx)
                .is_settings_section_active(super::settings_dialog::SettingsSection::Sessions)
            {
                cx.notify();
            }
        });

        let search_for_locale = search_input.clone();

        let locale_sub = cx.observe_global::<UiLocale>(move |this, cx| {
            if !this
                .overlays
                .read(cx)
                .is_settings_section_active(super::settings_dialog::SettingsSection::Sessions)
            {
                return;
            }

            let placeholder = tr!(cx, "external_sessions.search_placeholder");

            search_for_locale.update(cx, |input, cx| {
                input.set_placeholder(placeholder, cx);
            });

            cx.notify();
        });

        Self {
            store,
            overlays,
            target_workspace_id: initial_workspace_id,
            search_input,
            query: String::new(),
            source_filter: SourceFilter::All,
            show_all_folders: false,
            candidates: Vec::new(),
            candidate_search_index: Vec::new(),
            candidates_rev: 0,
            filtered_cache: None,
            scanning: false,
            syncing_remote: false,
            importing: false,
            scan_generation: 0,
            selected_key: None,
            checked_keys: HashSet::new(),
            last_checked_anchor: None,
            preview_cache: HashMap::new(),
            preview_loading_key: None,
            chosen_provider_by_kind: Default::default(),
            tombstone_count: 0,
            tombstone_refresh_gen: 0,
            open_select: None,
            list_scroll: ScrollHandle::new(),
            preview_scroll: ScrollHandle::new(),
            _subscriptions: vec![search_sub, store_sub, theme_sub, locale_sub],
        }
    }

    fn refresh_tombstone_count_async(&mut self, cx: &mut Context<Self>) {
        self.tombstone_refresh_gen = self.tombstone_refresh_gen.wrapping_add(1);

        let generation = self.tombstone_refresh_gen;
        let bridge = self.store.read(cx).runtime().clone();

        cx.spawn(async move |this, cx| {
            let count = bridge.deleted_tombstone_count().await;

            let _ = this.update(cx, |this, cx| {
                if this.tombstone_refresh_gen == generation && this.tombstone_count != count {
                    this.tombstone_count = count;

                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Refresh on entry, or when an already visible panel changes workspace.
    pub fn activate(
        &mut self,
        workspace_id: Option<WorkspaceId>,
        entering: bool,
        cx: &mut Context<Self>,
    ) {
        let resolved_ws = {
            let store_ref = self.store.read(cx);

            workspace_id
                .filter(|id| store_ref.workspaces().iter().any(|ws| &ws.id == id))
                .or_else(|| store_ref.active_workspace_id().cloned())
                .or_else(|| store_ref.workspaces().first().map(|ws| ws.id.clone()))
        };

        if !entering && self.target_workspace_id == resolved_ws {
            self.close_popovers(cx);

            return;
        }

        if entering {
            let placeholder = tr!(cx, "external_sessions.search_placeholder");

            self.search_input.update(cx, |input, cx| {
                input.set_placeholder(placeholder, cx);
            });
        }

        self.target_workspace_id = resolved_ws;
        self.open_select = None;

        self.trigger_disk_scan(cx);
    }

    pub fn close_popovers(&mut self, cx: &mut Context<Self>) {
        if self.open_select.take().is_some() {
            cx.notify();
        }
    }

    fn current_workspace(&self, cx: &App) -> Option<WorkspaceConfig> {
        let store_ref = self.store.read(cx);

        self.target_workspace_id
            .as_ref()
            .and_then(|id| store_ref.workspaces().iter().find(|ws| &ws.id == id))
            .or_else(|| store_ref.workspaces().first())
            .cloned()
    }

    fn set_candidates(&mut self, next: Vec<ExternalChatCandidate>) {
        self.candidate_search_index = next
            .iter()
            .map(CandidateSearchText::from_candidate)
            .collect();

        self.candidates = next;
        self.candidates_rev = self.candidates_rev.wrapping_add(1);
        self.filtered_cache = None;
    }

    fn trigger_disk_scan(&mut self, cx: &mut Context<Self>) {
        self.refresh_tombstone_count_async(cx);

        let Some(workspace) = self.current_workspace(cx) else {
            self.set_candidates(Vec::new());

            self.selected_key = None;

            self.checked_keys.clear();

            self.scanning = false;

            cx.notify();

            return;
        };

        let (bridge, providers) = {
            let store_ref = self.store.read(cx);

            (store_ref.runtime().clone(), store_ref.providers().to_vec())
        };

        self.scan_generation = self.scan_generation.wrapping_add(1);

        let generation = self.scan_generation;

        self.scanning = true;

        cx.notify();

        let weak_self = cx.weak_entity();

        bridge.scan_external_chats_disk(workspace, providers, cx, move |candidates, async_cx| {
            let _ = weak_self.update(async_cx, |this, cx| {
                if this.scan_generation != generation {
                    return;
                }

                this.scanning = false;

                this.set_candidates(candidates);

                this.refresh_tombstone_count_async(cx);
                this.prune_selection_state(cx);

                cx.notify();
            });
        });
    }

    fn trigger_remote_sync(&mut self, cx: &mut Context<Self>) {
        if self.syncing_remote {
            return;
        }

        let Some(workspace) = self.current_workspace(cx) else {
            return;
        };

        let (bridge, providers) = {
            let store_ref = self.store.read(cx);

            (store_ref.runtime().clone(), store_ref.providers().to_vec())
        };

        let generation = self.scan_generation;
        let current = self.candidates.clone();

        self.syncing_remote = true;

        cx.notify();

        let weak_self = cx.weak_entity();

        bridge.sync_remote_external_chats(
            workspace,
            providers,
            current,
            cx,
            move |merged, async_cx| {
                let _ = weak_self.update(async_cx, |this, cx| {
                    this.syncing_remote = false;

                    if this.scan_generation != generation {
                        cx.notify();

                        return;
                    }

                    this.set_candidates(merged);

                    this.prune_selection_state(cx);

                    cx.notify();
                });
            },
        );
    }

    fn prune_selection_state(&mut self, cx: &mut Context<Self>) {
        let valid_keys: HashSet<CandidateKey> = self.candidates.iter().map(candidate_key).collect();

        self.checked_keys.retain(|key| valid_keys.contains(key));

        self.ensure_filtered_cache(cx);

        let filtered_indices = &self
            .filtered_cache
            .as_ref()
            .expect("filtered cache populated above")
            .filtered_indices;

        if self.selected_key.as_ref().is_none_or(|key| {
            !filtered_indices
                .iter()
                .any(|&idx| &candidate_key(&self.candidates[idx]) == key)
        }) {
            self.selected_key = filtered_indices
                .first()
                .map(|&idx| candidate_key(&self.candidates[idx]));
        }

        if let Some(key) = self.selected_key.clone() {
            self.ensure_preview_loaded(&key, cx);
        }
    }

    fn ensure_filtered_cache(&mut self, cx: &App) -> &FilteredSessionsCache {
        let store = self.store.read(cx);
        let providers_rev = store.providers_revision();

        let valid = self.filtered_cache.as_ref().is_some_and(|cache| {
            cache.candidates_rev == self.candidates_rev
                && cache.providers_rev == providers_rev
                && cache.source_filter == self.source_filter
                && cache.show_all_folders == self.show_all_folders
                && cache.query == self.query
        });

        if !valid {
            let mut has_provider_by_kind = [false; 5];

            for provider in store.providers() {
                if provider.enabled {
                    has_provider_by_kind[provider_kind_index(provider.kind())] = true;
                }
            }

            let tokens: Vec<String> = self
                .query
                .split_whitespace()
                .map(str::to_ascii_lowercase)
                .collect();

            let mut source_counts = [0usize; 5];
            let mut filtered_indices = Vec::new();
            let mut importable_all_count = 0usize;

            for (idx, candidate) in self.candidates.iter().enumerate() {
                if !self.show_all_folders && !candidate.cwd_matches_workspace {
                    continue;
                }

                source_counts[0] += 1;

                match candidate.source {
                    ExternalChatSource::Antigravity => source_counts[1] += 1,
                    ExternalChatSource::Claude => source_counts[2] += 1,
                    ExternalChatSource::Codex => source_counts[3] += 1,
                    ExternalChatSource::Acp => source_counts[4] += 1,
                }

                if !self.source_filter.matches(candidate) {
                    continue;
                }

                if !tokens.is_empty() && !self.candidate_search_index[idx].matches_all(&tokens) {
                    continue;
                }

                if candidate.cwd_matches_workspace
                    && !candidate.was_deleted
                    && !candidate.already_imported
                    && has_provider_by_kind[provider_kind_index(candidate.provider_kind)]
                {
                    importable_all_count += 1;
                }

                filtered_indices.push(idx);
            }

            self.filtered_cache = Some(FilteredSessionsCache {
                candidates_rev: self.candidates_rev,
                providers_rev,
                query: self.query.clone(),
                source_filter: self.source_filter,
                show_all_folders: self.show_all_folders,
                filtered_indices,
                source_counts,
                has_provider_by_kind,
                importable_all_count,
            });
        }

        self.filtered_cache
            .as_ref()
            .expect("filtered cache populated above")
    }

    fn ensure_preview_loaded(&mut self, key: &CandidateKey, cx: &mut Context<Self>) -> bool {
        if self.preview_cache.contains_key(key) || self.preview_loading_key.as_ref() == Some(key) {
            return false;
        }

        let Some(candidate) = self
            .candidates
            .iter()
            .find(|c| &candidate_key(c) == key)
            .cloned()
        else {
            return false;
        };

        let Some(file_path) = candidate.file_path.clone() else {
            return false;
        };

        self.preview_loading_key = Some(key.clone());

        let bridge = self.store.read(cx).runtime().clone();
        let weak_self = cx.weak_entity();
        let target_key = key.clone();

        bridge.preview_external_chat(
            candidate.source,
            candidate.external_chat_id,
            file_path,
            DEFAULT_PREVIEW_MAX_MESSAGES,
            cx,
            move |preview, async_cx| {
                let _ = weak_self.update(async_cx, |this, cx| {
                    if this.preview_loading_key.as_ref() == Some(&target_key) {
                        this.preview_loading_key = None;
                    }

                    if let Some(preview) = preview {
                        if this.preview_cache.len() >= MAX_PREVIEW_CACHE
                            && let Some(first_key) = this.preview_cache.keys().next().cloned()
                        {
                            this.preview_cache.remove(&first_key);
                        }

                        this.preview_cache.insert(target_key, preview);
                    }

                    cx.notify();
                });
            },
        );

        true
    }

    fn matching_providers(
        &self,
        candidate: &ExternalChatCandidate,
        cx: &App,
    ) -> Vec<ProviderConfig> {
        self.store
            .read(cx)
            .providers()
            .iter()
            .filter(|provider| provider.enabled && provider.kind() == candidate.provider_kind)
            .cloned()
            .collect()
    }

    fn resolve_target_provider(
        &self,
        candidate: &ExternalChatCandidate,
        workspace: Option<&WorkspaceConfig>,
        cx: &App,
    ) -> Option<ProviderConfig> {
        let matching = self.matching_providers(candidate, cx);

        if matching.is_empty() {
            return None;
        }

        if let Some(chosen_id) =
            &self.chosen_provider_by_kind[provider_kind_index(candidate.provider_kind)]
            && let Some(found) = matching.iter().find(|p| &p.id == chosen_id)
        {
            return Some(found.clone());
        }

        if let Some(matched_ids) = &candidate.matched_provider_ids {
            for id in matched_ids {
                if let Some(found) = matching.iter().find(|p| &p.id == id) {
                    return Some(found.clone());
                }
            }
        }

        if let Some(ws_default) = workspace.and_then(|ws| ws.default_provider_id.as_ref())
            && let Some(found) = matching.iter().find(|p| &p.id == ws_default)
        {
            return Some(found.clone());
        }

        if let Some(global_default) = self.store.read(cx).default_provider()
            && let Some(found) = matching.iter().find(|p| p.id == global_default.id)
        {
            return Some(found.clone());
        }

        matching.into_iter().next()
    }

    fn select_candidate(&mut self, key: CandidateKey, cx: &mut Context<Self>) {
        let started_preview = self.ensure_preview_loaded(&key, cx);
        let closed_menu = self.open_select.take().is_some();
        let changed = self.selected_key.as_ref() != Some(&key);

        if changed {
            self.selected_key = Some(key);
        }

        if changed || closed_menu || started_preview {
            cx.notify();
        }
    }

    fn toggle_checked_at(&mut self, filtered_idx: usize, shift: bool, cx: &mut Context<Self>) {
        self.ensure_filtered_cache(cx);

        let filtered_indices = &self
            .filtered_cache
            .as_ref()
            .expect("filtered cache populated above")
            .filtered_indices;

        let Some(&target_idx) = filtered_indices.get(filtered_idx) else {
            return;
        };

        let key = candidate_key(&self.candidates[target_idx]);

        if shift && let Some(anchor) = self.last_checked_anchor {
            let start = anchor.min(filtered_idx);

            let end = anchor
                .max(filtered_idx)
                .min(filtered_indices.len().saturating_sub(1));

            let next_checked = !self.checked_keys.contains(&key);

            for &cand_idx in &filtered_indices[start..=end] {
                let entry_key = candidate_key(&self.candidates[cand_idx]);

                if next_checked {
                    self.checked_keys.insert(entry_key);
                } else {
                    self.checked_keys.remove(&entry_key);
                }
            }
        } else if !self.checked_keys.remove(&key) {
            self.checked_keys.insert(key);
        }

        self.last_checked_anchor = Some(filtered_idx);

        cx.notify();
    }

    fn toggle_select_all_filtered(&mut self, cx: &mut Context<Self>) {
        self.ensure_filtered_cache(cx);

        let filtered_indices = &self
            .filtered_cache
            .as_ref()
            .expect("filtered cache populated above")
            .filtered_indices;

        let all_selected = !filtered_indices.is_empty()
            && filtered_indices.iter().all(|&idx| {
                self.checked_keys
                    .contains(&candidate_key(&self.candidates[idx]))
            });

        if all_selected {
            for &idx in filtered_indices {
                self.checked_keys
                    .remove(&candidate_key(&self.candidates[idx]));
            }
        } else {
            for &idx in filtered_indices {
                self.checked_keys
                    .insert(candidate_key(&self.candidates[idx]));
            }
        }

        cx.notify();
    }

    fn run_primary_action(&mut self, candidate: ExternalChatCandidate, cx: &mut Context<Self>) {
        let Some(workspace) = self.current_workspace(cx) else {
            return;
        };

        if candidate.already_imported
            && candidate.has_external_update != Some(true)
            && let Some(chat_id) = candidate.existing_chat_id.clone()
        {
            match candidate.existing_lifecycle {
                Some(ChatLifecycle::Open) => {
                    self.store.update(cx, |store, cx| {
                        store.select_chat(&chat_id, cx);
                    });
                }
                Some(ChatLifecycle::Closed) | Some(ChatLifecycle::Archived) | None => {
                    self.store
                        .update(cx, |store, cx| store.reopen_chat_from_history(&chat_id, cx))
                        .detach();
                }
            }

            self.overlays.update(cx, |overlays, cx| {
                overlays.dismiss_dialogs(cx);
            });

            return;
        }

        let Some(provider) = self.resolve_target_provider(&candidate, Some(&workspace), cx) else {
            return;
        };

        let should_open_after = candidate.already_imported;
        let title_label = candidate.title.clone();
        let bridge = self.store.read(cx).runtime().clone();
        let weak_self = cx.weak_entity();

        self.importing = true;

        cx.notify();

        bridge.import_external_chat(
            workspace,
            provider,
            candidate,
            cx,
            move |result, async_cx| {
                let _ = weak_self.update(async_cx, |this, cx| {
                    this.importing = false;

                    match result {
                        Ok((record, outcome)) => {
                            let chat_id = outcome.chat_id.clone();

                            if should_open_after {
                                this.store.update(cx, |store, cx| {
                                    if record.lifecycle == ChatLifecycle::Open {
                                        store.integrate_imported_chats(vec![record], None, cx);
                                    }

                                    store.reopen_chat_from_history(&chat_id, cx).detach();
                                });
                            } else if record.lifecycle == ChatLifecycle::Open {
                                this.store.update(cx, |store, cx| {
                                    store.integrate_imported_chats(vec![record], None, cx);
                                });
                            }

                            let toast_text = if outcome.already_existed
                                && (should_open_after || outcome.restored_from_lifecycle.is_some())
                            {
                                tr!(cx, "external_sessions.toast_reopened", title = title_label)
                            } else {
                                tr!(cx, "external_sessions.toast_imported", title = title_label)
                            };

                            this.overlays.update(cx, |overlays, cx| {
                                overlays.push_toast(ToastTone::Success, toast_text, None, cx);

                                if should_open_after {
                                    overlays.dismiss_dialogs(cx);
                                }
                            });

                            if !should_open_after {
                                this.trigger_disk_scan(cx);
                            }
                        }
                        Err(err) => {
                            this.overlays.update(cx, |overlays, cx| {
                                overlays.push_toast(
                                    ToastTone::Error,
                                    tr!(cx, "external_sessions.toast_import_failed"),
                                    Some(SharedString::from(err)),
                                    cx,
                                );
                            });

                            cx.notify();
                        }
                    }
                });
            },
        );
    }

    fn run_batch_import(&mut self, use_checked: bool, cx: &mut Context<Self>) {
        if self.importing {
            return;
        }

        let Some(workspace) = self.current_workspace(cx) else {
            return;
        };

        let targets: Vec<ExternalChatCandidate> = if use_checked {
            self.candidates
                .iter()
                .filter(|c| self.checked_keys.contains(&candidate_key(c)))
                .cloned()
                .collect()
        } else {
            self.ensure_filtered_cache(cx);

            let filtered_indices = &self
                .filtered_cache
                .as_ref()
                .expect("filtered cache populated above")
                .filtered_indices;

            filtered_indices
                .iter()
                .map(|&idx| &self.candidates[idx])
                .filter(|c| c.cwd_matches_workspace && !c.was_deleted && !c.already_imported)
                .cloned()
                .collect()
        };

        let mut batch_items = Vec::new();

        for candidate in targets {
            if let Some(provider) = self.resolve_target_provider(&candidate, Some(&workspace), cx) {
                batch_items.push((provider, candidate));
            }
        }

        if batch_items.is_empty() {
            return;
        }

        let bridge = self.store.read(cx).runtime().clone();
        let weak_self = cx.weak_entity();

        self.importing = true;

        cx.notify();

        bridge.import_external_chats_batch(
            workspace,
            batch_items,
            cx,
            move |records, summary, async_cx| {
                let _ = weak_self.update(async_cx, |this, cx| {
                    this.importing = false;

                    let failed_ids: HashSet<ExternalChatId> = summary
                        .failed
                        .iter()
                        .map(|entry| entry.external_chat_id.clone())
                        .collect();

                    this.checked_keys
                        .retain(|(_, external_id)| failed_ids.contains(external_id));

                    let open_records: Vec<_> = records
                        .into_iter()
                        .filter(|record| record.lifecycle == ChatLifecycle::Open)
                        .collect();

                    if !open_records.is_empty() {
                        this.store.update(cx, |store, cx| {
                            store.integrate_imported_chats(open_records, None, cx);
                        });
                    }

                    let imported = summary.imported_chat_ids.len();
                    let reopened = summary.reopened_chat_ids.len();
                    let failed = summary.failed.len();

                    let (tone, message) = if failed > 0 {
                        (
                            ToastTone::Warning,
                            tr!(
                                cx,
                                "external_sessions.toast_batch_partial",
                                imported = imported,
                                reopened = reopened,
                                failed = failed
                            ),
                        )
                    } else {
                        (
                            ToastTone::Success,
                            tr!(
                                cx,
                                "external_sessions.toast_batch_done",
                                imported = imported,
                                reopened = reopened
                            ),
                        )
                    };

                    this.overlays.update(cx, |overlays, cx| {
                        overlays.push_toast(tone, message, None, cx);
                    });

                    this.trigger_disk_scan(cx);
                });
            },
        );
    }

    fn clear_tombstones(&mut self, cx: &mut Context<Self>) {
        let bridge = self.store.read(cx).runtime().clone();

        cx.spawn(async move |this, cx| {
            if let Ok(cleared) = bridge.clear_deleted_tombstones().await {
                let _ = this.update(cx, |this, cx| {
                    this.tombstone_count = 0;

                    this.overlays.update(cx, |overlays, cx| {
                        overlays.push_toast(
                            ToastTone::Success,
                            tr!(cx, "external_sessions.tombstones_cleared", count = cleared),
                            None,
                            cx,
                        );
                    });

                    this.trigger_disk_scan(cx);
                });
            }
        })
        .detach();
    }

    fn render_toolbar(
        &self,
        workspace: Option<&WorkspaceConfig>,
        workspaces: &[WorkspaceConfig],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();

        let ws_options: Vec<SelectOption> = workspaces
            .iter()
            .map(|ws| SelectOption::with_description(ws.name.clone(), ws.root_path.clone()))
            .collect();

        let ws_idx = workspace
            .and_then(|active| workspaces.iter().position(|ws| ws.id == active.id))
            .unwrap_or(0);

        let workspace_ids: Vec<_> = workspaces.iter().map(|ws| ws.id.clone()).collect();

        let ws_select = Select::new(
            "external-sessions-workspace-select",
            ws_options,
            ws_idx,
            self.open_select == Some(OpenSessionsSelect::Workspace),
        )
        .align(SelectAlign::Left)
        .compact(true)
        .priority(SESSIONS_SELECT_PRIORITY)
        .min_width(px(176.0))
        .on_open_change(cx.listener(|this, &open: &bool, _window, cx| {
            let next = open.then_some(OpenSessionsSelect::Workspace);

            if this.open_select != next {
                this.open_select = next;

                cx.notify();
            }
        }))
        .on_select(cx.listener(move |this, &idx: &usize, _window, cx| {
            if let Some(id) = workspace_ids.get(idx) {
                this.activate(Some(id.clone()), false, cx);
            }
        }));

        let all_folders_cb = div()
            .debug_selector(|| "external-sessions-all-folders-toggle".to_string())
            .child(
                Checkbox::new("external-sessions-all-folders", self.show_all_folders)
                    .label(tr!(cx, "external_sessions.all_folders"))
                    .on_toggle(cx.listener(|this, &checked: &bool, _window, cx| {
                        this.show_all_folders = checked;

                        this.prune_selection_state(cx);

                        cx.notify();
                    })),
            );

        let mut top_row = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .w_full()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .flex_1()
                    .min_w_0()
                    .child(ws_select)
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(160.0))
                            .child(self.search_input.clone()),
                    )
                    .child(all_folders_cb),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .flex_shrink_0()
                    .child(
                        div()
                            .debug_selector(|| "external-sessions-refresh-btn".to_string())
                            .child(
                                Button::new(
                                    "external-sessions-refresh",
                                    tr!(cx, "external_sessions.refresh"),
                                )
                                .size(UiSize::Xs)
                                .outline()
                                .icon(IconName::RefreshCw)
                                .disabled(self.scanning)
                                .on_click(cx.listener(
                                    |this, _ev, _window, cx| {
                                        this.trigger_disk_scan(cx);
                                    },
                                )),
                            ),
                    )
                    .child(
                        div()
                            .debug_selector(|| "external-sessions-sync-remote-btn".to_string())
                            .child(
                                Button::new(
                                    "external-sessions-sync-remote",
                                    if self.syncing_remote {
                                        tr!(cx, "external_sessions.syncing_remote")
                                    } else {
                                        tr!(cx, "external_sessions.sync_remote")
                                    },
                                )
                                .size(UiSize::Xs)
                                .outline()
                                .icon(IconName::Globe)
                                .disabled(self.syncing_remote)
                                .on_click(cx.listener(
                                    |this, _ev, _window, cx| {
                                        this.trigger_remote_sync(cx);
                                    },
                                )),
                            ),
                    ),
            );

        if self.tombstone_count > 0 {
            top_row = top_row.child(
                div()
                    .debug_selector(|| "external-sessions-clear-deleted-btn".to_string())
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .flex_shrink_0()
                    .child(
                        Button::new(
                            "external-sessions-clear-tombstones",
                            tr!(cx, "external_sessions.clear_tombstones"),
                        )
                        .size(UiSize::Xs)
                        .ghost()
                        .icon(IconName::Trash)
                        .on_click(cx.listener(|this, _ev, _window, cx| {
                            this.clear_tombstones(cx);
                        })),
                    ),
            );
        }

        let monitor_external_sessions = self
            .store
            .read(cx)
            .preferences()
            .monitor_external_session_changes;

        let store_monitor = self.store.clone();

        let monitor_row = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .w_full()
            .pt(px(6.0))
            .border_t_1()
            .border_color(theme.border_subtle)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .min_w_0()
                    .flex_1()
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.fg_primary)
                            .child(tr!(cx, "settings.monitor_external_session_changes")),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(theme.fg_muted)
                            .child(tr!(cx, "settings.monitor_external_session_changes_desc")),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .debug_selector(|| "external-sessions-monitor-toggle".to_string())
                    .child(
                        ToggleSwitch::new(
                            "external-sessions-monitor-toggle",
                            monitor_external_sessions,
                        )
                        .on_toggle(move |&checked, _window, cx| {
                            store_monitor.update(cx, |store, cx| {
                                store.set_monitor_external_session_changes(checked, cx);
                            });
                        }),
                    ),
            );

        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .w_full()
            .px(px(18.0))
            .py(px(12.0))
            .border_b_1()
            .border_color(theme.border_subtle)
            .child(top_row)
            .child(monitor_row)
            .into_any_element()
    }

    fn render_filter_strip(
        &self,
        cache: &FilteredSessionsCache,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let [count_all, count_ag, count_claude, count_codex, count_acp] = cache.source_counts;

        let pills: Vec<(SourceFilter, SharedString, usize)> = vec![
            (
                SourceFilter::All,
                tr!(cx, "external_sessions.filter_all"),
                count_all,
            ),
            (
                SourceFilter::Antigravity,
                tr!(cx, "external_sessions.filter_antigravity"),
                count_ag,
            ),
            (
                SourceFilter::Claude,
                tr!(cx, "external_sessions.filter_claude"),
                count_claude,
            ),
            (
                SourceFilter::Codex,
                tr!(cx, "external_sessions.filter_codex"),
                count_codex,
            ),
            (
                SourceFilter::Acp,
                tr!(cx, "external_sessions.filter_acp"),
                count_acp,
            ),
        ];

        let mut pill_row = div().flex().items_center().gap(px(4.0)).flex_wrap();

        for (filter, label, count) in pills {
            if filter == SourceFilter::Acp && count == 0 && self.source_filter != SourceFilter::Acp
            {
                continue;
            }

            let active = self.source_filter == filter;

            let bg = if active {
                theme.accent_soft
            } else {
                theme.bg_control
            };

            let fg = if active {
                theme.accent
            } else {
                theme.fg_secondary
            };

            pill_row = pill_row.child(
                div()
                    .id(SharedString::from(format!("ext-filter-{filter:?}")))
                    .flex()
                    .items_center()
                    .gap(px(5.0))
                    .px(px(9.0))
                    .py(px(4.0))
                    .rounded(px(999.0))
                    .bg(bg)
                    .text_size(px(11.5))
                    .font_weight(if active {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .text_color(fg)
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                        if this.source_filter != filter {
                            this.source_filter = filter;

                            this.prune_selection_state(cx);

                            cx.notify();
                        }
                    }))
                    .child(label)
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(if active { theme.accent } else { theme.fg_muted })
                            .child(count.to_string()),
                    ),
            );
        }

        let all_checked = !cache.filtered_indices.is_empty()
            && cache.filtered_indices.iter().all(|&idx| {
                self.checked_keys
                    .contains(&candidate_key(&self.candidates[idx]))
            });

        let checked_count = self.checked_keys.len();
        let importable_all_count = cache.importable_all_count;

        let bulk_spec = if checked_count > 0 {
            Some((
                "external-sessions-import-selected-btn",
                "external-sessions-import-selected",
                tr!(
                    cx,
                    "external_sessions.import_selected",
                    count = checked_count
                ),
                true,
            ))
        } else if importable_all_count > 0 {
            Some((
                "external-sessions-import-all-btn",
                "external-sessions-import-all",
                tr!(
                    cx,
                    "external_sessions.import_all",
                    count = importable_all_count
                ),
                false,
            ))
        } else {
            None
        };

        let bulk_button: Option<AnyElement> =
            bulk_spec.map(|(selector, btn_id, idle_label, selected_only)| {
                let label = if self.importing {
                    tr!(cx, "external_sessions.importing")
                } else {
                    idle_label
                };

                let btn = Button::new(btn_id, label)
                    .size(UiSize::Xs)
                    .disabled(self.importing)
                    .debug_selector(move || selector.to_string())
                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                        this.run_batch_import(selected_only, cx);
                    }));

                if selected_only {
                    btn.primary().into_any_element()
                } else {
                    btn.secondary().into_any_element()
                }
            });

        let mut right = div()
            .flex()
            .items_center()
            .gap(px(10.0))
            .flex_shrink_0()
            .child(
                Checkbox::new("external-sessions-select-all", all_checked)
                    .label(tr!(cx, "external_sessions.select_all"))
                    .disabled(cache.filtered_indices.is_empty())
                    .on_toggle(cx.listener(|this, _checked, _window, cx| {
                        this.toggle_select_all_filtered(cx);
                    })),
            );

        if let Some(btn) = bulk_button {
            right = right.child(btn);
        }

        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .w_full()
            .px(px(18.0))
            .py(px(8.0))
            .border_b_1()
            .border_color(theme.border_subtle)
            .child(pill_row)
            .child(right)
            .into_any_element()
    }

    fn render_candidate_list(
        &self,
        cache: &FilteredSessionsCache,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let current_ms = now_ms();

        let mut list = div().flex().flex_col().gap(px(4.0)).p(px(10.0)).w_full();

        if self.scanning && cache.filtered_indices.is_empty() {
            list = list.child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap(px(8.0))
                    .py(px(48.0))
                    .text_size(px(12.5))
                    .text_color(theme.fg_muted)
                    .child(Spinner::new().size(px(14.0)))
                    .child(tr!(cx, "external_sessions.scanning")),
            );
        } else if cache.filtered_indices.is_empty() {
            list = list.child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(6.0))
                    .py(px(48.0))
                    .px(px(16.0))
                    .child(
                        div()
                            .text_size(px(13.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.fg_secondary)
                            .child(tr!(cx, "external_sessions.empty")),
                    )
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(theme.fg_muted)
                            .child(tr!(cx, "external_sessions.empty_hint")),
                    ),
            );
        } else {
            let hover_bg = theme.bg_control;

            for (idx, &cand_idx) in cache.filtered_indices.iter().enumerate() {
                let candidate = &self.candidates[cand_idx];
                let key = candidate_key(candidate);
                let is_selected = self.selected_key.as_ref() == Some(&key);
                let is_checked = self.checked_keys.contains(&key);

                let has_provider =
                    cache.has_provider_by_kind[provider_kind_index(candidate.provider_kind)];

                let logo = resolve_provider_logo(
                    Some(candidate.provider_kind),
                    Some(candidate.provider_kind.as_str()),
                );

                let rel_time = format_relative_time(candidate.updated_at_ms, current_ms);

                let mut badges = div().flex().items_center().gap(px(4.0)).flex_shrink_0();

                if let Some(lifecycle) = candidate.existing_lifecycle {
                    let (label, tone) = match lifecycle {
                        ChatLifecycle::Open => {
                            (tr!(cx, "external_sessions.badge_open"), UiTone::Ok)
                        }
                        ChatLifecycle::Closed => {
                            (tr!(cx, "external_sessions.badge_closed"), UiTone::Neutral)
                        }
                        ChatLifecycle::Archived => {
                            (tr!(cx, "external_sessions.badge_archived"), UiTone::Warn)
                        }
                    };

                    badges = badges.child(Badge::new(label).tone(tone));
                }

                if candidate.has_external_update == Some(true) {
                    badges = badges.child(
                        Badge::new(tr!(cx, "external_sessions.badge_updated")).tone(UiTone::Warn),
                    );
                }

                if candidate.was_deleted && !candidate.already_imported {
                    badges = badges.child(
                        Badge::new(tr!(cx, "external_sessions.badge_deleted")).tone(UiTone::Danger),
                    );
                }

                if !has_provider {
                    badges = badges.child(
                        Badge::new(tr!(cx, "external_sessions.badge_no_provider"))
                            .tone(UiTone::Neutral),
                    );
                }

                let mut meta_row = div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .min_w_0()
                    .overflow_hidden()
                    .text_size(px(11.0))
                    .text_color(theme.fg_muted)
                    .child(rel_time);

                if let Some(count) = candidate.message_count {
                    meta_row = meta_row.child("·").child(tr!(
                        cx,
                        "external_sessions.messages_count",
                        count = count
                    ));
                } else if let Some(size_bytes) = candidate.file_size_bytes {
                    meta_row = meta_row.child("·").child(format_compact_size(size_bytes));
                }

                if let Some(branch) = candidate.git_branch.as_deref() {
                    meta_row = meta_row
                        .child("·")
                        .child(
                            Icon::new(IconName::GitBranch)
                                .size(px(10.5))
                                .color(theme.fg_muted),
                        )
                        .child(branch.to_string());
                }

                let key_for_select = key.clone();

                let mut info_col = div()
                    .flex()
                    .flex_col()
                    .gap(px(3.0))
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(6.0))
                            .min_w_0()
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.fg_primary)
                                    .child(candidate.title.clone()),
                            )
                            .child(badges),
                    )
                    .child(meta_row);

                if !candidate.cwd_matches_workspace
                    && let Some(cwd) = candidate.cwd.as_deref()
                {
                    info_col = info_col.child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(px(10.5))
                            .text_color(theme.fg_muted)
                            .child(cwd.to_string()),
                    );
                }

                let row_bg = if is_selected {
                    theme.accent_soft
                } else {
                    theme.bg_panel
                };

                let border_color = if is_selected {
                    theme.accent
                } else {
                    theme.border_subtle
                };

                let row = div()
                    .id(SharedString::from(format!(
                        "ext-session-row-{}-{}",
                        candidate.provider_kind.as_str(),
                        candidate.external_chat_id.as_str()
                    )))
                    .debug_selector({
                        let id = candidate.external_chat_id.clone();

                        move || format!("external-session-row:{}", id.as_str())
                    })
                    .flex()
                    .items_start()
                    .gap(px(8.0))
                    .w_full()
                    .px(px(10.0))
                    .py(px(8.0))
                    .rounded(px(9.0))
                    .border_1()
                    .border_color(border_color)
                    .bg(row_bg)
                    .cursor_pointer()
                    .hover(move |s| if is_selected { s } else { s.bg(hover_bg) })
                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                        this.select_candidate(key_for_select.clone(), cx);
                    }))
                    .child(
                        div()
                            .id(SharedString::from(format!(
                                "ext-session-cb-wrap-{}-{}",
                                candidate.provider_kind.as_str(),
                                candidate.external_chat_id.as_str()
                            )))
                            .pt(px(2.0))
                            .flex_shrink_0()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(move |this, event: &ClickEvent, _window, cx| {
                                cx.stop_propagation();

                                let shift = event.modifiers().shift;

                                this.toggle_checked_at(idx, shift, cx);
                            }))
                            .child(Checkbox::new(
                                SharedString::from(format!(
                                    "ext-session-cb-{}-{}",
                                    candidate.provider_kind.as_str(),
                                    candidate.external_chat_id.as_str()
                                )),
                                is_checked,
                            )),
                    )
                    .child(
                        div().pt(px(2.0)).flex_shrink_0().child(
                            ProviderIcon::new(logo)
                                .size(px(15.0))
                                .color(theme.fg_secondary),
                        ),
                    )
                    .child(info_col);

                list = list.child(row);
            }
        }

        div()
            .relative()
            .w(px(330.0))
            .flex_shrink_0()
            .h_full()
            .border_r_1()
            .border_color(theme.border_subtle)
            .child(
                div()
                    .id("external-sessions-list-scroll")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.list_scroll)
                    .child(list),
            )
            .child(Scrollbar::vertical(self.list_scroll.clone()))
            .into_any_element()
    }

    fn render_detail_pane(
        &self,
        workspace: Option<&WorkspaceConfig>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();

        let selected = self.selected_key.as_ref().and_then(|key| {
            self.candidates
                .iter()
                .find(|candidate| &candidate_key(candidate) == key)
                .cloned()
        });

        let Some(candidate) = selected else {
            return div()
                .flex_1()
                .h_full()
                .flex()
                .items_center()
                .justify_center()
                .p(px(24.0))
                .text_size(px(12.5))
                .text_color(theme.fg_muted)
                .child(tr!(cx, "external_sessions.preview_placeholder"))
                .into_any_element();
        };

        let key = candidate_key(&candidate);
        let preview = self.preview_cache.get(&key);
        let is_loading_preview = self.preview_loading_key.as_ref() == Some(&key);

        let mut header = div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .px(px(16.0))
            .py(px(12.0))
            .border_b_1()
            .border_color(theme.border_subtle)
            .child(
                div()
                    .text_size(px(13.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.fg_primary)
                    .child(candidate.title.clone()),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .flex_wrap()
                    .text_size(px(11.0))
                    .text_color(theme.fg_muted)
                    .child(Badge::new(candidate.backend_id.clone()).tone(UiTone::Neutral))
                    .child(candidate.external_chat_id.as_str().to_string()),
            );

        if let Some(cwd) = candidate.cwd.as_deref() {
            header = header.child(
                div()
                    .text_size(px(11.0))
                    .text_color(theme.fg_muted)
                    .child(cwd.to_string()),
            );

            if !candidate.cwd_matches_workspace
                && does_backend_require_cwd_match(&candidate.backend_id)
            {
                header = header.child(
                    div()
                        .mt(px(4.0))
                        .px(px(10.0))
                        .py(px(6.0))
                        .rounded(px(7.0))
                        .border_1()
                        .border_color(theme.warn)
                        .bg(theme.bg_control)
                        .text_size(px(11.5))
                        .text_color(theme.warn)
                        .child(tr!(cx, "external_sessions.cwd_mismatch_warning", cwd = cwd)),
                );
            }
        }

        let mut body = div().flex().flex_col().gap(px(8.0)).p(px(14.0)).w_full();

        if is_loading_preview {
            body = body.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .py(px(24.0))
                    .text_size(px(12.0))
                    .text_color(theme.fg_muted)
                    .child(Spinner::new().size(px(13.0)))
                    .child(tr!(cx, "external_sessions.preview_loading")),
            );
        } else if let Some(preview) = preview {
            if preview.truncated {
                let truncated_label = if preview.message_count > preview.messages.len() as u64 {
                    tr!(
                        cx,
                        "external_sessions.preview_truncated",
                        shown = preview.messages.len(),
                        total = preview.message_count
                    )
                } else {
                    tr!(
                        cx,
                        "external_sessions.preview_truncated_more",
                        shown = preview.messages.len()
                    )
                };

                body = body.child(
                    div()
                        .text_size(px(11.0))
                        .text_color(theme.fg_muted)
                        .child(truncated_label),
                );
            }

            for msg in &preview.messages {
                let is_user = msg.role == ExternalChatPreviewRole::User;

                let role_label = if is_user {
                    tr!(cx, "external_sessions.role_user")
                } else {
                    tr!(cx, "external_sessions.role_assistant")
                };

                let bubble_bg = if is_user {
                    theme.accent_soft
                } else {
                    theme.bg_control
                };

                body = body.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(3.0))
                        .px(px(10.0))
                        .py(px(8.0))
                        .rounded(px(8.0))
                        .bg(bubble_bg)
                        .child(
                            div()
                                .text_size(px(10.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(if is_user {
                                    theme.accent
                                } else {
                                    theme.fg_secondary
                                })
                                .child(role_label),
                        )
                        .child(
                            div()
                                .text_size(px(12.0))
                                .text_color(theme.fg_primary)
                                .child(msg.text.clone()),
                        ),
                );
            }
        } else if candidate.file_path.is_none() {
            body = body.child(
                div()
                    .py(px(16.0))
                    .text_size(px(12.0))
                    .text_color(theme.fg_muted)
                    .child(tr!(cx, "external_sessions.preview_unavailable")),
            );
        } else if let Some(snippet) = candidate.preview_snippet.as_deref() {
            body = body.child(
                div()
                    .px(px(10.0))
                    .py(px(8.0))
                    .rounded(px(8.0))
                    .bg(theme.bg_control)
                    .text_size(px(12.0))
                    .text_color(theme.fg_primary)
                    .child(snippet.to_string()),
            );
        }

        let matching = self.matching_providers(&candidate, cx);
        let chosen = self.resolve_target_provider(&candidate, workspace, cx);

        let action_label = if candidate.already_imported {
            if candidate.has_external_update == Some(true) {
                tr!(cx, "external_sessions.action_sync_open")
            } else {
                match candidate.existing_lifecycle {
                    Some(ChatLifecycle::Open) => tr!(cx, "external_sessions.action_open"),
                    Some(ChatLifecycle::Closed) => tr!(cx, "external_sessions.action_reopen"),
                    Some(ChatLifecycle::Archived) => tr!(cx, "external_sessions.action_restore"),
                    None => tr!(cx, "external_sessions.action_open"),
                }
            }
        } else if candidate.was_deleted {
            tr!(cx, "external_sessions.action_reimport")
        } else {
            tr!(cx, "external_sessions.action_import")
        };

        let footer: AnyElement = if matching.is_empty() && !candidate.already_imported {
            let overlays = self.overlays.clone();

            let fallback_provider_id = self
                .store
                .read(cx)
                .providers()
                .first()
                .map(|p| p.id.clone());

            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .px(px(16.0))
                .py(px(10.0))
                .border_t_1()
                .border_color(theme.border_subtle)
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(theme.fg_muted)
                        .child(tr!(cx, "external_sessions.no_matching_provider")),
                )
                .child(
                    Button::new(
                        "external-sessions-open-providers",
                        tr!(cx, "external_sessions.open_provider_settings"),
                    )
                    .size(UiSize::Sm)
                    .outline()
                    .on_click(move |_ev, _window, cx| {
                        if let Some(pid) = fallback_provider_id.clone() {
                            overlays.update(cx, |overlays, cx| {
                                overlays.open_provider_settings(pid, cx);
                            });
                        }
                    }),
                )
                .into_any_element()
        } else {
            let mut left_controls = div().flex().items_center().gap(px(8.0));

            if matching.len() > 1 {
                let provider_options: Vec<SelectOption> = matching
                    .iter()
                    .map(|p| SelectOption::new(p.name.clone()))
                    .collect();

                let selected_idx = chosen
                    .as_ref()
                    .and_then(|c| matching.iter().position(|p| p.id == c.id))
                    .unwrap_or(0);

                let matching_clone = matching.clone();
                let kind = candidate.provider_kind;

                left_controls = left_controls
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(theme.fg_secondary)
                            .child(tr!(cx, "external_sessions.target_provider")),
                    )
                    .child(
                        Select::new(
                            "external-sessions-provider-select",
                            provider_options,
                            selected_idx,
                            self.open_select == Some(OpenSessionsSelect::Provider),
                        )
                        .align(SelectAlign::Left)
                        .open_upward(true)
                        .compact(true)
                        .priority(SESSIONS_SELECT_PRIORITY)
                        .min_width(px(150.0))
                        .on_open_change(cx.listener(|this, &open: &bool, _window, cx| {
                            let next = open.then_some(OpenSessionsSelect::Provider);

                            if this.open_select != next {
                                this.open_select = next;

                                cx.notify();
                            }
                        }))
                        .on_select(cx.listener(
                            move |this, &idx: &usize, _window, _cx| {
                                if let Some(provider) = matching_clone.get(idx) {
                                    this.chosen_provider_by_kind[provider_kind_index(kind)] =
                                        Some(provider.id.clone());
                                }
                            },
                        )),
                    );
            } else if let Some(provider) = chosen.as_ref() {
                left_controls = left_controls.child(
                    div()
                        .text_size(px(11.5))
                        .text_color(theme.fg_muted)
                        .child(provider.name.clone()),
                );
            }

            let candidate_for_action = candidate.clone();

            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .px(px(16.0))
                .py(px(10.0))
                .border_t_1()
                .border_color(theme.border_subtle)
                .child(left_controls)
                .child(
                    div()
                        .debug_selector(|| "external-sessions-primary-action-btn".to_string())
                        .child(
                            Button::new(
                                "external-sessions-primary-action",
                                if self.importing {
                                    tr!(cx, "external_sessions.importing")
                                } else {
                                    action_label
                                },
                            )
                            .size(UiSize::Sm)
                            .primary()
                            .disabled(self.importing)
                            .on_click(cx.listener(
                                move |this, _ev, _window, cx| {
                                    this.run_primary_action(candidate_for_action.clone(), cx);
                                },
                            )),
                        ),
                )
                .into_any_element()
        };

        div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .child(header)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .id("external-sessions-preview-scroll")
                            .size_full()
                            .overflow_y_scroll()
                            .track_scroll(&self.preview_scroll)
                            .child(body),
                    )
                    .child(Scrollbar::vertical(self.preview_scroll.clone())),
            )
            .child(footer)
            .into_any_element()
    }
}

impl Render for ExternalSessionsSettingsPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let workspaces = self.store.read(cx).workspaces().to_vec();
        let workspace = self.current_workspace(cx);

        if workspaces.is_empty() {
            return div()
                .size_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(8.0))
                .p(px(24.0))
                .child(
                    Icon::new(IconName::History)
                        .size(px(28.0))
                        .color(theme.fg_muted),
                )
                .child(
                    div()
                        .text_size(px(13.0))
                        .text_color(theme.fg_secondary)
                        .child(tr!(cx, "external_sessions.no_workspace")),
                )
                .into_any_element();
        }

        self.ensure_filtered_cache(cx);

        let cache = self
            .filtered_cache
            .as_ref()
            .expect("filtered cache populated above");

        div()
            .debug_selector(|| "settings-external-sessions-panel".to_string())
            .flex()
            .flex_col()
            .size_full()
            .overflow_hidden()
            .child(self.render_toolbar(workspace.as_ref(), &workspaces, cx))
            .child(self.render_filter_strip(cache, cx))
            .child(Divider::horizontal())
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .child(self.render_candidate_list(cache, cx))
                    .child(self.render_detail_pane(workspace.as_ref(), cx)),
            )
            .into_any_element()
    }
}

fn candidate_key(candidate: &ExternalChatCandidate) -> CandidateKey {
    (candidate.provider_kind, candidate.external_chat_id.clone())
}

fn format_compact_size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.0} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use gpui::TestAppContext;
    use nmd_chat::external_sessions::ExternalScanRootsOverride;
    use tempfile::TempDir;

    use super::*;
    use crate::app_runtime::AppRuntime;
    use crate::views::settings_dialog::SettingsSection;
    use crate::views::test_support::{init_test_app, mount_main_view};

    #[gpui::test]
    async fn settings_sessions_scan_once_per_entry_or_workspace_change(cx: &mut TestAppContext) {
        init_test_app(cx);

        let dir = TempDir::new().unwrap();
        let runtime = AppRuntime::open_in_memory(dir.path()).unwrap();

        runtime.set_external_scan_roots_override(Some(ExternalScanRootsOverride {
            claude_dirs: Some(vec![]),
            codex_dirs: Some(vec![]),
            antigravity_dirs: Some(vec![]),
        }));

        let (view, cx) = mount_main_view(runtime, cx);

        let (store, overlays, panel) = view.read_with(cx, |v, app| {
            (
                v.state().clone(),
                v.overlays().clone(),
                v.settings_dialog()
                    .read(app)
                    .sessions_panel_for_test()
                    .clone(),
            )
        });

        let one = TempDir::new().unwrap();
        let two = TempDir::new().unwrap();

        let (first, active) = store.update(cx, |s, cx| {
            let first = s
                .add_workspace(one.path().to_string_lossy().into_owned(), None, cx)
                .unwrap();

            let second = s
                .add_workspace(two.path().to_string_lossy().into_owned(), None, cx)
                .unwrap();

            s.select_workspace(&second.id, cx);

            (first.id, second.id)
        });

        let scan = |p: &ExternalSessionsSettingsPanel, _: &App| {
            (p.scan_generation, p.target_workspace_id.clone())
        };

        overlays.update(cx, |o, cx| {
            o.open_external_sessions_settings(Some(first.clone()), cx)
        });

        cx.run_until_parked();

        assert_eq!(panel.read_with(cx, scan), (1, Some(first.clone())));

        overlays.update(cx, |o, cx| {
            o.open_external_sessions_settings(Some(first.clone()), cx)
        });

        panel.update(cx, |p, cx| {
            p.open_select = Some(OpenSessionsSelect::Workspace);

            p.activate(Some(first.clone()), false, cx);

            assert_eq!(p.open_select, None);
        });

        assert_eq!(panel.read_with(cx, scan), (1, Some(first.clone())));

        overlays.update(cx, |o, cx| {
            o.open_external_sessions_settings(Some(active.clone()), cx)
        });

        assert_eq!(panel.read_with(cx, scan), (2, Some(active.clone())));

        panel.update(cx, |p, cx| p.trigger_disk_scan(cx));

        assert_eq!(panel.read_with(cx, scan), (3, Some(active.clone())));

        overlays.update(cx, |o, cx| o.open_terminal_settings(cx));

        overlays.update(cx, |o, cx| {
            o.open_external_sessions_settings(Some(first.clone()), cx)
        });

        assert_eq!(panel.read_with(cx, scan), (4, Some(first)));

        overlays.update(cx, |o, cx| o.dismiss_dialogs(cx));
        overlays.update(cx, |o, cx| o.open_settings(cx));

        assert_eq!(panel.read_with(cx, scan), (5, Some(active)));

        // A newer target in the same GPUI update supersedes an intermediate request.
        overlays.update(cx, |o, cx| {
            o.open_external_sessions_settings(Some(WorkspaceId::from("missing")), cx);
            o.open_terminal_settings(cx);
        });

        assert_eq!(panel.read_with(cx, scan).0, 5);
        assert!(overlays.read_with(cx, |o, _| {
            o.is_settings_section_active(SettingsSection::Terminal)
        }));
    }

    #[gpui::test]
    async fn settings_sessions_reselecting_candidate_only_notifies_on_change(
        cx: &mut TestAppContext,
    ) {
        init_test_app(cx);

        let dir = TempDir::new().unwrap();
        let runtime = AppRuntime::open_in_memory(dir.path()).unwrap();
        let (view, cx) = mount_main_view(runtime, cx);

        let panel = view.read_with(cx, |v, app| {
            v.settings_dialog()
                .read(app)
                .sessions_panel_for_test()
                .clone()
        });

        let count = Rc::new(Cell::new(0));
        let observed = count.clone();

        let _sub =
            cx.update(|_, app| app.observe(&panel, move |_, _| observed.set(observed.get() + 1)));

        let key = (ProviderKind::Codex, ExternalChatId::from("session"));

        panel.update(cx, |p, cx| {
            p.preview_loading_key = Some(key.clone());

            p.select_candidate(key.clone(), cx);
        });

        assert_eq!(count.get(), 1);

        panel.update(cx, |p, cx| p.select_candidate(key.clone(), cx));

        assert_eq!(count.get(), 1);

        panel.update(cx, |p, cx| {
            p.open_select = Some(OpenSessionsSelect::Provider);

            p.select_candidate(key, cx);

            assert!(p.open_select.is_none());
        });

        assert_eq!(count.get(), 2);
    }
}
