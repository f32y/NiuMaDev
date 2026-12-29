//! Opt-in top workspace selector & read-only Git branch header bar for `ComposerView`
//! (used on the dedicated `NewChat` surface).

use std::rc::Rc;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    Anchor, AnyElement, Context, ElementId, FontWeight, InteractiveElement, IntoElement,
    MouseButton, ParentElement, SharedString, StatefulInteractiveElement, Styled, Window, div,
    point, px,
};
use nmd_chat_ui::{ComposerCardShell, format_git_branch_display};
use nmd_i18n::tr;
use nmd_protocol::workspace::WorkspaceGitBranch;
use nmd_storage::records::WorkspaceConfig;
use nmd_ui::{
    ActiveTheme, Divider, Icon, IconName, OVERLAY_PRIORITY_SELECT, OverlayAction, OverlayPlacement,
    ScrollArea, StyledExt, anchored_overlay, blend_hsla, dropdown_trigger_pill, h_stack,
    menu_option_row, tooltip_text, transient_popover_surface, v_flex,
};

use crate::views::composer_view::layout::dropdown_state;
use crate::views::composer_view::{ActiveDropdown, ComposerEvent, ComposerView};
use crate::views::workspace_icon::WorkspaceIcon;

/// Extra vertical height contributed by the outer workspace selector tray around `ComposerCardShell`.
pub(super) const WORKSPACE_PICKER_TRAY_EXTRA_HEIGHT: f32 = 40.0;

const WORKSPACE_MENU_MAX_HEIGHT_PX: f32 = 300.0;

impl ComposerView {
    pub fn with_workspace_picker(mut self, cx: &mut Context<Self>) -> Self {
        self.workspace_picker_enabled = true;
        self.last_reported_height = self.desired_height(cx);
        self
    }

    pub fn sync_workspace_picker(
        &mut self,
        workspaces: Vec<WorkspaceConfig>,
        cx: &mut Context<Self>,
    ) {
        if self.workspace_picker_workspaces != workspaces {
            self.workspace_picker_workspaces = workspaces;
            cx.notify();
        }
    }

    pub fn set_workspace_git_branch(
        &mut self,
        branch: Option<WorkspaceGitBranch>,
        cx: &mut Context<Self>,
    ) {
        if self.workspace_picker_git_branch != branch {
            self.workspace_picker_git_branch = branch;
            cx.notify();
        }
    }

    pub(super) fn is_workspace_missing(&self) -> bool {
        self.workspace_picker_enabled && self.session.workspace.is_none()
    }

    #[cfg(test)]
    pub(crate) fn is_workspace_dropdown_open_for_test(&self) -> bool {
        matches!(
            self.dropdown.current(),
            Some((ActiveDropdown::Workspace, true))
        )
    }

    #[cfg(test)]
    pub(crate) fn open_workspace_dropdown_for_test(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_dropdown_open(ActiveDropdown::Workspace, true, Some(window), cx);
    }

    #[cfg(test)]
    pub(crate) fn workspace_picker_count_for_test(&self) -> usize {
        self.workspace_picker_workspaces.len()
    }

    pub(super) fn render_workspace_tray(
        &self,
        card: ComposerCardShell,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();

        let tray_bg = if theme.is_dark() {
            blend_hsla(theme.bg_canvas, theme.bg_popover, 0.35)
        } else {
            theme.bg_frame
        };

        let header = h_stack(4.0)
            .w_full()
            .h(px(32.0))
            .px(px(6.0))
            .child(self.render_workspace_selector(tray_bg, window, cx))
            .children(self.render_workspace_git_branch(cx));

        v_flex()
            .w_full()
            .surface(23.0, theme.border_subtle, tray_bg)
            .pt(px(2.0))
            .px(px(3.0))
            .pb(px(3.0))
            .child(header)
            .child(card)
            .into_any_element()
    }

    fn render_workspace_selector(
        &self,
        tray_bg: gpui::Hsla,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let (mounted, open) = dropdown_state(&self.dropdown, ActiveDropdown::Workspace);
        let selected_ws = self.session.workspace.as_ref();

        let trigger_leading: AnyElement = match selected_ws {
            Some(ws) => WorkspaceIcon::from_workspace(ws)
                .size(px(14.0))
                .color(theme.fg_secondary)
                .cutout_bg(if open { theme.bg_control } else { tray_bg })
                .into_any_element(),
            None => Icon::new(IconName::Folder)
                .size(px(14.0))
                .color(theme.fg_muted)
                .into_any_element(),
        };

        let trigger_label = match selected_ws {
            Some(ws) => SharedString::from(ws.name.clone()),
            None => tr!(cx, "composer.select_workspace"),
        };

        let label_color = if selected_ws.is_some() {
            theme.fg_primary
        } else {
            theme.fg_muted
        };

        let trigger_content = h_stack(6.0).min_w_0().child(trigger_leading).child(
            div()
                .min_w_0()
                .truncate()
                .text_color(label_color)
                .child(trigger_label),
        );

        let this_open = cx.entity();

        let on_open: OverlayAction = Rc::new(move |window, cx| {
            this_open.update(cx, |this, cx| {
                this.set_dropdown_open(ActiveDropdown::Workspace, true, Some(window), cx);
            });
        });

        let trigger = dropdown_trigger_pill(
            SharedString::new_static("composer-workspace-select"),
            open,
            false,
            true,
            false,
            px(0.0),
            Some(px(240.0)),
            trigger_content.into_any_element(),
            Some(on_open),
            theme,
        );

        let root = v_flex().items_start().child(trigger);

        if !mounted {
            return root.into_any_element();
        }

        let this_dismiss = cx.entity();

        let on_dismiss: OverlayAction = Rc::new(move |window, cx| {
            this_dismiss.update(cx, |this, cx| {
                this.set_dropdown_open(ActiveDropdown::Workspace, false, Some(window), cx);
            });
        });

        let max_scroll_h = px((f32::from(window.viewport_size().height) - 120.0)
            .clamp(120.0, WORKSPACE_MENU_MAX_HEIGHT_PX));

        let mut popover = transient_popover_surface(theme, open, false, Some(on_dismiss))
            .debug_selector(|| "composer-workspace-menu".to_string())
            .flex()
            .flex_col()
            .min_w(px(228.0))
            .max_w(px(320.0))
            .overflow_hidden();

        if !self.workspace_picker_workspaces.is_empty() {
            let mut list = ScrollArea::bounded(
                ElementId::from(SharedString::new_static("composer-workspace-scroll")),
                max_scroll_h,
            )
            .gap(px(2.0))
            .p(px(5.0));

            for (index, ws) in self.workspace_picker_workspaces.iter().enumerate() {
                let is_selected = selected_ws.is_some_and(|cur| cur.id == ws.id);
                let ws_id = ws.id.clone();
                let ws_debug_id = ws.id.clone();
                let row_group = SharedString::from(format!("composer-ws-opt-{index}"));

                let row_bg = if is_selected {
                    theme.bg_control
                } else {
                    theme.bg_popover
                };

                let leading = WorkspaceIcon::from_workspace(ws)
                    .size(px(14.5))
                    .color(if is_selected {
                        theme.fg_primary
                    } else {
                        theme.fg_muted
                    })
                    .cutout_bg(row_bg)
                    .cutout_group_hover_bg(row_group.clone(), theme.bg_control);

                let left = h_stack(8.0).flex_min_w_0().child(leading).child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_size(px(13.0))
                        .font_weight(FontWeight::NORMAL)
                        .text_color(theme.fg_primary)
                        .child(ws.name.clone()),
                );

                let trailing = is_selected.then(|| {
                    h_stack(0.0).flex_shrink_0().child(
                        Icon::new(IconName::Check)
                            .size(px(14.0))
                            .color(theme.fg_primary),
                    )
                });

                let this_select = cx.entity();

                let row = menu_option_row(
                    ("composer-workspace-item", index),
                    px(10.0),
                    left,
                    trailing,
                    is_selected.then_some(theme.bg_control),
                    Some(theme.bg_control),
                )
                .group(row_group)
                .debug_selector(move || format!("composer-workspace-item:{}", ws_debug_id.as_str()))
                .py(px(7.0))
                .cursor_pointer()
                .when(open, |row| {
                    row.on_mouse_down(MouseButton::Left, move |_, window, cx| {
                        cx.stop_propagation();
                        let ws_id = ws_id.clone();

                        this_select.update(cx, |this, cx| {
                            if this.session.workspace.as_ref().map(|w| &w.id) != Some(&ws_id) {
                                cx.emit(ComposerEvent::SelectWorkspace(ws_id));
                            }

                            this.set_dropdown_open(
                                ActiveDropdown::Workspace,
                                false,
                                Some(window),
                                cx,
                            );

                            this.focus_input(window, cx);
                        });
                    })
                });

                list = list.child(row);
            }

            popover = popover.child(list).child(Divider::horizontal());
        }

        let this_add = cx.entity();

        let add_row = menu_option_row(
            SharedString::new_static("composer-workspace-add"),
            px(10.0),
            h_stack(8.0)
                .flex_min_w_0()
                .child(
                    Icon::new(IconName::Plus)
                        .size(px(14.0))
                        .color(theme.fg_muted),
                )
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_size(px(13.0))
                        .font_weight(FontWeight::NORMAL)
                        .text_color(theme.fg_primary)
                        .child(tr!(cx, "workspace.add")),
                ),
            None,
            None,
            Some(theme.bg_control),
        )
        .debug_selector(|| "composer-workspace-add".to_string())
        .py(px(7.0))
        .cursor_pointer()
        .when(open, |row| {
            row.on_mouse_down(MouseButton::Left, move |_, window, cx| {
                cx.stop_propagation();

                this_add.update(cx, |this, cx| {
                    this.set_dropdown_open(ActiveDropdown::Workspace, false, Some(window), cx);
                    cx.emit(ComposerEvent::AddWorkspace);
                });
            })
        });

        popover = popover.child(div().p(px(5.0)).child(add_row));

        root.child(anchored_overlay(
            ElementId::from(SharedString::new_static("composer-workspace-sheet")),
            OverlayPlacement::Relative {
                anchor: Anchor::BottomLeft,
                offset: point(px(0.0), px(-34.0)),
            },
            open,
            OVERLAY_PRIORITY_SELECT,
            px(8.0),
            popover,
        ))
        .into_any_element()
    }

    fn render_workspace_git_branch(&self, cx: &Context<Self>) -> Option<AnyElement> {
        self.session.workspace.as_ref()?;
        let branch = self.workspace_picker_git_branch.as_ref()?;
        let display = format_git_branch_display(Some(branch), true, cx);

        if display.is_placeholder {
            return None;
        }

        let theme = cx.theme();

        Some(
            h_stack(4.0)
                .id("composer-workspace-git-branch")
                .debug_selector(|| "composer-workspace-git-branch".to_string())
                .h(px(26.0))
                .px(px(8.0))
                .min_w_0()
                .text_size(px(12.0))
                .text_color(theme.fg_muted)
                .tooltip(tooltip_text(display.tooltip))
                .child(
                    Icon::new(IconName::GitBranch)
                        .size(px(12.5))
                        .color(theme.fg_muted),
                )
                .child(div().max_w(px(180.0)).truncate().child(display.label))
                .into_any_element(),
        )
    }
}
