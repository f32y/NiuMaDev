//! Master-detail Workspaces settings panel mirroring the Providers split layout:
//! top summary toolbar, left workspace + global-defaults rail, and right detail editor.

use gpui::{
    AnyElement, AppContext, Context, Entity, Focusable, FontWeight, InteractiveElement,
    IntoElement, MouseButton, ParentElement, PathPromptOptions, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Window, div, point, px,
};
use nmt_protocol::id::{ProviderId, WorkspaceId};
use nmt_protocol::trust::WorkspaceTrustPolicy;
use nmt_protocol::workspace::WorkspaceConfig;
use nmt_runtime::provider_ops::build_prestart_config_options;
use nmt_ui::{
    ActiveTheme, Badge, Button, Divider, Icon, IconButton, IconName, OVERLAY_PRIORITY_DIALOG,
    Scrollbar, SegmentOption, SegmentedControl, Select, SelectAlign, SelectOption, SettingGroup,
    SettingRow, TextInputEvent, TextInputView, Theme, ToastTone, ToggleSwitch, UiLocale, UiSize,
    UiTone, tooltip_text, tr,
};

use super::ShellOverlayState;
use crate::app_store::AppStore;

const WORKSPACES_SELECT_PRIORITY: usize = OVERLAY_PRIORITY_DIALOG + 5;

const THOUGHT_LEVELS: &[(&str, Option<&str>)] = &[
    ("Auto", None),
    ("Low", Some("low")),
    ("Medium", Some("medium")),
    ("High", Some("high")),
    ("Max", Some("max")),
];

#[derive(Clone, Debug, PartialEq, Eq)]
enum WorkspaceRailSelection {
    Workspace(WorkspaceId),
    GlobalDefaults,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OpenWorkspaceSelect {
    Provider,
    Model,
    Thought,
}

pub(crate) struct WorkspacesSettingsPanel {
    store: Entity<AppStore>,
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
        store: Entity<AppStore>,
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

        let rename_input = cx.new(|cx| {
            TextInputView::new(cx)
                .rounded_rect()
                .placeholder(tr!(cx, "workspace.name_placeholder"))
        });

        let rename_sub = cx.subscribe(&rename_input, |this, _input, event, cx| match event {
            TextInputEvent::Submit(_) => this.commit_rename(cx),
            TextInputEvent::Escape => this.cancel_rename(cx),
            TextInputEvent::Changed(_) => {}
        });

        let store_sub = cx.observe(&store, |this, store, cx| {
            this.reconcile_selection(&store, cx);

            cx.notify();
        });

        let theme_sub = cx.observe_global::<Theme>(|_this, cx| cx.notify());
        let locale_sub = cx.observe_global::<UiLocale>(|_this, cx| cx.notify());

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
            _subscriptions: vec![rename_sub, store_sub, theme_sub, locale_sub],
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

    pub(crate) fn select_workspace_by_id(
        &mut self,
        workspace_id: WorkspaceId,
        cx: &mut Context<Self>,
    ) {
        self.select_workspace(workspace_id, cx);
    }

    #[cfg(test)]
    pub(crate) fn select_workspace_for_test(&mut self, id: WorkspaceId, cx: &mut Context<Self>) {
        self.select_workspace(id, cx);
    }

    #[cfg(test)]
    pub(crate) fn select_global_defaults_for_test(&mut self, cx: &mut Context<Self>) {
        self.select_global_defaults(cx);
    }

    fn reconcile_selection(&mut self, store: &Entity<AppStore>, cx: &mut Context<Self>) {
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

    fn select_workspace(&mut self, workspace_id: WorkspaceId, cx: &mut Context<Self>) {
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
            self.overlays.update(cx, |overlays, cx| {
                overlays.push_toast(
                    ToastTone::Warning,
                    tr!(cx, "settings.workspace_name_required"),
                    None,
                    cx,
                );
            });

            return;
        }

        let Some(mut workspace) = self
            .store
            .read(cx)
            .workspaces()
            .iter()
            .find(|ws| ws.id == ws_id)
            .cloned()
        else {
            self.renaming = false;

            cx.notify();

            return;
        };

        workspace.name = next_name;

        let res = self
            .store
            .update(cx, |store, cx| store.update_workspace(workspace, cx));

        match res {
            Ok(_) => {
                self.renaming = false;

                cx.notify();
            }
            Err(err) => {
                self.overlays.update(cx, |overlays, cx| {
                    overlays.push_toast(
                        ToastTone::Error,
                        tr!(cx, "settings.workspace_update_failed"),
                        Some(SharedString::from(err.to_string())),
                        cx,
                    );
                });
            }
        }
    }

    fn mutate_workspace(
        &mut self,
        workspace_id: &WorkspaceId,
        cx: &mut Context<Self>,
        mutate: impl FnOnce(&mut WorkspaceConfig),
    ) {
        let Some(mut workspace) = self
            .store
            .read(cx)
            .workspaces()
            .iter()
            .find(|ws| &ws.id == workspace_id)
            .cloned()
        else {
            return;
        };

        mutate(&mut workspace);

        if let Err(err) = self
            .store
            .update(cx, |store, cx| store.update_workspace(workspace, cx))
        {
            self.overlays.update(cx, |overlays, cx| {
                overlays.push_toast(
                    ToastTone::Error,
                    tr!(cx, "settings.workspace_update_failed"),
                    Some(SharedString::from(err.to_string())),
                    cx,
                );
            });
        }
    }

    fn pick_additional_dir(&mut self, workspace_id: WorkspaceId, cx: &mut Context<Self>) {
        let prompt = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(tr!(cx, "settings.workspace_pick_extra_dir")),
            file_types: Vec::new(),
        });

        let store = self.store.clone();
        let overlays = self.overlays.clone();

        cx.spawn(async move |_this, cx| {
            let Ok(Ok(Some(paths))) = prompt.await else {
                return;
            };

            let Some(path) = paths.into_iter().next() else {
                return;
            };

            let dir_str = path.display().to_string();

            store.update(cx, |store, cx| {
                let Some(mut workspace) = store
                    .workspaces()
                    .iter()
                    .find(|ws| ws.id == workspace_id)
                    .cloned()
                else {
                    return;
                };

                workspace.additional_dirs.push(dir_str);

                if let Err(err) = store.update_workspace(workspace, cx) {
                    overlays.update(cx, |overlays, cx| {
                        overlays.push_toast(
                            ToastTone::Error,
                            tr!(cx, "settings.workspace_update_failed"),
                            Some(SharedString::from(err.to_string())),
                            cx,
                        );
                    });
                }
            });
        })
        .detach();
    }

    fn render_toolbar(&self, workspace_count: usize, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let overlays_add = self.overlays.clone();

        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .px(px(18.0))
            .py(px(10.0))
            .border_b_1()
            .border_color(theme.border_subtle)
            .bg(theme.bg_panel)
            .child(
                div().flex().items_center().gap(px(10.0)).child(
                    Badge::new(tr!(cx, "workspace.count", count = workspace_count))
                        .tone(UiTone::Neutral),
                ),
            )
            .child(
                Button::new("settings-add-workspace", tr!(cx, "workspace.add"))
                    .size(UiSize::Sm)
                    .primary()
                    .icon(IconName::Plus)
                    .on_click(move |_event, _window, cx| {
                        overlays_add.update(cx, |overlays, cx| {
                            overlays.open_add_workspace(cx);
                        });
                    }),
            )
            .into_any_element()
    }

    fn render_master_rail(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let store = self.store.read(cx);
        let workspaces = store.workspaces().to_vec();
        let active_workspace_id = store.active_workspace_id().cloned();
        let hover_bg = theme.bg_control_hover;

        let mut list = div().flex().flex_col().gap(px(4.0)).p(px(10.0)).child(
            div()
                .px(px(8.0))
                .pb(px(4.0))
                .text_size(px(10.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.fg_muted)
                .child(tr!(cx, "settings.workspaces")),
        );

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

                let mut title_row = div().flex().items_center().gap(px(5.0)).min_w_0().child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(12.5))
                        .font_weight(if selected {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::MEDIUM
                        })
                        .text_color(theme.fg_primary)
                        .child(ws.name.clone()),
                );

                if is_active {
                    title_row = title_row.child(
                        Badge::new(tr!(cx, "settings.workspace_active_badge")).tone(UiTone::Accent),
                    );
                }

                let mut row = div()
                    .id(("workspace-rail-row", index))
                    .debug_selector({
                        let id = ws.id.clone();

                        move || format!("workspace-rail-row:{}", id.as_str())
                    })
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .w_full()
                    .px(px(9.0))
                    .py(px(8.0))
                    .rounded(px(9.0))
                    .cursor_pointer()
                    .hover(move |style| style.bg(hover_bg))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.select_workspace(ws_id_select.clone(), cx);
                    }))
                    .child(
                        Icon::new(IconName::Folder)
                            .size(px(15.0))
                            .color(if selected {
                                theme.fg_primary
                            } else {
                                theme.fg_muted
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .flex_1()
                            .min_w_0()
                            .child(title_row)
                            .child(
                                div()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .text_size(px(11.0))
                                    .text_color(theme.fg_muted)
                                    .child(ws.root_path.clone()),
                            ),
                    );

                if selected {
                    row = row.bg(theme.bg_control);
                }

                list = list.child(row);
            }
        }

        let global_selected = self.selection == WorkspaceRailSelection::GlobalDefaults;

        let mut global_row =
            div()
                .id("workspace-rail-global")
                .debug_selector(|| "workspace-rail-global".to_string())
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .w_full()
                .px(px(9.0))
                .py(px(8.0))
                .rounded(px(9.0))
                .cursor_pointer()
                .hover(move |style| style.bg(hover_bg))
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.select_global_defaults(cx);
                }))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .min_w_0()
                        .child(Icon::new(IconName::Shield).size(px(15.0)).color(
                            if global_selected {
                                theme.fg_primary
                            } else {
                                theme.fg_muted
                            },
                        ))
                        .child(
                            div()
                                .min_w_0()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .text_size(px(12.5))
                                .font_weight(if global_selected {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::MEDIUM
                                })
                                .text_color(if global_selected {
                                    theme.fg_primary
                                } else {
                                    theme.fg_muted
                                })
                                .child(tr!(cx, "settings.workspace_global_defaults")),
                        ),
                );

        if global_selected {
            global_row = global_row.bg(theme.bg_control);
        }

        list = list
            .child(div().my(px(6.0)).child(Divider::horizontal()))
            .child(
                div()
                    .px(px(8.0))
                    .pb(px(4.0))
                    .text_size(px(10.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.fg_muted)
                    .child(tr!(cx, "providers_page.rail_shared")),
            )
            .child(global_row);

        div()
            .relative()
            .w(px(224.0))
            .flex_shrink_0()
            .h_full()
            .border_r_1()
            .border_color(theme.border_subtle)
            .bg(theme.bg_canvas)
            .child(
                div()
                    .id("workspaces-rail-scroll")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.rail_scroll)
                    .child(list),
            )
            .child(Scrollbar::vertical(self.rail_scroll.clone()))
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
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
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

        let header = div()
            .flex()
            .items_start()
            .justify_between()
            .gap(px(12.0))
            .pb(px(14.0))
            .border_b_1()
            .border_color(theme.border_subtle)
            .child(header_left)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .flex_shrink_0()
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
                    ),
            );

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

        let selected_provider_index = provider_values
            .iter()
            .position(|val| val == &ws.default_provider_id)
            .unwrap_or(0);

        let effective_provider = ws
            .default_provider_id
            .as_ref()
            .and_then(|id| store.provider_by_id(id))
            .or_else(|| store.default_provider());

        let ws_for_prov_sel = ws_id.clone();

        let mut model_values: Vec<Option<String>> = vec![None];

        let mut model_options: Vec<SelectOption> =
            vec![SelectOption::new(tr!(cx, "providers_page.model_auto"))];

        if let Some(provider) = effective_provider {
            let discovered = store.provider_models(&provider.id);

            let config_options =
                build_prestart_config_options(provider, discovered, None, None, None, None);

            if let Some(model_opt) = config_options.iter().find(|opt| opt.id == "model") {
                for choice in &model_opt.options {
                    model_values.push(Some(choice.value.clone()));
                    model_options.push(SelectOption::new(choice.name.clone()));
                }
            }
        }

        if let Some(saved_model) = &ws.default_model
            && !model_values
                .iter()
                .any(|val| val.as_deref() == Some(saved_model.as_str()))
        {
            model_values.push(Some(saved_model.clone()));
            model_options.push(SelectOption::new(saved_model.clone()));
        }

        let selected_model_index = model_values
            .iter()
            .position(|val| val == &ws.default_model)
            .unwrap_or(0);

        let ws_for_model_sel = ws_id.clone();

        let thought_options: Vec<SelectOption> = THOUGHT_LEVELS
            .iter()
            .map(|&(label, val)| {
                if val.is_none() {
                    SelectOption::new(tr!(cx, "providers_page.effort_auto"))
                } else {
                    SelectOption::new(label)
                }
            })
            .collect();

        let selected_thought_index = THOUGHT_LEVELS
            .iter()
            .position(|&(_, val)| val == ws.default_thought_level.as_deref())
            .unwrap_or(0);

        let ws_for_thought_sel = ws_id.clone();

        let agent_group = SettingGroup::new()
            .title(tr!(cx, "settings.workspace_section_agent"))
            .row(
                SettingRow::new(tr!(cx, "settings.workspace_default_provider"))
                    .description(tr!(cx, "settings.workspace_default_provider_desc"))
                    .control(
                        Select::new(
                            "settings-ws-provider",
                            provider_options,
                            selected_provider_index,
                            self.open_select == Some(OpenWorkspaceSelect::Provider),
                        )
                        .align(SelectAlign::Right)
                        .min_width(px(176.0))
                        .priority(WORKSPACES_SELECT_PRIORITY)
                        .on_open_change(cx.listener(|this, &open: &bool, _window, cx| {
                            this.open_select = open.then_some(OpenWorkspaceSelect::Provider);

                            cx.notify();
                        }))
                        .on_select(cx.listener(
                            move |this, &sel_idx: &usize, _window, cx| {
                                this.open_select = None;

                                let next_provider = provider_values.get(sel_idx).cloned().flatten();

                                this.mutate_workspace(&ws_for_prov_sel, cx, |target| {
                                    if target.default_provider_id != next_provider {
                                        target.default_provider_id = next_provider;
                                        target.default_model = None;
                                    }
                                });
                            },
                        )),
                    ),
            )
            .row(
                SettingRow::new(tr!(cx, "settings.workspace_default_model"))
                    .description(tr!(cx, "settings.workspace_default_model_desc"))
                    .control(
                        Select::new(
                            "settings-ws-model",
                            model_options,
                            selected_model_index,
                            self.open_select == Some(OpenWorkspaceSelect::Model),
                        )
                        .align(SelectAlign::Right)
                        .min_width(px(176.0))
                        .priority(WORKSPACES_SELECT_PRIORITY)
                        .on_open_change(cx.listener(|this, &open: &bool, _window, cx| {
                            this.open_select = open.then_some(OpenWorkspaceSelect::Model);

                            cx.notify();
                        }))
                        .on_select(cx.listener(
                            move |this, &sel_idx: &usize, _window, cx| {
                                this.open_select = None;

                                let next_model = model_values.get(sel_idx).cloned().flatten();

                                this.mutate_workspace(&ws_for_model_sel, cx, |target| {
                                    target.default_model = next_model;
                                });
                            },
                        )),
                    ),
            )
            .row(
                SettingRow::new(tr!(cx, "settings.workspace_default_thought"))
                    .description(tr!(cx, "settings.workspace_default_thought_desc"))
                    .control(
                        Select::new(
                            "settings-ws-thought",
                            thought_options,
                            selected_thought_index,
                            self.open_select == Some(OpenWorkspaceSelect::Thought),
                        )
                        .align(SelectAlign::Right)
                        .min_width(px(150.0))
                        .priority(WORKSPACES_SELECT_PRIORITY)
                        .on_open_change(cx.listener(|this, &open: &bool, _window, cx| {
                            this.open_select = open.then_some(OpenWorkspaceSelect::Thought);

                            cx.notify();
                        }))
                        .on_select(cx.listener(
                            move |this, &sel_idx: &usize, _window, cx| {
                                this.open_select = None;

                                let next_level = THOUGHT_LEVELS
                                    .get(sel_idx)
                                    .and_then(|&(_, val)| val)
                                    .map(str::to_string);

                                this.mutate_workspace(&ws_for_thought_sel, cx, |target| {
                                    target.default_thought_level = next_level;
                                });
                            },
                        )),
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
        let trust_index = match ws.trust_policy {
            Some(WorkspaceTrustPolicy::AgentAsks) => 1,
            _ => 0,
        };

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
                                    this.overlays.update(cx, |overlays, cx| {
                                        overlays.push_toast(
                                            ToastTone::Info,
                                            tr!(cx, "settings.trust_revoked"),
                                            None,
                                            cx,
                                        );
                                    });
                                }
                                Err(err) => {
                                    this.overlays.update(cx, |overlays, cx| {
                                        overlays.push_toast(
                                            ToastTone::Error,
                                            tr!(cx, "settings.workspace_update_failed"),
                                            Some(SharedString::from(err.to_string())),
                                            cx,
                                        );
                                    });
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

        let security_group = SettingGroup::new()
            .title(tr!(cx, "settings.workspace_section_security"))
            .row(
                SettingRow::new(tr!(cx, "settings.workspace_trust_policy"))
                    .description(tr!(cx, "settings.workspace_trust_policy_desc"))
                    .control(
                        SegmentedControl::new(
                            "settings-ws-trust-policy",
                            vec![
                                SegmentOption::text(tr!(cx, "settings.trust_policy_pre_trust")),
                                SegmentOption::text(tr!(cx, "settings.trust_policy_agent_asks")),
                            ],
                            trust_index,
                        )
                        .on_select(cx.listener(
                            move |this, &sel_idx: &usize, _window, cx| {
                                let policy = if sel_idx == 1 {
                                    Some(WorkspaceTrustPolicy::AgentAsks)
                                } else {
                                    Some(WorkspaceTrustPolicy::PreTrust)
                                };

                                this.mutate_workspace(&ws_for_trust, cx, |target| {
                                    target.trust_policy = policy;
                                });
                            },
                        )),
                    ),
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
        let store_trust = self.store.clone();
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
            )
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(theme.fg_muted)
                    .child(tr!(cx, "settings.workspace_global_defaults_desc")),
            );

        let global_trust = SettingGroup::new().row(
            SettingRow::new(tr!(cx, "settings.auto_pre_trust"))
                .description(tr!(cx, "settings.auto_pre_trust_desc"))
                .control(
                    ToggleSwitch::new("settings-ws-auto-pre-trust", auto_pre_trust).on_toggle(
                        move |&checked, _window, cx| {
                            store_trust.update(cx, |store, cx| {
                                store.set_auto_pre_trust_workspaces(checked, cx);
                            });
                        },
                    ),
                ),
        );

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

        let detail_pane = div()
            .relative()
            .flex_1()
            .min_w_0()
            .h_full()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _event, _window, cx| {
                    if this.open_select.take().is_some() {
                        cx.notify();
                    }
                }),
            )
            .child(
                div()
                    .id("workspaces-detail-scroll")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.detail_scroll)
                    .px(px(20.0))
                    .py(px(18.0))
                    .child(detail_body),
            )
            .child(Scrollbar::vertical(self.detail_scroll.clone()));

        div()
            .id("settings-workspaces-panel")
            .debug_selector(|| "settings-workspaces-panel".to_string())
            .flex()
            .flex_col()
            .size_full()
            .min_w_0()
            .min_h_0()
            .child(self.render_toolbar(workspace_count, cx))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .child(self.render_master_rail(cx))
                    .child(detail_pane),
            )
    }
}
