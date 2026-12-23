//! Master-detail Workspaces settings panel mirroring the Providers split layout:
//! top summary toolbar, left workspace + global-defaults rail, and right detail editor.

use gpui::{
    AnyElement, Context, Entity, Focusable, FontWeight, InteractiveElement, IntoElement,
    ParentElement, Render, ScrollHandle, SharedString, Styled, Subscription, Window, div, point,
    px,
};
use nmd_base::id::{ProviderId, WorkspaceId};
use nmd_i18n::tr;
use nmd_protocol::trust::WorkspaceTrustPolicy;
use nmd_storage::records::WorkspaceConfig;
use nmd_ui::{
    ActiveTheme, Badge, Button, Divider, Icon, IconButton, IconName, MasterDetailLayout, RailItem,
    RailSectionLabel, SelectOption, SettingGroup, SettingRow, TextInputEvent, TextInputView,
    UiSize, UiTone, tooltip_text,
};

use super::ShellOverlayState;
use super::settings_dialog::SettingsSection;
use super::settings_helpers::{
    OverlayToastExt, enum_segmented_control, observe_settings_section, pick_single_path,
    pref_toggle_row, rounded_text_input, value_select,
};
use crate::app_state::AppState;

#[derive(Clone, Debug, PartialEq, Eq)]
enum WorkspaceRailSelection {
    Workspace(WorkspaceId),
    GlobalDefaults,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OpenWorkspaceSelect {
    Provider,
}

pub(crate) struct WorkspacesSettingsPanel {
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    selection: WorkspaceRailSelection,
    had_workspaces: bool,
    rail_scroll: ScrollHandle,
    detail_scroll: ScrollHandle,
    open_select: Option<OpenWorkspaceSelect>,
    renaming: bool,
    rename_input: Entity<TextInputView>,
    _subscriptions: Vec<Subscription>,
}

impl WorkspacesSettingsPanel {
    pub fn new(
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let (initial_selection, had_workspaces) = {
            let store_ref = store.read(cx);
            let workspaces = store_ref.workspaces();

            let selection = store_ref
                .active_workspace_id()
                .cloned()
                .or_else(|| workspaces.first().map(|ws| ws.id.clone()))
                .map(WorkspaceRailSelection::Workspace)
                .unwrap_or(WorkspaceRailSelection::GlobalDefaults);

            (selection, !workspaces.is_empty())
        };

        let rename_input = rounded_text_input(tr!(cx, "workspace.name_placeholder"), "", cx);

        let rename_sub = cx.subscribe(&rename_input, |this, _input, event, cx| match event {
            TextInputEvent::Submit(_) => this.commit_rename(cx),
            TextInputEvent::Escape => this.cancel_rename(cx),
            TextInputEvent::Changed(_) => {}
        });

        let mut subscriptions = observe_settings_section(
            &store,
            &overlays,
            SettingsSection::Workspaces,
            cx,
            Self::reconcile_selection,
        );

        subscriptions.push(rename_sub);

        Self {
            store,
            overlays,
            selection: initial_selection,
            had_workspaces,
            rail_scroll: ScrollHandle::new(),
            detail_scroll: ScrollHandle::new(),
            open_select: None,
            renaming: false,
            rename_input,
            _subscriptions: subscriptions,
        }
    }

    pub fn on_activated(&mut self, cx: &mut Context<Self>) {
        self.store.update(cx, |store, cx| {
            store.refresh_repo_script_trusts(cx);
        });

        let store = self.store.clone();

        self.reconcile_selection(&store, cx);
    }

    pub fn close_transient_popovers(&mut self, cx: &mut Context<Self>) {
        if self.open_select.is_some() || self.renaming {
            self.open_select = None;
            self.renaming = false;

            cx.notify();
        }
    }

    pub fn has_active_submodal(&self) -> bool {
        self.open_select.is_some() || self.renaming
    }

    pub fn dismiss_active_submodal(&mut self, cx: &mut Context<Self>) -> bool {
        if self.open_select.take().is_some() {
            cx.notify();

            return true;
        }

        if self.renaming {
            self.renaming = false;

            cx.notify();

            return true;
        }

        false
    }

    #[cfg(test)]
    pub(crate) fn select_global_defaults_for_test(&mut self, cx: &mut Context<Self>) {
        self.select_global_defaults(cx);
    }

    fn reconcile_selection(&mut self, store: &Entity<AppState>, cx: &mut Context<Self>) {
        let store_ref = store.read(cx);
        let workspaces = store_ref.workspaces();
        let has_workspaces_now = !workspaces.is_empty();

        match &self.selection {
            WorkspaceRailSelection::Workspace(selected_id) => {
                if !workspaces.iter().any(|ws| &ws.id == selected_id) {
                    self.open_select = None;
                    self.renaming = false;

                    self.selection = store_ref
                        .active_workspace_id()
                        .cloned()
                        .or_else(|| workspaces.first().map(|ws| ws.id.clone()))
                        .map(WorkspaceRailSelection::Workspace)
                        .unwrap_or(WorkspaceRailSelection::GlobalDefaults);
                }
            }
            WorkspaceRailSelection::GlobalDefaults => {
                if !self.had_workspaces
                    && has_workspaces_now
                    && let Some(first_id) = store_ref
                        .active_workspace_id()
                        .cloned()
                        .or_else(|| workspaces.first().map(|ws| ws.id.clone()))
                {
                    self.selection = WorkspaceRailSelection::Workspace(first_id);
                }
            }
        }

        self.had_workspaces = has_workspaces_now;
    }

    pub(crate) fn select_workspace(&mut self, workspace_id: WorkspaceId, cx: &mut Context<Self>) {
        let next = WorkspaceRailSelection::Workspace(workspace_id);

        if self.selection == next {
            return;
        }

        self.selection = next;
        self.open_select = None;
        self.renaming = false;

        self.detail_scroll.set_offset(point(px(0.0), px(0.0)));

        cx.notify();
    }

    fn select_global_defaults(&mut self, cx: &mut Context<Self>) {
        if self.selection == WorkspaceRailSelection::GlobalDefaults {
            return;
        }

        self.selection = WorkspaceRailSelection::GlobalDefaults;
        self.open_select = None;
        self.renaming = false;

        self.detail_scroll.set_offset(point(px(0.0), px(0.0)));

        cx.notify();
    }

    fn selected_workspace_id(&self) -> Option<&WorkspaceId> {
        match &self.selection {
            WorkspaceRailSelection::Workspace(id) => Some(id),
            WorkspaceRailSelection::GlobalDefaults => None,
        }
    }

    fn begin_rename(
        &mut self,
        workspace: &WorkspaceConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_select = None;
        self.renaming = true;

        let current_name = workspace.name.clone();

        self.rename_input.update(cx, |input, cx| {
            input.set_text(current_name, window, cx);
        });

        let focus_handle = self.rename_input.read(cx).focus_handle(cx);

        window.focus(&focus_handle, cx);

        cx.notify();
    }

    fn cancel_rename(&mut self, cx: &mut Context<Self>) {
        if self.renaming {
            self.renaming = false;

            cx.notify();
        }
    }

    fn commit_rename(&mut self, cx: &mut Context<Self>) {
        if !self.renaming {
            return;
        }

        let Some(ws_id) = self.selected_workspace_id().cloned() else {
            self.renaming = false;

            cx.notify();

            return;
        };

        let next_name = self.rename_input.read(cx).text().trim().to_string();

        if next_name.is_empty() {
            let title = tr!(cx, "settings.workspace_name_required");

            self.overlays.toast_warn(title, None, cx);

            return;
        }

        if self.mutate_workspace(&ws_id, cx, |workspace| workspace.name = next_name) != Some(false)
        {
            self.renaming = false;

            cx.notify();
        }
    }

    fn mutate_workspace(
        &mut self,
        workspace_id: &WorkspaceId,
        cx: &mut Context<Self>,
        mutate: impl FnOnce(&mut WorkspaceConfig),
    ) -> Option<bool> {
        let mut workspace = self
            .store
            .read(cx)
            .workspaces()
            .iter()
            .find(|ws| &ws.id == workspace_id)
            .cloned()?;

        mutate(&mut workspace);

        match self
            .store
            .update(cx, |store, cx| store.update_workspace(workspace, cx))
        {
            Ok(_) => Some(true),
            Err(err) => {
                let title = tr!(cx, "settings.workspace_update_failed");

                self.overlays
                    .toast_err(title, Some(SharedString::from(err.to_string())), cx);

                Some(false)
            }
        }
    }

    fn pick_additional_dir(&mut self, workspace_id: WorkspaceId, cx: &mut Context<Self>) {
        pick_single_path(
            false,
            true,
            tr!(cx, "settings.workspace_pick_extra_dir"),
            Vec::new(),
            cx,
            move |this, path, cx| {
                let dir_str = path.display().to_string();

                let _ = this.update(cx, |this, cx| {
                    this.mutate_workspace(&workspace_id, cx, |target| {
                        target.additional_dirs.push(dir_str);
                    });
                });
            },
        );
    }

    fn render_toolbar_sides(
        &self,
        workspace_count: usize,
        cx: &Context<Self>,
    ) -> (AnyElement, AnyElement) {
        let overlays_add = self.overlays.clone();

        (
            div()
                .flex()
                .items_center()
                .gap(px(10.0))
                .child(
                    Badge::new(tr!(cx, "workspace.count", count = workspace_count))
                        .tone(UiTone::Neutral),
                )
                .into_any_element(),
            Button::new("settings-add-workspace", tr!(cx, "workspace.add"))
                .size(UiSize::Sm)
                .primary()
                .icon(IconName::Plus)
                .on_click(move |_event, _window, cx| {
                    overlays_add.update(cx, |overlays, cx| {
                        overlays.open_add_workspace(cx);
                    });
                })
                .into_any_element(),
        )
    }

    fn render_master_rail(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let store = self.store.read(cx);
        let workspaces = store.workspaces().to_vec();
        let active_workspace_id = store.active_workspace_id().cloned();

        let mut list = div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .p(px(10.0))
            .child(RailSectionLabel::new(tr!(cx, "settings.workspaces")));

        if workspaces.is_empty() {
            list = list.child(
                div()
                    .px(px(8.0))
                    .py(px(10.0))
                    .text_size(px(12.0))
                    .text_color(theme.fg_muted)
                    .child(tr!(cx, "settings.workspaces_empty")),
            );
        } else {
            for (index, ws) in workspaces.iter().enumerate() {
                let selected = self.selection == WorkspaceRailSelection::Workspace(ws.id.clone());
                let is_active = active_workspace_id.as_ref() == Some(&ws.id);
                let ws_id_select = ws.id.clone();

                let mut row = RailItem::new(("workspace-rail-row", index), ws.name.clone())
                    .debug_selector({
                        let id = ws.id.clone();

                        move || format!("workspace-rail-row:{}", id.as_str())
                    })
                    .selected(selected)
                    .leading(
                        Icon::new(if ws.temporary {
                            IconName::FolderClock
                        } else {
                            IconName::Folder
                        })
                        .size(px(15.0))
                        .color(if selected {
                            theme.fg_primary
                        } else {
                            theme.fg_muted
                        }),
                    )
                    .subtitle(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(px(11.0))
                            .text_color(theme.fg_muted)
                            .child(ws.root_path.clone()),
                    )
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.select_workspace(ws_id_select.clone(), cx);
                    }));

                if ws.temporary {
                    row = row.title_badge(
                        Badge::new(tr!(cx, "workspace.temporary_badge")).tone(UiTone::Neutral),
                    );
                }

                if is_active {
                    row = row.title_badge(
                        Badge::new(tr!(cx, "settings.workspace_active_badge")).tone(UiTone::Accent),
                    );
                }

                list = list.child(row);
            }
        }

        let global_selected = self.selection == WorkspaceRailSelection::GlobalDefaults;

        let global_row = RailItem::new(
            "workspace-rail-global",
            tr!(cx, "settings.workspace_global_defaults"),
        )
        .debug_selector(|| "workspace-rail-global".to_string())
        .selected(global_selected)
        .muted(!global_selected)
        .leading(
            Icon::new(IconName::Shield)
                .size(px(15.0))
                .color(if global_selected {
                    theme.fg_primary
                } else {
                    theme.fg_muted
                }),
        )
        .on_click(cx.listener(|this, _event, _window, cx| {
            this.select_global_defaults(cx);
        }));

        list.child(div().my(px(6.0)).child(Divider::horizontal()))
            .child(RailSectionLabel::new(tr!(cx, "providers_page.rail_shared")))
            .child(global_row)
            .into_any_element()
    }

    fn render_workspace_detail(&self, ws: WorkspaceConfig, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let store = self.store.read(cx);
        let providers = store.providers().to_vec();
        let trust_record = store.repo_script_trust_for(&ws.id).cloned();
        let is_active = store.active_workspace_id() == Some(&ws.id);

        let ws_id = ws.id.clone();
        let ws_name = ws.name.clone();
        let ws_for_rename = ws.clone();
        let ws_for_del = ws_id.clone();
        let overlays_del = self.overlays.clone();

        let header_left: AnyElement = if self.renaming {
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .flex_1()
                .min_w_0()
                .child(div().flex_1().min_w_0().child(self.rename_input.clone()))
                .child(
                    Button::new("settings-ws-rename-save", tr!(cx, "common.save"))
                        .size(UiSize::Sm)
                        .primary()
                        .on_click(cx.listener(|this, _event, _window, cx| {
                            this.commit_rename(cx);
                        })),
                )
                .child(
                    Button::new("settings-ws-rename-cancel", tr!(cx, "common.cancel"))
                        .size(UiSize::Sm)
                        .ghost()
                        .on_click(cx.listener(|this, _event, _window, cx| {
                            this.cancel_rename(cx);
                        })),
                )
                .into_any_element()
        } else {
            let mut title_row = div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .w_full()
                .min_w_0()
                .child(
                    Icon::new(IconName::Folder)
                        .size(px(19.0))
                        .color(theme.fg_primary),
                )
                .child(
                    div()
                        .debug_selector(|| "workspace-detail-title".to_string())
                        .min_w_0()
                        .truncate()
                        .text_size(px(16.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.fg_primary)
                        .child(ws.name.clone()),
                );

            if is_active {
                title_row = title_row.child(
                    Badge::new(tr!(cx, "settings.workspace_active_badge")).tone(UiTone::Accent),
                );
            }

            div()
                .flex()
                .flex_col()
                .gap(px(3.0))
                .flex_1()
                .min_w_0()
                .child(title_row)
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(theme.fg_muted)
                        .truncate()
                        .child(ws.root_path.clone()),
                )
                .into_any_element()
        };

        let rename_tooltip = tr!(cx, "settings.workspace_rename");
        let delete_tooltip = tr!(cx, "settings.workspace_delete");

        let ws_for_activate = ws_id.clone();
        let store_activate = self.store.clone();
        let overlays_activate = self.overlays.clone();

        let mut header_actions = div().flex().items_center().gap(px(4.0)).flex_shrink_0();

        if ws.temporary {
            header_actions = header_actions.child(
                Button::new("settings-activate-ws", tr!(cx, "workspace.activate"))
                    .secondary()
                    .size(UiSize::Sm)
                    .icon(IconName::Check)
                    .on_click(move |_event, _window, cx| {
                        let result = store_activate.update(cx, |store, cx| {
                            store.activate_workspace(&ws_for_activate, cx)
                        });

                        if let Ok(true) = result {
                            let title = tr!(cx, "workspace.activated");

                            overlays_activate.toast_ok(title, None, cx);
                        }
                    }),
            );
        }

        header_actions = header_actions
            .child(
                IconButton::new("settings-rename-ws", IconName::Pencil)
                    .size(UiSize::Sm)
                    .ghost()
                    .tooltip(tooltip_text(rename_tooltip))
                    .on_click(cx.listener(move |this, _event, window, cx| {
                        this.begin_rename(&ws_for_rename, window, cx);
                    })),
            )
            .child(
                IconButton::new("settings-delete-ws", IconName::Trash)
                    .size(UiSize::Sm)
                    .ghost()
                    .tooltip(tooltip_text(delete_tooltip))
                    .on_click(move |_event, _window, cx| {
                        overlays_del.update(cx, |overlays, cx| {
                            overlays.confirm_delete_workspace(
                                ws_for_del.clone(),
                                ws_name.clone(),
                                cx,
                            );
                        });
                    }),
            );

        let header = div()
            .flex()
            .items_start()
            .justify_between()
            .gap(px(12.0))
            .pb(px(14.0))
            .border_b_1()
            .border_color(theme.border_subtle)
            .child(header_left)
            .child(header_actions);

        // 1. Agent defaults group (Provider, Model, Thought level).
        let mut provider_values: Vec<Option<ProviderId>> = vec![None];

        let mut provider_options: Vec<SelectOption> = vec![SelectOption::new(tr!(
            cx,
            "settings.workspace_inherit_provider"
        ))];

        for provider in providers.iter().filter(|p| p.enabled) {
            provider_values.push(Some(provider.id.clone()));
            provider_options.push(SelectOption::new(provider.name.clone()));
        }

        let ws_for_prov_sel = ws_id.clone();

        let agent_group = SettingGroup::new()
            .title(tr!(cx, "settings.workspace_section_agent"))
            .row(
                SettingRow::new(tr!(cx, "settings.workspace_default_provider")).control(
                    value_select(
                        "settings-ws-provider",
                        provider_values,
                        provider_options,
                        &ws.default_provider_id,
                        self.open_select == Some(OpenWorkspaceSelect::Provider),
                        px(176.0),
                        cx.listener(|this, &open: &bool, _window, cx| {
                            let next = open.then_some(OpenWorkspaceSelect::Provider);

                            if this.open_select != next {
                                this.open_select = next;

                                cx.notify();
                            }
                        }),
                        cx.listener(
                            move |this, next_provider: &Option<ProviderId>, _window, cx| {
                                this.mutate_workspace(&ws_for_prov_sel, cx, |target| {
                                    target.default_provider_id.clone_from(next_provider);
                                });
                            },
                        ),
                    ),
                ),
            );

        // 2. Additional directories group.
        let mut dirs_body = div().flex().flex_col().gap(px(6.0));

        if ws.additional_dirs.is_empty() {
            dirs_body = dirs_body.child(
                div()
                    .text_size(px(12.0))
                    .text_color(theme.fg_muted)
                    .child(tr!(cx, "settings.workspace_additional_dirs_empty")),
            );
        } else {
            for (dir_idx, dir_path) in ws.additional_dirs.iter().enumerate() {
                let ws_for_rm = ws_id.clone();
                let dir_to_rm = dir_path.clone();

                dirs_body = dirs_body.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .px(px(10.0))
                        .py(px(5.0))
                        .rounded(px(8.0))
                        .border_1()
                        .border_color(theme.border_subtle)
                        .bg(theme.bg_frame)
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .min_w_0()
                                .child(
                                    Icon::new(IconName::Folder)
                                        .size(px(12.0))
                                        .color(theme.fg_muted),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .text_color(theme.fg_secondary)
                                        .truncate()
                                        .child(dir_path.clone()),
                                ),
                        )
                        .child(
                            IconButton::new(("settings-ws-rm-dir", dir_idx), IconName::X)
                                .size(UiSize::Xs)
                                .ghost()
                                .on_click(cx.listener(move |this, _event, _window, cx| {
                                    this.mutate_workspace(&ws_for_rm, cx, |target| {
                                        target.additional_dirs.retain(|d| d != &dir_to_rm);
                                    });
                                })),
                        ),
                );
            }
        }

        let ws_for_add_dir = ws_id.clone();

        let directories_group = SettingGroup::new()
            .title(tr!(cx, "settings.workspace_section_directories"))
            .row(
                SettingRow::new(tr!(cx, "settings.workspace_additional_dirs"))
                    .description(tr!(cx, "settings.workspace_additional_dirs_desc"))
                    .stacked()
                    .header_action(
                        Button::new("settings-ws-add-dir", tr!(cx, "settings.workspace_add_dir"))
                            .size(UiSize::Xs)
                            .secondary()
                            .icon(IconName::Plus)
                            .on_click(cx.listener(move |this, _event, _window, cx| {
                                this.pick_additional_dir(ws_for_add_dir.clone(), cx);
                            })),
                    )
                    .control(dirs_body),
            );

        // 3. Trust & Security group.
        let trust_policy = ws.trust_policy.unwrap_or(WorkspaceTrustPolicy::PreTrust);
        let ws_for_trust = ws_id.clone();

        let trust_ctrl: AnyElement = if let Some(record) = trust_record {
            let file_count = record.approved_files.len();

            let badge_label = if record.always_trust {
                tr!(cx, "settings.trust_status_always", count = file_count)
            } else {
                tr!(cx, "settings.trust_status_approved", count = file_count)
            };

            let ws_for_revoke = ws_id.clone();

            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(Badge::new(badge_label).tone(UiTone::Ok))
                .child(
                    Button::new("settings-ws-revoke-trust", tr!(cx, "settings.trust_revoke"))
                        .size(UiSize::Xs)
                        .secondary()
                        .on_click(cx.listener(move |this, _event, _window, cx| {
                            let res = this.store.update(cx, |store, cx| {
                                store.revoke_workspace_trust(&ws_for_revoke, cx)
                            });

                            match res {
                                Ok(_) => {
                                    let title = tr!(cx, "settings.trust_revoked");

                                    this.overlays.toast_info(title, None, cx);
                                }
                                Err(err) => {
                                    let title = tr!(cx, "settings.workspace_update_failed");

                                    this.overlays.toast_err(
                                        title,
                                        Some(SharedString::from(err.to_string())),
                                        cx,
                                    );
                                }
                            }
                        })),
                )
                .into_any_element()
        } else {
            Badge::new(tr!(cx, "settings.trust_status_none"))
                .tone(UiTone::Neutral)
                .into_any_element()
        };

        let entity_for_trust = cx.entity().downgrade();

        let security_group = SettingGroup::new()
            .title(tr!(cx, "settings.workspace_section_security"))
            .row(
                SettingRow::new(tr!(cx, "settings.workspace_trust_policy"))
                    .description(tr!(cx, "settings.workspace_trust_policy_desc"))
                    .control(enum_segmented_control(
                        "settings-ws-trust-policy",
                        &[
                            (
                                WorkspaceTrustPolicy::PreTrust,
                                tr!(cx, "settings.trust_policy_pre_trust"),
                            ),
                            (
                                WorkspaceTrustPolicy::AgentAsks,
                                tr!(cx, "settings.trust_policy_agent_asks"),
                            ),
                        ],
                        trust_policy,
                        move |policy, _window, cx| {
                            let ws_id = ws_for_trust.clone();

                            let _ = entity_for_trust.update(cx, |this, cx| {
                                this.mutate_workspace(&ws_id, cx, |target| {
                                    target.trust_policy = Some(policy);
                                });
                            });
                        },
                    )),
            )
            .row(
                SettingRow::new(tr!(cx, "settings.workspace_script_trust"))
                    .description(tr!(cx, "settings.workspace_script_trust_desc"))
                    .control(trust_ctrl),
            );

        div()
            .flex()
            .flex_col()
            .gap(px(16.0))
            .child(header)
            .child(agent_group)
            .child(directories_group)
            .child(security_group)
            .into_any_element()
    }

    fn render_global_defaults_detail(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let store = self.store.read(cx);
        let auto_pre_trust = store.preferences().auto_pre_trust_workspaces;
        let has_workspaces = !store.workspaces().is_empty();
        let overlays_add = self.overlays.clone();

        let header = div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .pb(px(14.0))
            .border_b_1()
            .border_color(theme.border_subtle)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        Icon::new(IconName::Shield)
                            .size(px(19.0))
                            .color(theme.fg_primary),
                    )
                    .child(
                        div()
                            .debug_selector(|| "workspace-detail-title".to_string())
                            .text_size(px(16.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.fg_primary)
                            .child(tr!(cx, "settings.workspace_global_defaults")),
                    ),
            );

        let global_trust = SettingGroup::new().row(pref_toggle_row(
            "settings-ws-auto-pre-trust",
            tr!(cx, "settings.auto_pre_trust"),
            Some(tr!(cx, "settings.auto_pre_trust_desc")),
            auto_pre_trust,
            None,
            &self.store,
            AppState::set_auto_pre_trust_workspaces,
        ));

        let mut col = div()
            .flex()
            .flex_col()
            .gap(px(16.0))
            .child(header)
            .child(global_trust);

        if !has_workspaces {
            col = col.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .px(px(16.0))
                    .py(px(14.0))
                    .rounded(px(12.0))
                    .border_1()
                    .border_color(theme.border_subtle)
                    .bg(theme.bg_frame)
                    .child(
                        div()
                            .text_size(px(12.5))
                            .text_color(theme.fg_muted)
                            .child(tr!(cx, "settings.workspaces_empty")),
                    )
                    .child(
                        Button::new("settings-ws-empty-add", tr!(cx, "workspace.add"))
                            .size(UiSize::Sm)
                            .secondary()
                            .icon(IconName::Plus)
                            .on_click(move |_event, _window, cx| {
                                overlays_add.update(cx, |overlays, cx| {
                                    overlays.open_add_workspace(cx);
                                });
                            }),
                    ),
            );
        }

        col.into_any_element()
    }
}

impl Render for WorkspacesSettingsPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (workspace_count, selected_workspace) = {
            let store = self.store.read(cx);
            let workspaces = store.workspaces();

            let selected = self
                .selected_workspace_id()
                .and_then(|id| workspaces.iter().find(|ws| &ws.id == id).cloned());

            (workspaces.len(), selected)
        };

        let detail_body = match (&self.selection, selected_workspace) {
            (WorkspaceRailSelection::Workspace(_), Some(ws)) => {
                self.render_workspace_detail(ws, cx)
            }
            _ => self.render_global_defaults_detail(cx),
        };

        let (toolbar_left, toolbar_right) = self.render_toolbar_sides(workspace_count, cx);

        MasterDetailLayout::new(
            "settings-workspaces-panel",
            self.rail_scroll.clone(),
            self.render_master_rail(cx),
            self.detail_scroll.clone(),
            detail_body,
        )
        .debug_selector(|| "settings-workspaces-panel".to_string())
        .toolbar_bar(toolbar_left, toolbar_right)
        .rail_width(px(224.0))
        .rail_scroll_id("workspaces-rail-scroll")
        .detail_scroll_id("workspaces-detail-scroll")
        .detail_padding(px(20.0), px(18.0))
        .on_detail_mouse_down(cx.listener(|this, _event, _window, cx| {
            if this.open_select.take().is_some() {
                cx.notify();
            }
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::fs;
    use std::rc::Rc;

    use gpui::TestAppContext;
    use nmd_ui::ToastTone;
    use tempfile::TempDir;

    use super::*;
    use crate::app_runtime::AppRuntime;
    use crate::views::test_support::{init_test_app, mount_main_view};

    #[gpui::test]
    async fn workspaces_panel_reselect_hide_return_path_cancel_and_save_failure(
        cx: &mut TestAppContext,
    ) {
        init_test_app(cx);

        let dir = TempDir::new().unwrap();
        let ws_dir = dir.path().join("ws-main");
        let extra_dir = dir.path().join("ws-extra");

        fs::create_dir_all(&ws_dir).unwrap();
        fs::create_dir_all(&extra_dir).unwrap();

        let runtime = AppRuntime::open_in_memory(dir.path()).unwrap();
        let (view, visual_cx) = mount_main_view(runtime, cx);

        let (store, overlays, settings_dialog, panel) = view.read_with(visual_cx, |v, app| {
            let dlg = v.settings_dialog().clone();

            (
                v.state().clone(),
                v.overlays().clone(),
                dlg.clone(),
                dlg.read(app).workspaces_panel_for_test().clone(),
            )
        });

        let ws = store.update(visual_cx, |store, cx| {
            store
                .add_workspace(ws_dir.display().to_string(), Some("Alpha".into()), cx)
                .unwrap()
        });

        overlays.update(visual_cx, |o, cx| o.open_settings(cx));

        settings_dialog.update(visual_cx, |dlg, cx| {
            dlg.set_section_for_test(SettingsSection::Workspaces, cx);
        });

        visual_cx.run_until_parked();

        // Start inline rename with uncommitted text; reselecting the same workspace keeps it
        // open without extra notifications.
        visual_cx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                p.begin_rename(&ws, window, cx);

                p.rename_input
                    .update(cx, |input, cx| input.set_value("Draft Name", cx));
            });
        });

        visual_cx.run_until_parked();

        let notify_count = Rc::new(Cell::new(0));
        let observed = notify_count.clone();

        let _sub = visual_cx
            .update(|_, cx| cx.observe(&panel, move |_, _| observed.set(observed.get() + 1)));

        panel.update(visual_cx, |p, cx| p.select_workspace(ws.id.clone(), cx));

        assert_eq!(notify_count.get(), 0);

        panel.read_with(visual_cx, |p, cx| {
            assert!(p.renaming);
            assert_eq!(p.rename_input.read(cx).text(), "Draft Name");
        });

        assert_eq!(
            store.read_with(visual_cx, |s, _| s.workspaces()[0].name.clone()),
            "Alpha"
        );

        // Save failure on empty rename shows warning toast and keeps rename open.
        panel.update(visual_cx, |p, cx| {
            p.rename_input
                .update(cx, |input, cx| input.set_value("   ", cx));

            p.commit_rename(cx);
        });

        visual_cx.run_until_parked();

        panel.read_with(visual_cx, |p, _| assert!(p.renaming));

        assert_eq!(
            overlays.read_with(visual_cx, |o, cx| o
                .toasts
                .read(cx)
                .entries()
                .back()
                .map(|e| e.tone)),
            Some(ToastTone::Warning)
        );

        // Store save failure surfaces error toast and returns Some(false).
        let failed = panel.update(visual_cx, |p, cx| {
            p.mutate_workspace(&ws.id, cx, |target| target.name.clear())
        });

        assert_eq!(failed, Some(false));
        assert_eq!(
            overlays.read_with(visual_cx, |o, cx| o
                .toasts
                .read(cx)
                .entries()
                .back()
                .map(|e| e.tone)),
            Some(ToastTone::Error)
        );

        // Leaving Workspaces closes transient popovers/rename; returning keeps selection clean.
        panel.update(visual_cx, |p, _| {
            p.open_select = Some(OpenWorkspaceSelect::Provider);
        });

        settings_dialog.update(visual_cx, |dlg, cx| {
            dlg.set_section_for_test(SettingsSection::General, cx);
        });

        visual_cx.run_until_parked();

        panel.read_with(visual_cx, |p, _| {
            assert!(!p.renaming);
            assert!(p.open_select.is_none());
        });

        settings_dialog.update(visual_cx, |dlg, cx| {
            dlg.set_section_for_test(SettingsSection::Workspaces, cx);
        });

        visual_cx.run_until_parked();

        panel.read_with(visual_cx, |p, _| {
            assert_eq!(p.selected_workspace_id(), Some(&ws.id));
            assert!(!p.renaming);
        });

        // Canceling extra-dir picker leaves workspace untouched; picking persists the directory.
        let updated_at_before = store.read_with(visual_cx, |s, _| s.workspaces()[0].updated_at_ms);

        panel.update(visual_cx, |p, cx| p.pick_additional_dir(ws.id.clone(), cx));

        assert!(visual_cx.did_prompt_for_paths());

        visual_cx.simulate_path_prompt_response(|_| None);
        visual_cx.run_until_parked();

        assert_eq!(
            store.read_with(visual_cx, |s, _| s.workspaces()[0].updated_at_ms),
            updated_at_before
        );
        assert!(store.read_with(visual_cx, |s, _| {
            s.workspaces()[0].additional_dirs.is_empty()
        }));

        panel.update(visual_cx, |p, cx| p.pick_additional_dir(ws.id.clone(), cx));

        assert!(visual_cx.did_prompt_for_paths());

        visual_cx.simulate_path_prompt_response({
            let extra = extra_dir.clone();

            move |_| Some(vec![extra])
        });

        visual_cx.run_until_parked();

        assert_eq!(
            store.read_with(visual_cx, |s, _| s.workspaces()[0].additional_dirs.clone()),
            vec![extra_dir.display().to_string()]
        );
    }
}
