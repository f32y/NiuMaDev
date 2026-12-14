//! Independent GPUI sub-view for the collapsible "Workspaces" section header in the sidebar.
//!
//! Owns pointer hover / window-exit tracking and the spring-faded `+` add-workspace button so
//! hovering the 26px header never redraws the workspace/tab tree inside `SidebarView`.

use gpui::{
    AnimationExt, AnimationPhase, Context, DispatchPhase, Entity, EventEmitter, FontWeight,
    HitboxBehavior, InteractiveElement, IntoElement, MouseButton, MouseExitEvent, MouseMoveEvent,
    ParentElement, Render, SharedString, SpringAnimation, SpringConfig, StatefulInteractiveElement,
    Styled, Subscription, Window, canvas, div, px,
};
use nmd_i18n::{UiLocale, tr};
use nmd_ui::{
    ActiveTheme, IconButton, IconName, Theme, UiSize, render_rotating_chevron, tooltip_text,
};

use super::super::ShellOverlayState;

/// Critically damped spring curve for the Workspaces header `+` button hover fade-in/fade-out.
const WORKSPACES_ADD_FADE_SPRING: SpringConfig = SpringConfig::new(780.0, 56.0, 1.0);

#[derive(Clone, Copy, Debug)]
pub(super) enum WorkspacesHeaderEvent {
    ToggleSection,
}

pub(super) struct WorkspacesSectionHeader {
    overlays: Entity<ShellOverlayState>,
    section_open: bool,
    hovered: bool,
    mouse_exited_window: bool,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<WorkspacesHeaderEvent> for WorkspacesSectionHeader {}

impl WorkspacesSectionHeader {
    pub(super) fn new(
        overlays: Entity<ShellOverlayState>,
        section_open: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        let theme_sub = cx.observe_global::<Theme>(|_this, cx| cx.notify());
        let locale_sub = cx.observe_global::<UiLocale>(|_this, cx| cx.notify());

        Self {
            overlays,
            section_open,
            hovered: false,
            mouse_exited_window: false,
            _subscriptions: vec![theme_sub, locale_sub],
        }
    }

    pub(super) fn set_section_open(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.section_open != open {
            self.section_open = open;

            cx.notify();
        }
    }

    pub(super) fn clear_hover(&mut self, cx: &mut Context<Self>) {
        if self.hovered || self.mouse_exited_window {
            self.hovered = false;
            self.mouse_exited_window = false;

            cx.notify();
        }
    }

    #[cfg(test)]
    pub(super) fn is_hovered(&self) -> bool {
        self.hovered
    }

    fn set_hovered(&mut self, hovered: bool, cx: &mut Context<Self>) {
        if self.hovered == hovered {
            return;
        }

        self.hovered = hovered;

        cx.notify();
    }
}

impl Render for WorkspacesSectionHeader {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let section_group = SharedString::new_static("sidebar-workspaces-section");
        let section_open = self.section_open;
        let show_add_workspace = self.hovered;
        let overlays_add_ws = self.overlays.clone();
        let add_workspace_tooltip = tr!(cx, "workspace.add");
        let add_button_size = UiSize::Xs.height();
        let section_fg = theme.fg_primary.opacity(0.50);
        let section_hover_fg = theme.fg_secondary;

        let mut chevron_wrap = div()
            .flex()
            .items_center()
            .justify_center()
            .flex_shrink_0()
            .group_hover(section_group.clone(), |style| style.opacity(1.0))
            .child(render_rotating_chevron(
                "sidebar-workspaces-chevron",
                section_open,
                px(12.0),
                section_fg,
            ));

        if section_open {
            chevron_wrap = chevron_wrap.opacity(0.0);
        }

        let add_workspace_slot = div()
            .flex()
            .items_center()
            .justify_center()
            .size(add_button_size)
            .flex_shrink_0()
            .with_spring(
                "sidebar-add-workspace-fade",
                SpringAnimation::new(WORKSPACES_ADD_FADE_SPRING)
                    .to(show_add_workspace)
                    .with_epsilon(0.01),
                move |slot, phase: AnimationPhase| {
                    let alpha = phase.0.clamp(0.0, 1.0);

                    if !show_add_workspace && alpha <= 0.01 {
                        return slot;
                    }

                    slot.child(
                        div()
                            .debug_selector(|| "sidebar-add-workspace".to_string())
                            .opacity(alpha)
                            .child(
                                IconButton::new("sidebar-add-workspace", IconName::Plus)
                                    .size(UiSize::Xs)
                                    .ghost()
                                    .tooltip(tooltip_text(add_workspace_tooltip))
                                    .on_click(move |_event, _window, cx| {
                                        overlays_add_ws.update(cx, |overlays, cx| {
                                            overlays.open_add_workspace(cx);
                                        });
                                    }),
                            ),
                    )
                },
            );

        let entity_hover_sync = cx.entity().clone();

        let hover_sync_tracker = canvas(
            |bounds, window, _cx| window.insert_hitbox(bounds, HitboxBehavior::Normal),
            move |_bounds, hitbox, window, _cx| {
                let entity_move = entity_hover_sync.clone();

                window.on_mouse_event_with_offset(
                    move |_: &MouseMoveEvent, _offset, phase, window, cx| {
                        if phase != DispatchPhase::Bubble {
                            return;
                        }

                        let hovered = hitbox.is_hovered(window);
                        let state = entity_move.read(cx);

                        if state.mouse_exited_window || state.hovered != hovered {
                            entity_move.update(cx, |this, cx| {
                                this.mouse_exited_window = false;

                                this.set_hovered(hovered, cx);
                            });
                        }
                    },
                );

                let entity_exit = entity_hover_sync;

                window.on_mouse_event_with_offset(
                    move |_: &MouseExitEvent, _offset, phase, _window, cx| {
                        if phase != DispatchPhase::Bubble {
                            return;
                        }

                        let state = entity_exit.read(cx);

                        if !state.mouse_exited_window || state.hovered {
                            entity_exit.update(cx, |this, cx| {
                                this.mouse_exited_window = true;

                                this.set_hovered(false, cx);
                            });
                        }
                    },
                );
            },
        )
        .absolute()
        .inset_0();

        div()
            .id("sidebar-workspaces-header")
            .debug_selector(|| "sidebar-workspaces-header".to_string())
            .group(section_group)
            .relative()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(4.0))
            .h(px(26.0))
            .mt(px(8.0))
            .mb(px(2.0))
            .pl(px(8.0))
            .pr(px(2.0))
            .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                if *hovered && this.mouse_exited_window {
                    return;
                }

                this.set_hovered(*hovered, cx);
            }))
            .child(hover_sync_tracker)
            .child(
                div()
                    .id("sidebar-workspaces-toggle")
                    .debug_selector(|| "sidebar-workspaces-toggle".to_string())
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .min_w_0()
                    .cursor_pointer()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(section_fg)
                    .hover(move |style| style.text_color(section_hover_fg))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|_this, _event, window, cx| {
                            window.prevent_default();

                            cx.emit(WorkspacesHeaderEvent::ToggleSection);
                        }),
                    )
                    .child(tr!(cx, "workspace.heading"))
                    .child(chevron_wrap),
            )
            .child(add_workspace_slot)
    }
}
