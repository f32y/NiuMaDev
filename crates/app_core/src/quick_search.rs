//! Framework-agnostic state machine for the global Quick Search command palette.

use nmd_base::id::{ChatId, TranscriptItemId, WorkspaceId};
use nmd_protocol::workspace::ChatLifecycle;
use nmd_storage::records::{GlobalSearchQuery, GlobalSearchResponse, GlobalSearchScope};

pub const DEFAULT_QUICK_SEARCH_LIMIT: usize = 50;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum QuickSearchWorkspaceFilter {
    #[default]
    All,
    Current,
    Specific(WorkspaceId),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QuickSearchTarget {
    Workspace(WorkspaceId),
    Chat {
        chat_id: ChatId,
        lifecycle: ChatLifecycle,
        matched_item_id: Option<TranscriptItemId>,
        matched_seq: Option<i64>,
        matched_turn: Option<u32>,
    },
}

/// Pure query, filter, selection, and generation state for Quick Search.
#[derive(Clone, Debug)]
pub struct QuickSearchState {
    pub query: String,
    pub scope: GlobalSearchScope,
    pub workspace_filter: QuickSearchWorkspaceFilter,
    pub include_closed: bool,
    pub include_archived: bool,
    pub titles_only: bool,
    pub include_tool_outputs: bool,
    pub response: GlobalSearchResponse,
    pub search_generation: u64,
    pub selected_index: usize,
}

impl Default for QuickSearchState {
    fn default() -> Self {
        Self {
            query: String::new(),
            scope: GlobalSearchScope::Conversations,
            workspace_filter: QuickSearchWorkspaceFilter::All,
            include_closed: true,
            include_archived: true,
            titles_only: false,
            include_tool_outputs: false,
            response: GlobalSearchResponse::default(),
            search_generation: 0,
            selected_index: 0,
        }
    }
}

impl QuickSearchState {
    pub fn set_query(&mut self, query: impl Into<String>) {
        self.query = query.into();
        self.selected_index = 0;
    }

    pub fn clear_query(&mut self) {
        self.query.clear();
        self.selected_index = 0;
    }

    pub fn set_scope(&mut self, scope: GlobalSearchScope) -> bool {
        if self.scope == scope {
            return false;
        }
        self.scope = scope;
        self.selected_index = 0;
        true
    }

    pub fn next_scope(&self) -> GlobalSearchScope {
        match self.scope {
            GlobalSearchScope::Conversations => GlobalSearchScope::All,
            GlobalSearchScope::All => GlobalSearchScope::Workspaces,
            GlobalSearchScope::Workspaces => GlobalSearchScope::Conversations,
        }
    }

    pub fn cycle_scope(&mut self) -> GlobalSearchScope {
        let next = self.next_scope();
        self.set_scope(next);
        next
    }

    pub fn set_workspace_filter(&mut self, filter: QuickSearchWorkspaceFilter) -> bool {
        if self.workspace_filter == filter {
            return false;
        }
        self.workspace_filter = filter;
        self.selected_index = 0;
        true
    }

    pub fn set_filters(
        &mut self,
        include_closed: bool,
        include_archived: bool,
        titles_only: bool,
        include_tool_outputs: bool,
    ) {
        self.include_closed = include_closed;
        self.include_archived = include_archived;
        self.titles_only = titles_only;
        self.include_tool_outputs = include_tool_outputs;
        self.selected_index = 0;
    }

    pub fn has_active_filters(&self) -> bool {
        self.workspace_filter != QuickSearchWorkspaceFilter::All
            || !self.include_closed
            || !self.include_archived
            || self.titles_only
            || self.include_tool_outputs
    }

    pub fn reset_filters(&mut self) {
        self.workspace_filter = QuickSearchWorkspaceFilter::All;
        self.include_closed = true;
        self.include_archived = true;
        self.titles_only = false;
        self.include_tool_outputs = false;
        self.selected_index = 0;
    }

    pub fn placeholder_key(&self) -> &'static str {
        match self.scope {
            GlobalSearchScope::Conversations => "search.placeholder",
            GlobalSearchScope::All => "search.placeholder_all",
            GlobalSearchScope::Workspaces => "search.placeholder_workspaces",
        }
    }

    pub fn empty_state_key(&self) -> &'static str {
        match self.scope {
            GlobalSearchScope::Conversations => "search.no_results",
            GlobalSearchScope::All => "search.no_results_all",
            GlobalSearchScope::Workspaces => "search.no_results_workspaces",
        }
    }

    pub fn build_query(&self, active_workspace_id: Option<&WorkspaceId>) -> GlobalSearchQuery {
        let workspace_id = match &self.workspace_filter {
            QuickSearchWorkspaceFilter::All => None,
            QuickSearchWorkspaceFilter::Current => active_workspace_id.cloned(),
            QuickSearchWorkspaceFilter::Specific(id) => Some(id.clone()),
        };

        GlobalSearchQuery {
            raw_query: self.query.clone(),
            scope: self.scope,
            workspace_id,
            provider_id: None,
            include_closed: self.include_closed,
            include_archived: self.include_archived,
            include_tool_outputs: self.include_tool_outputs,
            titles_only: self.titles_only,
            limit: DEFAULT_QUICK_SEARCH_LIMIT,
        }
    }

    pub fn next_generation(&mut self) -> u64 {
        self.search_generation = self.search_generation.wrapping_add(1);
        self.search_generation
    }

    /// Applies an async search response only if `generation` matches the latest request.
    pub fn apply_response(&mut self, generation: u64, response: GlobalSearchResponse) -> bool {
        if self.search_generation != generation {
            return false;
        }
        self.response = response;
        self.clamp_selection();
        true
    }

    pub fn total_row_count(&self) -> usize {
        self.response.conversations.len() + self.response.workspaces.len()
    }

    pub fn clamp_selection(&mut self) {
        let count = self.total_row_count();
        self.selected_index = self.selected_index.min(count.saturating_sub(1));
    }

    pub fn step_selection(&mut self, delta: isize) -> usize {
        let count = self.total_row_count();

        if count == 0 {
            self.selected_index = 0;
            return 0;
        }

        let current = self.selected_index.min(count - 1) as isize;
        let next = (current + delta).rem_euclid(count as isize) as usize;
        self.selected_index = next;

        next
    }

    pub fn target_at(&self, index: usize) -> Option<QuickSearchTarget> {
        let chat_count = self.response.conversations.len();

        if let Some(hit) = self.response.conversations.get(index) {
            return Some(QuickSearchTarget::Chat {
                chat_id: hit.chat_id.clone(),
                lifecycle: hit.lifecycle,
                matched_item_id: hit.matched_item_id.clone(),
                matched_seq: hit.matched_seq,
                matched_turn: hit.matched_turn,
            });
        }

        self.response
            .workspaces
            .get(index.saturating_sub(chat_count))
            .map(|ws| QuickSearchTarget::Workspace(ws.workspace_id.clone()))
    }

    pub fn selected_target(&self) -> Option<QuickSearchTarget> {
        self.target_at(self.selected_index)
    }
}

#[cfg(test)]
mod tests {
    use nmd_base::id::{ChatId, WorkspaceId};
    use nmd_protocol::provider::ProviderType;
    use nmd_protocol::workspace::ChatLifecycle;
    use nmd_storage::records::{
        ConversationSearchHit, GlobalSearchResponse, GlobalSearchScope, HighlightedText,
        SearchMatchSource, WorkspaceSearchHit,
    };

    use super::{QuickSearchState, QuickSearchTarget, QuickSearchWorkspaceFilter};

    fn sample_response() -> GlobalSearchResponse {
        GlobalSearchResponse {
            conversations: vec![ConversationSearchHit {
                chat_id: ChatId::from("chat-1"),
                workspace_id: WorkspaceId::from("ws-1"),
                workspace_name: "Alpha".to_string(),
                provider_id: None,
                provider_type: ProviderType::Claude,
                title: HighlightedText {
                    text: "Fix bug".to_string(),
                    match_ranges: Vec::new(),
                },
                lifecycle: ChatLifecycle::Open,
                updated_at_ms: 100,
                match_source: SearchMatchSource::Title,
                snippet: None,
                matched_item_id: None,
                matched_seq: None,
                matched_turn: None,
                content_match_count: 0,
            }],
            workspaces: vec![WorkspaceSearchHit {
                workspace_id: WorkspaceId::from("ws-1"),
                name: HighlightedText {
                    text: "Alpha".to_string(),
                    match_ranges: Vec::new(),
                },
                root_path: HighlightedText {
                    text: "/tmp/alpha".to_string(),
                    match_ranges: Vec::new(),
                },
            }],
            indexing_in_progress: false,
        }
    }

    #[test]
    fn quick_search_state_filters_generations_and_wraps_selection() {
        let mut state = QuickSearchState::default();
        assert!(!state.has_active_filters());
        assert_eq!(state.cycle_scope(), GlobalSearchScope::All);
        assert_eq!(state.placeholder_key(), "search.placeholder_all");

        let active_ws = WorkspaceId::from("ws-current");
        assert!(state.set_workspace_filter(QuickSearchWorkspaceFilter::Current));
        assert!(state.has_active_filters());

        state.set_query("bug");
        let built = state.build_query(Some(&active_ws));
        assert_eq!(built.raw_query, "bug");
        assert_eq!(built.workspace_id, Some(active_ws));
        assert_eq!(built.scope, GlobalSearchScope::All);

        let gen1 = state.next_generation();
        let gen2 = state.next_generation();
        assert!(!state.apply_response(gen1, sample_response()));
        assert!(state.apply_response(gen2, sample_response()));
        assert_eq!(state.total_row_count(), 2);

        assert!(matches!(
            state.selected_target(),
            Some(QuickSearchTarget::Chat { ref chat_id, .. }) if chat_id == &ChatId::from("chat-1")
        ));
        assert_eq!(state.step_selection(1), 1);
        assert_eq!(
            state.selected_target(),
            Some(QuickSearchTarget::Workspace(WorkspaceId::from("ws-1")))
        );
        assert_eq!(state.step_selection(1), 0);

        state.reset_filters();
        assert!(!state.has_active_filters());
    }
}
