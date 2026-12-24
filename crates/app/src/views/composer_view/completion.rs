//! Slash command, skill, and workspace `@mention` completion controller for `ComposerView`.

use gpui::{App, Context, Focusable, Window};
use nmd_chat::drivers::driver_for_kind;
use nmd_chat_ui::{
    ClientCommandCapabilities, ClientCommandDescriptions, CompletionItem, CompletionPopupState,
    CompletionTrigger, IndexedMergedSlashCommand, IndexedSkillCommand, MAX_COMPLETION_ITEMS,
    detect_completion_trigger, filter_indexed_skill_commands, filter_indexed_slash_commands,
    format_mention_replacement, format_skill_replacement, index_merged_slash_commands,
    index_skill_commands, is_immediate_builtin_command, merge_slash_commands, parse_client_command,
};
use nmd_i18n::{ResolvedLocale, UiLocale};
use nmd_protocol::chat::{SlashCommand, SlashCommandType};

use super::{ComposerEvent, ComposerView};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SlashIndexCacheKey {
    commands_rev: u64,
    caps: ClientCommandCapabilities,
    hide_provider_skills: bool,
    locale: ResolvedLocale,
}

pub(super) struct CachedSlashCommandIndex {
    key: SlashIndexCacheKey,
    items: Vec<IndexedMergedSlashCommand>,
}

pub(super) struct CachedSkillCommandIndex {
    commands_rev: u64,
    items: Vec<IndexedSkillCommand>,
}

impl ComposerView {
    pub(super) fn set_input_completion_active(&self, active: bool, cx: &mut Context<Self>) {
        self.input.update(cx, |input, _| {
            input.set_capture_navigation_keys(active);
        });
    }

    pub(super) fn dismiss_completion(&mut self, cx: &mut Context<Self>) {
        self.mention_search_gen = self.mention_search_gen.wrapping_add(1);

        self.set_input_completion_active(false, cx);

        if self.completion.take().is_some() {
            self.slash_popup_cache_key = None;
            self.skill_popup_cache_rev = None;

            self.completion_scroll.scroll_to_item(0);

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
            driver_for_kind(ty)
                .capabilities()
                .supports_slash_skill_merge
        }) && !self.prefs.merge_provider_skills_in_slash;

        let key = SlashIndexCacheKey {
            commands_rev: self.commands_rev,
            caps,
            hide_provider_skills,
            locale: cx.global::<UiLocale>().0,
        };

        let cache_hit = self
            .slash_index_cache
            .as_ref()
            .is_some_and(|cache| cache.key == key);

        if !cache_hit {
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

            self.slash_index_cache = Some(CachedSlashCommandIndex {
                key,
                items: index_merged_slash_commands(merged),
            });
        }

        key
    }

    fn ensure_skill_command_index(&mut self) -> u64 {
        let rev = self.commands_rev;

        let cache_hit = self
            .skill_index_cache
            .as_ref()
            .is_some_and(|cache| cache.commands_rev == rev);

        if !cache_hit {
            let skills: Vec<SlashCommand> = self
                .session
                .commands
                .iter()
                .filter(|cmd| cmd.command_type == SlashCommandType::Skill)
                .cloned()
                .collect();

            self.skill_index_cache = Some(CachedSkillCommandIndex {
                commands_rev: rev,
                items: index_skill_commands(&skills),
            });
        }

        rev
    }

    pub(super) fn refresh_completion_trigger(&mut self, cx: &mut Context<Self>) {
        if self.suppress_next_completion_refresh {
            self.suppress_next_completion_refresh = false;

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
            CompletionTrigger::Slash { ref query, .. } => {
                let cache_key = self.ensure_slash_command_index(cx);

                let indexed = &self
                    .slash_index_cache
                    .as_ref()
                    .expect("slash index initialized")
                    .items;

                if indexed.is_empty() {
                    self.dismiss_completion(cx);

                    return;
                }

                let same_query = self
                    .completion
                    .as_ref()
                    .is_some_and(|c| c.trigger.is_slash() && c.trigger.query() == query.as_str());

                if same_query && self.slash_popup_cache_key == Some(cache_key) {
                    if let Some(popup) = self.completion.as_mut() {
                        popup.trigger = trigger;
                    }

                    self.set_input_completion_active(true, cx);

                    return;
                }

                let matches: Vec<CompletionItem> =
                    filter_indexed_slash_commands(indexed, query, indexed.len())
                        .into_iter()
                        .map(|idx| {
                            let entry = &indexed[idx].entry;

                            CompletionItem::Command {
                                command: entry.command.clone(),
                                is_builtin: entry.is_builtin,
                            }
                        })
                        .collect();

                let prev_selected = if same_query {
                    self.completion.as_ref().map_or(0, |c| c.selected_index)
                } else {
                    0
                };

                let mut popup = CompletionPopupState::new(trigger, matches, false);

                popup.selected_index = prev_selected;

                popup.clamp_selection();

                if !same_query || popup.selected_index != prev_selected {
                    self.completion_scroll.scroll_to_item(popup.selected_index);
                }

                self.completion = Some(popup);
                self.slash_popup_cache_key = Some(cache_key);
                self.skill_popup_cache_rev = None;

                self.set_input_completion_active(true, cx);

                cx.notify();
            }
            CompletionTrigger::Skill { ref query, .. } => {
                let rev = self.ensure_skill_command_index();

                let indexed = &self
                    .skill_index_cache
                    .as_ref()
                    .expect("skill index initialized")
                    .items;

                if indexed.is_empty() {
                    self.dismiss_completion(cx);

                    return;
                }

                let same_query = self
                    .completion
                    .as_ref()
                    .is_some_and(|c| c.trigger.is_skill() && c.trigger.query() == query.as_str());

                if same_query && self.skill_popup_cache_rev == Some(rev) {
                    if let Some(popup) = self.completion.as_mut() {
                        popup.trigger = trigger;
                    }

                    self.set_input_completion_active(true, cx);

                    return;
                }

                let matches: Vec<CompletionItem> =
                    filter_indexed_skill_commands(indexed, query, indexed.len())
                        .into_iter()
                        .map(|idx| CompletionItem::Command {
                            command: indexed[idx].command.clone(),
                            is_builtin: false,
                        })
                        .collect();

                if matches.is_empty() && !query.is_empty() {
                    self.dismiss_completion(cx);

                    return;
                }

                let prev_selected = if same_query {
                    self.completion.as_ref().map_or(0, |c| c.selected_index)
                } else {
                    0
                };

                let mut popup = CompletionPopupState::new(trigger, matches, false);

                popup.selected_index = prev_selected;

                popup.clamp_selection();

                if !same_query || popup.selected_index != prev_selected {
                    self.completion_scroll.scroll_to_item(popup.selected_index);
                }

                self.completion = Some(popup);
                self.skill_popup_cache_rev = Some(rev);
                self.slash_popup_cache_key = None;

                self.set_input_completion_active(true, cx);

                cx.notify();
            }
            CompletionTrigger::Mention { ref query, .. } => {
                let Some(workspace) = self.session.workspace.clone() else {
                    self.dismiss_completion(cx);

                    return;
                };

                let query_owned = query.clone();

                let prev_items = self
                    .completion
                    .as_ref()
                    .filter(|c| c.trigger.is_mention())
                    .map(|c| c.items.clone())
                    .unwrap_or_default();

                self.mention_search_gen = self.mention_search_gen.wrapping_add(1);

                let expected_gen = self.mention_search_gen;

                self.completion = Some(CompletionPopupState::new(trigger, prev_items, true));

                self.completion_scroll.scroll_to_item(0);

                self.set_input_completion_active(true, cx);

                cx.notify();

                let weak_self = cx.weak_entity();

                self.bridge.search_workspace_files(
                    workspace,
                    query_owned,
                    MAX_COMPLETION_ITEMS,
                    cx,
                    move |result, async_cx| {
                        let _ = weak_self.update(async_cx, |this, cx| {
                            if this.mention_search_gen != expected_gen {
                                return;
                            }

                            if let Some(popup) = this.completion.as_mut()
                                && popup.trigger.is_mention()
                            {
                                popup.items =
                                    result.files.into_iter().map(CompletionItem::File).collect();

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
        let Some(popup) = self.completion.as_mut() else {
            return;
        };

        if delta < 0 {
            popup.select_prev();
        } else {
            popup.select_next();
        }

        self.completion_scroll.scroll_to_item(popup.selected_index);

        cx.notify();
    }

    pub(super) fn confirm_active_completion(
        &mut self,
        execute: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(idx) = self.completion.as_ref().map(|c| c.selected_index) else {
            return;
        };

        self.confirm_completion_at(idx, execute, window, cx);
    }

    pub(super) fn confirm_completion_at(
        &mut self,
        index: usize,
        execute: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(popup) = self.completion.take() else {
            return;
        };

        self.completion_scroll.scroll_to_item(0);

        self.mention_search_gen = self.mention_search_gen.wrapping_add(1);

        self.set_input_completion_active(false, cx);

        let Some(item) = popup.items.get(index).cloned() else {
            cx.notify();

            return;
        };

        let range = popup.trigger.range();

        match item {
            CompletionItem::File(file_ref) => {
                let current_text = self.input.read(cx).text().to_string();

                let (replace_range, replacement) =
                    format_mention_replacement(&current_text, range, &file_ref.relative_path);

                self.suppress_next_completion_refresh = true;

                self.input.update(cx, |input, cx| {
                    input.replace_byte_range(replace_range, &replacement, window, cx);
                });

                self.push_file_reference(file_ref, cx);
            }
            CompletionItem::Command {
                command,
                is_builtin,
            } => {
                let trimmed_name = command.name.trim_start_matches(['/', '$']);

                let use_dollar_skill = popup.trigger.is_skill()
                    || (!is_builtin
                        && command.command_type == SlashCommandType::Skill
                        && self.session.provider_type.is_some_and(|ty| {
                            driver_for_kind(ty).capabilities().skill_trigger_prefix == '$'
                        }));

                if use_dollar_skill {
                    let current_text = self.input.read(cx).text().to_string();

                    let (replace_range, replacement) =
                        format_skill_replacement(&current_text, range, trimmed_name);

                    self.suppress_next_completion_refresh = true;

                    self.input.update(cx, |input, cx| {
                        input.replace_byte_range(replace_range, &replacement, window, cx);
                    });
                } else if is_builtin && is_immediate_builtin_command(trimmed_name) {
                    if execute {
                        let candidate = format!("/{trimmed_name}");

                        if let Some(parsed) =
                            parse_client_command(&candidate, self.client_command_capabilities())
                        {
                            self.clear_draft(window, cx);

                            cx.emit(ComposerEvent::ExecuteClientCommand(parsed));
                        }
                    } else {
                        let replacement = format!("/{trimmed_name}");

                        self.suppress_next_completion_refresh = true;

                        self.input.update(cx, |input, cx| {
                            input.replace_byte_range(range, &replacement, window, cx);
                        });
                    }
                } else {
                    let replacement = format!("/{trimmed_name} ");

                    self.suppress_next_completion_refresh = true;

                    self.input.update(cx, |input, cx| {
                        input.replace_byte_range(range, &replacement, window, cx);
                    });
                }
            }
        }

        window.focus(&self.input.focus_handle(cx), cx);

        cx.notify();
    }
}
