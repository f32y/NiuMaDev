//! Drag-and-drop status bar item lane editor mounted inside `AppearanceSettingsPanel`.

use gpui::{
    AnyElement, App, AppContext, Context, DragMoveEvent, Entity, FontWeight, Hsla,
    InteractiveElement, IntoElement, ParentElement, Pixels, Point, Render, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Window, div, px,
};
use nmd_i18n::tr;
use nmd_storage::preferences::{
    DEFAULT_STATUS_BAR_ITEMS, StatusBarItemConfig, StatusBarItemId, normalize_status_bar_items,
};
use nmd_ui::{ActiveTheme, Button, Icon, IconName, SettingGroup, UiSize};

use super::super::ShellOverlayState;
use super::super::settings_dialog::SettingsSection;
use super::super::settings_helpers::observe_section_theme_and_locale;
use crate::app_state::AppState;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StatusBarLane {
    Available,
    Active,
}

#[derive(Clone, Debug)]
struct DraggedStatusBarItem {
    id: StatusBarItemId,
    label: SharedString,
    source_lane: StatusBarLane,
    source_index: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StatusBarDropTarget {
    lane: StatusBarLane,
    insert_index: usize,
}

struct DraggedStatusBarChipPreview {
    label: SharedString,
}

impl Render for DraggedStatusBarChipPreview {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();

        div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .h(px(28.0))
            .px(px(10.0))
            .rounded(px(8.0))
            .border_1()
            .border_color(theme.accent)
            .bg(theme.bg_popover)
            .shadow(theme.shadow_popover.clone())
            .child(render_chip_grip(theme.fg_muted))
            .child(
                div()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.fg_primary)
                    .whitespace_nowrap()
                    .child(self.label.clone()),
            )
    }
}

pub(super) struct StatusBarEditorSection {
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    status_bar_active_drag: Option<DraggedStatusBarItem>,
    status_bar_drop_target: Option<StatusBarDropTarget>,
    status_bar_chip_hit_pos: Option<Point<Pixels>>,
    _subscriptions: Vec<Subscription>,
}

impl StatusBarEditorSection {
    pub(super) fn new(
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut last_data_revision = store.read(cx).settings_revision();

        let store_sub = cx.observe(&store, move |this, store, cx| {
            if !this.overlays.read(cx).is_settings_section_active(
                super::super::settings_dialog::SettingsSection::Appearance,
            ) {
                return;
            }

            let data_rev = store.read(cx).settings_revision();

            if data_rev == last_data_revision {
                return;
            }

            last_data_revision = data_rev;

            cx.notify();
        });

        let [theme_sub, locale_sub] =
            observe_section_theme_and_locale(&overlays, SettingsSection::Appearance, cx);

        Self {
            store,
            overlays,
            status_bar_active_drag: None,
            status_bar_drop_target: None,
            status_bar_chip_hit_pos: None,
            _subscriptions: vec![store_sub, theme_sub, locale_sub],
        }
    }

    fn update_status_bar_drop_target(
        &mut self,
        target: Option<StatusBarDropTarget>,
        cx: &mut Context<Self>,
    ) {
        if self.status_bar_drop_target != target {
            self.status_bar_drop_target = target;

            cx.notify();
        }
    }

    fn commit_status_bar_drop(
        &mut self,
        dragged_id: StatusBarItemId,
        target_lane: StatusBarLane,
        fallback_index: usize,
        cx: &mut Context<Self>,
    ) {
        let insert_index = self
            .status_bar_drop_target
            .filter(|target| target.lane == target_lane)
            .map_or(fallback_index, |target| target.insert_index);

        self.status_bar_active_drag = None;
        self.status_bar_drop_target = None;
        self.status_bar_chip_hit_pos = None;

        let current = self.store.read(cx).preferences().status_bar_items.clone();
        let next = apply_status_bar_drop(&current, dragged_id, target_lane, insert_index);

        self.store.update(cx, |store, cx| {
            store.set_status_bar_items(next, cx);
        });

        cx.notify();
    }

    fn move_status_bar_item_to_lane(
        &mut self,
        id: StatusBarItemId,
        target_lane: StatusBarLane,
        cx: &mut Context<Self>,
    ) {
        self.status_bar_active_drag = None;
        self.status_bar_drop_target = None;
        self.status_bar_chip_hit_pos = None;

        let current = self.store.read(cx).preferences().status_bar_items.clone();
        let next = apply_status_bar_drop(&current, id, target_lane, usize::MAX);

        self.store.update(cx, |store, cx| {
            store.set_status_bar_items(next, cx);
        });
    }

    fn render_status_bar_lane(
        &self,
        lane: StatusBarLane,
        items: &[StatusBarItemId],
        active_drag: Option<&DraggedStatusBarItem>,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let is_active_lane = lane == StatusBarLane::Active;
        let lane_len = items.len();

        let (title, hint, empty_hint, lane_elem_id, lane_debug_id) = if is_active_lane {
            (
                tr!(cx, "settings.status_bar_active_title"),
                tr!(cx, "settings.status_bar_active_hint"),
                tr!(cx, "settings.status_bar_active_empty"),
                "settings-status-bar-lane-active",
                "status-bar-lane:active",
            )
        } else {
            (
                tr!(cx, "settings.status_bar_available_title"),
                tr!(cx, "settings.status_bar_available_hint"),
                tr!(cx, "settings.status_bar_available_empty"),
                "settings-status-bar-lane-available",
                "status-bar-lane:available",
            )
        };

        let active_target = active_drag.and_then(|dragged| {
            let target = self.status_bar_drop_target?;

            if target.lane == lane
                && !is_noop_status_bar_drop(dragged.source_lane, dragged.source_index, target)
            {
                Some(target)
            } else {
                None
            }
        });

        let lane_hovered = active_target.is_some();

        let badge = div()
            .flex()
            .items_center()
            .justify_center()
            .min_w(px(20.0))
            .px(px(7.0))
            .py(px(1.0))
            .rounded_full()
            .text_size(px(11.0))
            .font_weight(FontWeight::SEMIBOLD)
            .bg(if is_active_lane {
                theme.accent_soft
            } else {
                theme.bg_control
            })
            .text_color(if is_active_lane {
                theme.accent
            } else {
                theme.fg_muted
            })
            .child(lane_len.to_string());

        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(7.0))
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.fg_primary)
                            .child(title),
                    )
                    .child(badge),
            )
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(theme.fg_muted)
                    .child(hint),
            );

        let (tray_bg, tray_border) = if lane_hovered {
            (theme.accent_soft, theme.accent)
        } else if is_active_lane {
            (theme.bg_control, theme.border_strong)
        } else {
            (theme.bg_frame, theme.border_subtle)
        };

        let mut tray = div()
            .id(lane_elem_id)
            .debug_selector(move || lane_debug_id.to_string())
            .flex()
            .flex_wrap()
            .items_center()
            .content_start()
            .w_full()
            .min_h(px(48.0))
            .px(px(8.0))
            .py(px(6.0))
            .rounded(px(10.0))
            .border_1()
            .border_color(tray_border)
            .bg(tray_bg)
            .can_drop(|value, _window, _cx| value.is::<DraggedStatusBarItem>())
            .on_drag_move(cx.listener(
                move |this, event: &DragMoveEvent<DraggedStatusBarItem>, _window, cx| {
                    let pos = event.event.position;

                    if event.bounds.contains(&pos) {
                        if this.status_bar_chip_hit_pos != Some(pos) {
                            this.update_status_bar_drop_target(
                                Some(StatusBarDropTarget {
                                    lane,
                                    insert_index: lane_len,
                                }),
                                cx,
                            );
                        }
                    } else if this
                        .status_bar_drop_target
                        .is_some_and(|target| target.lane == lane)
                    {
                        this.update_status_bar_drop_target(None, cx);
                    }
                },
            ))
            .on_drop(
                cx.listener(move |this, dragged: &DraggedStatusBarItem, _window, cx| {
                    this.commit_status_bar_drop(dragged.id, lane, lane_len, cx);
                }),
            );

        if items.is_empty() {
            tray = tray.child(
                div()
                    .w_full()
                    .px(px(4.0))
                    .py(px(8.0))
                    .text_center()
                    .text_size(px(12.0))
                    .text_color(theme.fg_muted)
                    .child(empty_hint),
            );
        } else {
            let opposite_lane = if is_active_lane {
                StatusBarLane::Available
            } else {
                StatusBarLane::Active
            };

            let action_icon = if is_active_lane {
                IconName::X
            } else {
                IconName::Plus
            };

            let border_strong = theme.border_strong;
            let fg_primary = theme.fg_primary;
            let action_hover_bg = theme.bg_control_hover;

            for (idx, &item_id) in items.iter().enumerate() {
                let slug = status_bar_item_slug(item_id);
                let label = status_bar_item_label(item_id, cx);
                let is_dragging_self = active_drag.is_some_and(|dragged| dragged.id == item_id);

                let show_left_caret =
                    active_target.is_some_and(|target| target.insert_index == idx);

                let show_right_caret = idx + 1 == lane_len
                    && active_target.is_some_and(|target| target.insert_index == lane_len);

                let drag_payload = DraggedStatusBarItem {
                    id: item_id,
                    label: label.clone(),
                    source_lane: lane,
                    source_index: idx,
                };

                let action_btn = div()
                    .id(SharedString::from(format!(
                        "settings-status-bar-chip-act-{slug}"
                    )))
                    .debug_selector(move || format!("status-bar-chip-action:{slug}"))
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(16.0))
                    .ml(px(1.0))
                    .mr(px(-3.0))
                    .rounded(px(4.0))
                    .cursor_pointer()
                    .hover(move |style| style.bg(action_hover_bg))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        cx.stop_propagation();
                        this.move_status_bar_item_to_lane(item_id, opposite_lane, cx);
                    }))
                    .child(Icon::new(action_icon).size(px(11.0)).color(theme.fg_muted));

                let panel_for_drag = cx.entity().downgrade();

                let mut chip = div()
                    .id(SharedString::from(format!(
                        "settings-status-bar-chip-{slug}"
                    )))
                    .debug_selector(move || format!("status-bar-chip:{slug}"))
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .h(px(28.0))
                    .px(px(10.0))
                    .rounded(px(8.0))
                    .border_1()
                    .bg(theme.bg_panel)
                    .cursor_grab()
                    .on_drag(drag_payload, move |dragged, _offset, _window, cx| {
                        let dragged_copy = dragged.clone();

                        let _ = panel_for_drag.update(cx, |this, cx| {
                            this.status_bar_active_drag = Some(dragged_copy);

                            cx.notify();
                        });

                        cx.new(|_| DraggedStatusBarChipPreview {
                            label: dragged.label.clone(),
                        })
                    })
                    .child(render_chip_grip(theme.fg_muted))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .whitespace_nowrap()
                            .child(label),
                    )
                    .child(action_btn);

                if is_active_lane {
                    chip = chip
                        .border_color(theme.accent_border)
                        .text_color(theme.fg_primary)
                        .shadow(theme.shadow_pill.clone());
                } else {
                    chip = chip
                        .border_color(theme.border_subtle)
                        .text_color(theme.fg_secondary)
                        .hover(move |style| {
                            style.border_color(border_strong).text_color(fg_primary)
                        });
                }

                if is_dragging_self {
                    chip = chip.opacity(0.3);
                }

                let mut slot = div()
                    .id(SharedString::from(format!(
                        "settings-status-bar-slot-{slug}"
                    )))
                    .relative()
                    .flex()
                    .items_center()
                    .p(px(4.0))
                    .on_drag_move(cx.listener(
                        move |this, event: &DragMoveEvent<DraggedStatusBarItem>, _window, cx| {
                            let pos = event.event.position;

                            if event.bounds.contains(&pos) {
                                this.status_bar_chip_hit_pos = Some(pos);

                                let insert_index = if pos.x < event.bounds.center().x {
                                    idx
                                } else {
                                    idx + 1
                                };

                                this.update_status_bar_drop_target(
                                    Some(StatusBarDropTarget { lane, insert_index }),
                                    cx,
                                );
                            }
                        },
                    ));

                if show_left_caret {
                    slot = slot.child(
                        div()
                            .absolute()
                            .left(px(-1.0))
                            .top(px(5.0))
                            .bottom(px(5.0))
                            .w(px(2.5))
                            .rounded_full()
                            .bg(theme.accent),
                    );
                }

                slot = slot.child(chip);

                if show_right_caret {
                    slot = slot.child(
                        div()
                            .absolute()
                            .right(px(-1.0))
                            .top(px(5.0))
                            .bottom(px(5.0))
                            .w(px(2.5))
                            .rounded_full()
                            .bg(theme.accent),
                    );
                }

                tray = tray.child(slot);
            }
        }

        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .w_full()
            .px(px(16.0))
            .py(px(13.0))
            .child(header)
            .child(tray)
            .into_any_element()
    }

    fn render_status_bar_section(&self, cx: &Context<Self>) -> AnyElement {
        let (available, active) =
            partition_status_bar_items(&self.store.read(cx).preferences().status_bar_items);

        let active_drag = if cx.has_active_drag() {
            self.status_bar_active_drag.as_ref()
        } else {
            None
        };

        let store_reset = self.store.clone();

        SettingGroup::new()
            .title(tr!(cx, "settings.status_bar_group"))
            .row(self.render_status_bar_lane(StatusBarLane::Available, &available, active_drag, cx))
            .row(self.render_status_bar_lane(StatusBarLane::Active, &active, active_drag, cx))
            .row(
                div()
                    .flex()
                    .items_center()
                    .justify_end()
                    .px(px(16.0))
                    .py(px(10.0))
                    .child(
                        Button::new(
                            "settings-status-bar-reset",
                            tr!(cx, "settings.reset_default"),
                        )
                        .size(UiSize::Xs)
                        .ghost()
                        .icon(IconName::RotateCcw)
                        .on_click(move |_event, _window, cx| {
                            store_reset.update(cx, |store, cx| {
                                store.set_status_bar_items(DEFAULT_STATUS_BAR_ITEMS.to_vec(), cx);
                            });
                        }),
                    ),
            )
            .into_any_element()
    }
}

impl Render for StatusBarEditorSection {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !cx.has_active_drag() {
            self.status_bar_active_drag = None;
            self.status_bar_drop_target = None;
            self.status_bar_chip_hit_pos = None;
        }

        self.render_status_bar_section(cx)
    }
}

const fn status_bar_item_slug(id: StatusBarItemId) -> &'static str {
    match id {
        StatusBarItemId::GitBranch => "git-branch",
        StatusBarItemId::Ttft => "ttft",
        StatusBarItemId::CacheHitRate => "cache-hit-rate",
        StatusBarItemId::TokensPerSec => "tokens-per-sec",
    }
}

fn status_bar_item_label(id: StatusBarItemId, cx: &App) -> SharedString {
    match id {
        StatusBarItemId::GitBranch => tr!(cx, "status_bar.git_branch"),
        StatusBarItemId::Ttft => tr!(cx, "status_bar.ttft"),
        StatusBarItemId::CacheHitRate => tr!(cx, "status_bar.cache_hit_rate"),
        StatusBarItemId::TokensPerSec => tr!(cx, "status_bar.tokens_per_sec"),
    }
}

fn render_chip_grip(color: Hsla) -> impl IntoElement {
    let dot = || div().size(px(2.5)).rounded_full().bg(color);

    div()
        .flex()
        .flex_col()
        .gap(px(2.0))
        .flex_shrink_0()
        .opacity(0.55)
        .child(div().flex().gap(px(2.0)).child(dot()).child(dot()))
        .child(div().flex().gap(px(2.0)).child(dot()).child(dot()))
        .child(div().flex().gap(px(2.0)).child(dot()).child(dot()))
}

fn partition_status_bar_items(
    raw: &[StatusBarItemConfig],
) -> (Vec<StatusBarItemId>, Vec<StatusBarItemId>) {
    let normalized = normalize_status_bar_items(raw);

    let mut available = Vec::with_capacity(normalized.len());
    let mut active = Vec::with_capacity(normalized.len());

    for item in normalized {
        if item.visible {
            active.push(item.id);
        } else {
            available.push(item.id);
        }
    }

    (available, active)
}

fn is_noop_status_bar_drop(
    source_lane: StatusBarLane,
    source_index: usize,
    target: StatusBarDropTarget,
) -> bool {
    source_lane == target.lane
        && (target.insert_index == source_index || target.insert_index == source_index + 1)
}

fn apply_status_bar_drop(
    raw: &[StatusBarItemConfig],
    dragged_id: StatusBarItemId,
    target_lane: StatusBarLane,
    insert_index: usize,
) -> Vec<StatusBarItemConfig> {
    let (mut available, mut active) = partition_status_bar_items(raw);

    let source = if let Some(idx) = active.iter().position(|&id| id == dragged_id) {
        active.remove(idx);

        Some((StatusBarLane::Active, idx))
    } else if let Some(idx) = available.iter().position(|&id| id == dragged_id) {
        available.remove(idx);

        Some((StatusBarLane::Available, idx))
    } else {
        None
    };

    let Some((source_lane, source_index)) = source else {
        return normalize_status_bar_items(raw);
    };

    let adjusted_index = if source_lane == target_lane && source_index < insert_index {
        insert_index.saturating_sub(1)
    } else {
        insert_index
    };

    let target_list = match target_lane {
        StatusBarLane::Available => &mut available,
        StatusBarLane::Active => &mut active,
    };

    let clamped = adjusted_index.min(target_list.len());

    target_list.insert(clamped, dragged_id);

    let mut next = Vec::with_capacity(active.len() + available.len());

    for id in active {
        next.push(StatusBarItemConfig { id, visible: true });
    }

    for id in available {
        next.push(StatusBarItemConfig { id, visible: false });
    }

    normalize_status_bar_items(&next)
}

#[cfg(test)]
mod tests {
    use nmd_storage::preferences::create_default_status_bar_items;

    use super::*;

    #[test]
    fn status_bar_drop_reorders_within_active_lane_forward_and_backward() {
        let initial = create_default_status_bar_items();

        // Move GitBranch (index 0) after CacheHitRate (insert_index 3 -> final index 2).
        let moved_forward = apply_status_bar_drop(
            &initial,
            StatusBarItemId::GitBranch,
            StatusBarLane::Active,
            3,
        );

        let (avail, active) = partition_status_bar_items(&moved_forward);

        assert!(avail.is_empty());
        assert_eq!(
            active,
            vec![
                StatusBarItemId::Ttft,
                StatusBarItemId::CacheHitRate,
                StatusBarItemId::GitBranch,
                StatusBarItemId::TokensPerSec,
            ]
        );

        // Move TokensPerSec (index 3) before CacheHitRate (insert_index 1).
        let moved_back = apply_status_bar_drop(
            &moved_forward,
            StatusBarItemId::TokensPerSec,
            StatusBarLane::Active,
            1,
        );

        let (_, active_back) = partition_status_bar_items(&moved_back);

        assert_eq!(
            active_back,
            vec![
                StatusBarItemId::Ttft,
                StatusBarItemId::TokensPerSec,
                StatusBarItemId::CacheHitRate,
                StatusBarItemId::GitBranch,
            ]
        );
    }

    #[test]
    fn status_bar_drop_moves_between_lanes_and_handles_all_hidden() {
        let initial = create_default_status_bar_items();

        let hidden_one =
            apply_status_bar_drop(&initial, StatusBarItemId::Ttft, StatusBarLane::Available, 0);

        let (avail, active) = partition_status_bar_items(&hidden_one);

        assert_eq!(avail, vec![StatusBarItemId::Ttft]);
        assert_eq!(
            active,
            vec![
                StatusBarItemId::GitBranch,
                StatusBarItemId::CacheHitRate,
                StatusBarItemId::TokensPerSec,
            ]
        );

        // Re-enable Ttft at the end of Active lane.
        let restored = apply_status_bar_drop(
            &hidden_one,
            StatusBarItemId::Ttft,
            StatusBarLane::Active,
            usize::MAX,
        );

        let (avail, active) = partition_status_bar_items(&restored);

        assert!(avail.is_empty());
        assert_eq!(
            active,
            vec![
                StatusBarItemId::GitBranch,
                StatusBarItemId::CacheHitRate,
                StatusBarItemId::TokensPerSec,
                StatusBarItemId::Ttft,
            ]
        );

        // Hide all items; normalize_status_bar_items must retain every item as hidden.
        let mut all_hidden = initial;

        for id in [
            StatusBarItemId::GitBranch,
            StatusBarItemId::Ttft,
            StatusBarItemId::CacheHitRate,
            StatusBarItemId::TokensPerSec,
        ] {
            all_hidden =
                apply_status_bar_drop(&all_hidden, id, StatusBarLane::Available, usize::MAX);
        }

        let (avail, active) = partition_status_bar_items(&all_hidden);

        assert!(active.is_empty());
        assert_eq!(avail.len(), 4);

        // Reorder within Available lane.
        let reordered_avail = apply_status_bar_drop(
            &all_hidden,
            StatusBarItemId::TokensPerSec,
            StatusBarLane::Available,
            0,
        );

        let (avail_after, active_after) = partition_status_bar_items(&reordered_avail);

        assert!(active_after.is_empty());
        assert_eq!(avail_after[0], StatusBarItemId::TokensPerSec);
    }

    #[test]
    fn status_bar_drop_identifies_noop_positions() {
        assert!(is_noop_status_bar_drop(
            StatusBarLane::Active,
            1,
            StatusBarDropTarget {
                lane: StatusBarLane::Active,
                insert_index: 1,
            }
        ));
        assert!(is_noop_status_bar_drop(
            StatusBarLane::Active,
            1,
            StatusBarDropTarget {
                lane: StatusBarLane::Active,
                insert_index: 2,
            }
        ));
        assert!(!is_noop_status_bar_drop(
            StatusBarLane::Active,
            1,
            StatusBarDropTarget {
                lane: StatusBarLane::Active,
                insert_index: 3,
            }
        ));
        assert!(!is_noop_status_bar_drop(
            StatusBarLane::Active,
            1,
            StatusBarDropTarget {
                lane: StatusBarLane::Available,
                insert_index: 1,
            }
        ));
    }
}
