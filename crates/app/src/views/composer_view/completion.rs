//! Slash command, skill, and workspace `@mention` completion controller for `ComposerView`.

use std::ops::Range;
use std::sync::Arc;

use gpui::{App, Context, ScrollHandle, Window};
use nmd_chat_ui::{
    ClientCommandCapabilities, ClientCommandDescriptions, CompletionItem, CompletionPopupState,
    CompletionTrigger, IndexedMergedSlashCommand, IndexedSkillCommand, MAX_COMPLETION_ITEMS,
    detect_completion_trigger, filter_indexed_skill_commands, filter_indexed_slash_commands,
    format_mention_replacement, format_skill_replacement, index_merged_slash_commands,
    index_skill_commands, is_immediate_builtin_command, merge_slash_commands, parse_client_command,
};
use nmd_i18n::{ResolvedLocale, UiLocale};
use nmd_protocol::chat::{SlashCommand, SlashCommandType};

use crate::app_runtime::bridge_tokio;
use crate::views::composer_view::{ComposerEvent, ComposerView};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SlashIndexCacheKey {
    commands_rev: u64,
    caps: ClientCommandCapabilities,
    hide_provider_skills: bool,
    locale: ResolvedLocale,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PopupCacheKey {
    Slash(SlashIndexCacheKey),
    Skill(u64),
}

pub(super) struct CompletionState {
    pub(super) commands_rev: u64,
    slash_index_cache: Option<(SlashIndexCacheKey, Vec<IndexedMergedSlashCommand>)>,
    skill_index_cache: Option<(u64, Vec<IndexedSkillCommand>)>,
    popup_cache_key: Option<PopupCacheKey>,
    pub(super) popup: Option<CompletionPopupState>,
    pub(super) scroll: ScrollHandle,
    mention_search_gen: u64,
    pub(super) suppress_next_refresh: bool,
}

impl Default for CompletionState {
    fn default() -> Self {
        Self {
            commands_rev: 0,
            slash_index_cache: None,
            skill_index_cache: None,
            popup_cache_key: None,
            popup: None,
            scroll: ScrollHandle::new(),
            mention_search_gen: 0,
            suppress_next_refresh: false,
        }
    }
}

impl ComposerView {
    pub(super) fn set_input_completion_active(&self, active: bool, cx: &mut Context<Self>) {
        self.input
            .update(cx, |input, _| input.set_capture_navigation_keys(active));
    }

    pub(super) fn dismiss_completion(&mut self, cx: &mut Context<Self>) {
        self.completion.mention_search_gen = self.completion.mention_search_gen.wrapping_add(1);
        self.set_input_completion_active(false, cx);

        if self.completion.popup.take().is_some() {
            self.completion.popup_cache_key = None;
            self.completion.scroll.scroll_to_item(0);
            cx.notify();
        }
    }

    pub(super) fn client_command_capabilities(&self) -> ClientCommandCapabilities {
        if self.editing_queued_id.is_some() || self.session.chat_id.is_none() {
            return ClientCommandCapabilities::default();
        }

        ClientCommandCapabilities {
            allow_reset: true,
            allow_fork: true,
            allow_resume: self.session.workspace.is_some(),
            allow_import: self.session.workspace.is_some(),
            allow_side: true,
        }
    }

    fn ensure_slash_command_index(&mut self, cx: &App) -> SlashIndexCacheKey {
        let caps = self.client_command_capabilities();

        let hide_provider_skills = self.session.provider_type.is_some_and(|ty| {
            self.bridge
                .harnesses()
                .get(ty)
                .is_some_and(|h| h.capabilities().supports_slash_skill_merge)
        }) && !self.prefs.merge_provider_skills_in_slash;

        let key = SlashIndexCacheKey {
            commands_rev: self.completion.commands_rev,
            caps,
            hide_provider_skills,
            locale: cx.global::<UiLocale>().0,
        };

        if !self
            .completion
            .slash_index_cache
            .as_ref()
            .is_some_and(|(k, _)| *k == key)
        {
            let descriptions = ClientCommandDescriptions::localized(cx);

            let merged = if hide_provider_skills {
                let filtered: Vec<SlashCommand> = self
                    .session
                    .commands
                    .iter()
                    .filter(|cmd| cmd.command_type != SlashCommandType::Skill)
                    .cloned()
                    .collect();

                merge_slash_commands(&filtered, caps, &descriptions)
            } else {
                merge_slash_commands(&self.session.commands, caps, &descriptions)
            };

            self.completion.slash_index_cache = Some((key, index_merged_slash_commands(merged)));
        }

        key
    }

    fn ensure_skill_command_index(&mut self) -> u64 {
        let rev = self.completion.commands_rev;

        if !self
            .completion
            .skill_index_cache
            .as_ref()
            .is_some_and(|(r, _)| *r == rev)
        {
            let skills: Vec<SlashCommand> = self
                .session
                .commands
                .iter()
                .filter(|cmd| cmd.command_type == SlashCommandType::Skill)
                .cloned()
                .collect();
            self.completion.skill_index_cache = Some((rev, index_skill_commands(&skills)));
        }

        rev
    }

    fn commit_command_popup(
        &mut self,
        trigger: CompletionTrigger,
        cache_key: PopupCacheKey,
        same_query: bool,
        matches: Vec<CompletionItem>,
        cx: &mut Context<Self>,
    ) {
        let prev_selected = if same_query {
            self.completion
                .popup
                .as_ref()
                .map_or(0, |c| c.selected_index)
        } else {
            0
        };

        let mut popup = CompletionPopupState::new(trigger, matches, false);
        popup.selected_index = prev_selected;
        popup.clamp_selection();

        if !same_query || popup.selected_index != prev_selected {
            self.completion.scroll.scroll_to_item(popup.selected_index);
        }

        self.completion.popup = Some(popup);
        self.completion.popup_cache_key = Some(cache_key);
        self.set_input_completion_active(true, cx);
        cx.notify();
    }

    fn ensure_command_index(&mut self, is_slash: bool, cx: &App) -> Option<PopupCacheKey> {
        if is_slash {
            let key = self.ensure_slash_command_index(cx);

            let non_empty = self
                .completion
                .slash_index_cache
                .as_ref()
                .is_some_and(|(_, items)| !items.is_empty());

            non_empty.then_some(PopupCacheKey::Slash(key))
        } else {
            let rev = self.ensure_skill_command_index();

            let non_empty = self
                .completion
                .skill_index_cache
                .as_ref()
                .is_some_and(|(_, items)| !items.is_empty());

            non_empty.then_some(PopupCacheKey::Skill(rev))
        }
    }

    fn filter_command_index(&self, is_slash: bool, query: &str) -> Vec<CompletionItem> {
        if is_slash {
            let Some((_, indexed)) = self.completion.slash_index_cache.as_ref() else {
                return Vec::new();
            };

            return filter_indexed_slash_commands(indexed, query, indexed.len())
                .into_iter()
                .map(|idx| CompletionItem::Command {
                    command: indexed[idx].entry.command.clone(),
                    is_builtin: indexed[idx].entry.is_builtin,
                })
                .collect();
        }

        let Some((_, indexed)) = self.completion.skill_index_cache.as_ref() else {
            return Vec::new();
        };

        filter_indexed_skill_commands(indexed, query, indexed.len())
            .into_iter()
            .map(|idx| CompletionItem::Command {
                command: indexed[idx].command.clone(),
                is_builtin: false,
            })
            .collect()
    }

    pub(super) fn refresh_completion_trigger(&mut self, cx: &mut Context<Self>) {
        if self.completion.suppress_next_refresh {
            self.completion.suppress_next_refresh = false;
            return;
        }

        let (text, cursor) = {
            let input = self.input.read(cx);
            (input.text().to_string(), input.cursor_offset())
        };

        let Some(trigger) = detect_completion_trigger(&text, cursor) else {
            self.dismiss_completion(cx);
            return;
        };

        match trigger {
            CompletionTrigger::Slash { ref query, .. }
            | CompletionTrigger::Skill { ref query, .. } => {
                let is_slash = trigger.is_slash();

                let Some(cache_key) = self.ensure_command_index(is_slash, cx) else {
                    self.dismiss_completion(cx);
                    return;
                };

                let same_query = self.completion.popup.as_ref().is_some_and(|c| {
                    c.trigger.is_slash() == is_slash
                        && c.trigger.is_skill() == !is_slash
                        && c.trigger.query() == query.as_str()
                });

                if same_query && self.completion.popup_cache_key == Some(cache_key) {
                    if let Some(popup) = self.completion.popup.as_mut() {
                        popup.trigger = trigger;
                    }
                    self.set_input_completion_active(true, cx);
                    return;
                }

                let matches = self.filter_command_index(is_slash, query);

                if !is_slash && matches.is_empty() && !query.is_empty() {
                    self.dismiss_completion(cx);
                    return;
                }

                self.commit_command_popup(trigger, cache_key, same_query, matches, cx);
            }
            CompletionTrigger::Mention { ref query, .. } => {
                let Some(workspace) = self.session.workspace.clone() else {
                    self.dismiss_completion(cx);
                    return;
                };

                let query_owned = query.clone();

                let prev_items = self
                    .completion
                    .popup
                    .as_ref()
                    .filter(|c| c.trigger.is_mention())
                    .map(|c| c.items.clone())
                    .unwrap_or_default();

                self.completion.mention_search_gen =
                    self.completion.mention_search_gen.wrapping_add(1);
                let expected_gen = self.completion.mention_search_gen;
                self.completion.popup = Some(CompletionPopupState::new(trigger, prev_items, true));
                self.completion.scroll.scroll_to_item(0);
                self.set_input_completion_active(true, cx);
                cx.notify();

                let weak_self = cx.weak_entity();
                let rt = Arc::clone(self.bridge.chat_runtime_ref());

                bridge_tokio(
                    cx,
                    async move {
                        rt.file_index()
                            .search(&workspace, &query_owned, MAX_COMPLETION_ITEMS)
                            .await
                    },
                    Result::ok,
                    move |result, async_cx| {
                        let files = result.map(|r| r.files).unwrap_or_default();

                        let _ = weak_self.update(async_cx, |this, cx| {
                            if this.completion.mention_search_gen != expected_gen {
                                return;
                            }

                            if let Some(popup) = this.completion.popup.as_mut()
                                && popup.trigger.is_mention()
                            {
                                popup.items = files.into_iter().map(CompletionItem::File).collect();
                                popup.loading = false;
                                popup.clamp_selection();
                                cx.notify();
                            }
                        });
                    },
                );
            }
        }
    }

    pub(super) fn move_completion_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(popup) = self.completion.popup.as_mut() else {
            return;
        };

        if delta < 0 {
            popup.select_prev();
        } else {
            popup.select_next();
        }

        self.completion.scroll.scroll_to_item(popup.selected_index);
        cx.notify();
    }

    pub(super) fn confirm_active_completion(
        &mut self,
        execute: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(idx) = self.completion.popup.as_ref().map(|c| c.selected_index) {
            self.confirm_completion_at(idx, execute, window, cx);
        }
    }

    fn replace_completion_range(
        &mut self,
        range: Range<usize>,
        replacement: &str,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        self.completion.suppress_next_refresh = true;
        self.input.update(cx, |input, cx| {
            input.replace_byte_range(range, replacement, window, cx);
        });
    }

    pub(super) fn confirm_completion_at(
        &mut self,
        index: usize,
        execute: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(popup) = self.completion.popup.take() else {
            return;
        };

        self.completion.scroll.scroll_to_item(0);
        self.completion.mention_search_gen = self.completion.mention_search_gen.wrapping_add(1);
        self.set_input_completion_active(false, cx);

        let Some(item) = popup.items.get(index).cloned() else {
            cx.notify();
            return;
        };

        let range = popup.trigger.range();

        match item {
            CompletionItem::File(file_ref) => {
                let text = self.input.read(cx).text().to_string();
                let (replace_range, replacement) =
                    format_mention_replacement(&text, range, &file_ref.relative_path);
                self.replace_completion_range(replace_range, &replacement, window, cx);
                self.push_file_reference(file_ref, cx);
            }
            CompletionItem::Command {
                command,
                is_builtin,
            } => {
                let trimmed = command.name.trim_start_matches(['/', '$']);

                let use_dollar_skill = popup.trigger.is_skill()
                    || (!is_builtin
                        && command.command_type == SlashCommandType::Skill
                        && self.session.provider_type.is_some_and(|ty| {
                            self.bridge
                                .harnesses()
                                .get(ty)
                                .is_some_and(|h| h.capabilities().skill_trigger_prefix == '$')
                        }));

                if use_dollar_skill {
                    let text = self.input.read(cx).text().to_string();
                    let (replace_range, replacement) =
                        format_skill_replacement(&text, range, trimmed);
                    self.replace_completion_range(replace_range, &replacement, window, cx);
                } else if is_builtin && is_immediate_builtin_command(trimmed) {
                    let candidate = format!("/{trimmed}");

                    if execute {
                        if let Some(parsed) =
                            parse_client_command(&candidate, self.client_command_capabilities())
                        {
                            self.clear_draft(window, cx);
                            cx.emit(ComposerEvent::ExecuteClientCommand(parsed));
                        }
                    } else {
                        self.replace_completion_range(range, &candidate, window, cx);
                    }
                } else {
                    self.replace_completion_range(range, &format!("/{trimmed} "), window, cx);
                }
            }
        }

        self.focus_input(window, cx);
        cx.notify();
    }
}
