//! Project-history and `/resume` row renderers for `WorkspaceHistoryDialog`.

use gpui::{
    AnyElement, Context, Entity, FontWeight, InteractiveElement, IntoElement, MouseButton,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, px,
};
use nmd_base::id::DeviceId;
use nmd_chat_ui::{ProviderIcon, chat_lifecycle_badge_label, chat_lifecycle_badge_tone};
use nmd_i18n::tr;
use nmd_protocol::workspace::ChatLifecycle;
use nmd_storage::records::ChatRecord;
use nmd_ui::{
    ActiveTheme, Badge, Button, Icon, IconButton, IconName, StyledExt, UiSize, UiTone, h_between,
    h_stack, shrink0_text, tooltip_text, trunc_text, v_flex, v_stack,
};

use crate::app_state::format_relative_time;
use crate::views::ShellOverlayState;
use crate::views::picker_helpers::provider_leading_icon;
use crate::views::workspace_history_dialog::WorkspaceHistoryDialog;
use crate::views::workspace_history_dialog::index::IndexedHistoryRow;

impl WorkspaceHistoryDialog {
    pub(super) fn render_project_history_row(
        overlays: &Entity<ShellOverlayState>,
        host_id: Option<&DeviceId>,
        record: &ChatRecord,
        indexed: &IndexedHistoryRow,
        current_ms: u64,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let row_hover_bg = theme.bg_control;
        let display_title = indexed.display_title.clone();
        let title_for_delete = display_title.to_string();
        let relative = format_relative_time(record.updated_at_ms, current_ms);
        let lifecycle = indexed.lifecycle;

        let (status_label, status_tone, action_label) = match lifecycle {
            ChatLifecycle::Open => (
                tr!(cx, "history.status_open"),
                UiTone::Ok,
                tr!(cx, "history.open_tab"),
            ),
            ChatLifecycle::Closed => (
                tr!(cx, "history.status_closed"),
                UiTone::Neutral,
                tr!(cx, "history.reopen"),
            ),
            ChatLifecycle::Archived => (
                tr!(cx, "history.status_archived"),
                UiTone::Warn,
                tr!(cx, "history.unarchive"),
            ),
        };

        let chat_id_row = record.chat_id.clone();
        let chat_id_btn = record.chat_id.clone();
        let chat_id_del = record.chat_id.clone();
        let host_id_del = host_id.cloned();
        let overlays_del = overlays.clone();
        let mut title_row = h_stack(6.0).min_w_0();

        if record.parent_chat_id.is_some() {
            title_row = title_row.child(
                Icon::new(IconName::GitFork)
                    .size(px(11.5))
                    .color(theme.fg_muted),
            );
        }

        title_row = title_row.child(
            trunc_text(13.0, theme.fg_primary, display_title).font_weight(FontWeight::MEDIUM),
        );

        h_between()
            .id(SharedString::from(format!(
                "project-history-row-{}",
                record.chat_id.as_str()
            )))
            .debug_selector({
                let id = record.chat_id.clone();
                move || format!("project-history-row:{}", id.as_str())
            })
            .gap(px(10.0))
            .w_full()
            .pad_xy(10.0, 8.0)
            .rounded(px(9.0))
            .border_1()
            .border_color(theme.border_subtle)
            .cursor_pointer()
            .hover(move |style| style.bg(row_hover_bg))
            .on_click(cx.listener(move |this, _event, _window, cx| {
                this.activate_chat(&chat_id_row, lifecycle, cx);
            }))
            .child(
                h_stack(9.0)
                    .flex_min_w_0()
                    .child(
                        ProviderIcon::new(indexed.provider_logo)
                            .size(px(15.0))
                            .color(theme.fg_secondary)
                            .accent_css(indexed.provider_accent.as_deref()),
                    )
                    .child(
                        v_stack(2.0).flex_min_w_0().child(title_row).child(
                            h_stack(6.0)
                                .text_size(px(11.5))
                                .text_color(theme.fg_muted)
                                .child(indexed.provider_name.clone())
                                .child("·")
                                .child(relative),
                        ),
                    ),
            )
            .child(
                h_stack(6.0)
                    .flex_shrink_0()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(Badge::new(status_label).tone(status_tone))
                    .child(
                        Button::new(
                            SharedString::from(format!("history-open-{}", record.chat_id.as_str())),
                            action_label,
                        )
                        .debug_selector({
                            let id = record.chat_id.clone();
                            move || format!("project-history-open:{}", id.as_str())
                        })
                        .size(UiSize::Xs)
                        .secondary()
                        .on_click(cx.listener(
                            move |this, _event, _window, cx| {
                                this.activate_chat(&chat_id_btn, lifecycle, cx);
                            },
                        )),
                    )
                    .child(
                        IconButton::new(
                            SharedString::from(format!(
                                "history-delete-{}",
                                record.chat_id.as_str()
                            )),
                            IconName::Trash,
                        )
                        .size(UiSize::Xs)
                        .ghost()
                        .tooltip(tooltip_text(tr!(cx, "chat.delete")))
                        .on_click(move |_event, _window, cx| {
                            overlays_del.update(cx, |overlays, cx| {
                                if let Some(host_id) = host_id_del.clone() {
                                    overlays.open_remote_delete_chat_confirm(
                                        host_id,
                                        chat_id_del.clone(),
                                        title_for_delete.clone(),
                                        cx,
                                    );
                                } else {
                                    overlays.confirm_delete_chat(
                                        chat_id_del.clone(),
                                        title_for_delete.clone(),
                                        cx,
                                    );
                                }
                            });
                        }),
                    ),
            )
            .into_any_element()
    }

    pub(super) fn render_resume_session_row(
        index: usize,
        is_selected: bool,
        record: &ChatRecord,
        indexed: &IndexedHistoryRow,
        current_ms: u64,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let hover_bg = theme.bg_control_hover;
        let chat_id = record.chat_id.clone();
        let lifecycle = indexed.lifecycle;
        let status_label = chat_lifecycle_badge_label(lifecycle, indexed.is_active, cx);
        let status_tone = chat_lifecycle_badge_tone(lifecycle, indexed.is_active);
        let relative = format_relative_time(record.updated_at_ms, current_ms);
        let leading = provider_leading_icon(indexed.provider_logo, theme.fg_muted, None);

        let row_bg = if is_selected {
            theme.bg_control
        } else {
            theme.bg_panel
        };

        h_between()
            .id(("resume-session-row", index))
            .debug_selector(move || format!("resume-session-row:{index}"))
            .gap(px(10.0))
            .w_full()
            .pad_xy(10.0, 8.0)
            .rounded(px(8.0))
            .bg(row_bg)
            .cursor_pointer()
            .hover(move |style| style.bg(hover_bg))
            .on_hover(cx.listener(move |this, hovered: &bool, _window, cx| {
                if *hovered && this.selected_index != index {
                    this.selected_index = index;
                    cx.notify();
                }
            }))
            .on_click(cx.listener(move |this, _event, _window, cx| {
                this.activate_chat(&chat_id, lifecycle, cx);
            }))
            .child(
                h_stack(10.0).flex_min_w_0().child(leading).child(
                    v_flex()
                        .flex_min_w_0()
                        .child(
                            h_stack(6.0)
                                .min_w_0()
                                .child(
                                    trunc_text(
                                        13.0,
                                        theme.fg_primary,
                                        indexed.display_title.clone(),
                                    )
                                    .font_weight(FontWeight::MEDIUM),
                                )
                                .child(Badge::new(status_label).tone(status_tone)),
                        )
                        .child(trunc_text(
                            11.5,
                            theme.fg_muted,
                            indexed.provider_name.clone(),
                        )),
                ),
            )
            .child(shrink0_text(11.0, theme.fg_muted, relative))
            .into_any_element()
    }
}
