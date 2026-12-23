//! Prebuilt `WeakEntity<ChatView>` row callbacks shared across all transcript rows.

use std::rc::Rc;

use gpui::{App, Context, SharedString, WeakEntity, Window};
use nmd_base::id::{BackgroundTaskId, SubagentId};

use super::{ChatView, ChatViewEvent};
use crate::html_frame::HtmlPreviewActionHandler;
use crate::image_cache::{ImageContextMenuHandler, ImageOpenHandler};
use crate::markdown::TableColResizeHandler;
use crate::mermaid::MermaidLightboxRequest;

type SharedStringHandler = Rc<dyn Fn(SharedString, &mut Window, &mut App)>;

type TurnHandler = Rc<dyn Fn(u32, &mut Window, &mut App)>;

type SubagentIdHandler = Rc<dyn Fn(SubagentId, &mut Window, &mut App)>;

type BackgroundTaskIdHandler = Rc<dyn Fn(BackgroundTaskId, &mut Window, &mut App)>;

type BackgroundTaskToggleHandler =
    Rc<dyn Fn(SharedString, SharedString, BackgroundTaskId, bool, &mut Window, &mut App)>;

type MermaidOpenHandler = Rc<dyn Fn(MermaidLightboxRequest, &mut Window, &mut App)>;

/// Reusable row callbacks constructed once in `ChatView::new` using `WeakEntity<ChatView>`,
/// eliminating dozens of per-row closure heap allocations on every transcript render frame.
pub(super) struct ChatRowCallbacks {
    pub(super) on_copy_text: SharedStringHandler,
    pub(super) on_open_image: ImageOpenHandler,
    pub(super) on_image_context_menu: ImageContextMenuHandler,
    pub(super) on_open_mermaid: MermaidOpenHandler,
    pub(super) on_html_preview_action: HtmlPreviewActionHandler,
    pub(super) on_open_url: SharedStringHandler,
    pub(super) on_open_file: SharedStringHandler,
    pub(super) on_reveal_file: SharedStringHandler,
    pub(super) on_toggle_code_expand: SharedStringHandler,
    pub(super) on_toggle_markdown_view: SharedStringHandler,
    pub(super) on_resize_table_columns: TableColResizeHandler,
    pub(super) on_toggle_plan_chip: SharedStringHandler,
    pub(super) on_toggle_work_group: SharedStringHandler,
    pub(super) on_toggle_semantic_group: SharedStringHandler,
    pub(super) on_toggle_tool_step: SharedStringHandler,
    pub(super) on_toggle_diff_body: SharedStringHandler,
    pub(super) on_toggle_diff_footer: SharedStringHandler,
    pub(super) on_review_diff_footer: SharedStringHandler,
    pub(super) on_show_all_diff_files: SharedStringHandler,
    pub(super) on_toggle_diff_file: SharedStringHandler,
    pub(super) on_copy_turn: TurnHandler,
    pub(super) on_fork_turn: TurnHandler,
    pub(super) on_toggle_subagent_group: SharedStringHandler,
    pub(super) on_toggle_subagent_card: SharedStringHandler,
    pub(super) on_open_subagent: SubagentIdHandler,
    pub(super) on_stop_subagent: SubagentIdHandler,
    pub(super) on_toggle_background_task_entry: BackgroundTaskToggleHandler,
    pub(super) on_open_background_task: BackgroundTaskIdHandler,
    pub(super) on_stop_background_task: BackgroundTaskIdHandler,
}

type ValueHandler<T> = Rc<dyn Fn(T, &mut Window, &mut App)>;

fn cb_emit<T: 'static>(
    weak: &WeakEntity<ChatView>,
    make_event: fn(T) -> ChatViewEvent,
) -> ValueHandler<T> {
    let weak = weak.clone();

    Rc::new(move |value, _window, cx| {
        let _ = weak.update(cx, |this, cx| {
            this.cancel_pending_drag(cx);

            cx.emit(make_event(value));
        });
    })
}

fn cb_update<T: 'static>(
    weak: &WeakEntity<ChatView>,
    f: impl Fn(&mut ChatView, T, &mut Context<ChatView>) + 'static,
) -> ValueHandler<T> {
    let weak = weak.clone();

    Rc::new(move |value, _window, cx| {
        let _ = weak.update(cx, |this, cx| f(this, value, cx));
    })
}

impl ChatRowCallbacks {
    pub(super) fn new(weak: WeakEntity<ChatView>) -> Self {
        let on_toggle_background_task_entry: BackgroundTaskToggleHandler = {
            let weak = weak.clone();

            Rc::new(
                move |entry_key, row_key, task_id, needs_lazy_load, _window, cx| {
                    let _ = weak.update(cx, |this, cx| {
                        this.toggle_background_task_entry(
                            entry_key,
                            row_key,
                            task_id,
                            needs_lazy_load,
                            cx,
                        );
                    });
                },
            )
        };

        let on_image_context_menu: ImageContextMenuHandler = {
            let weak = weak.clone();

            Rc::new(move |request, window, cx| {
                let _ = weak.update(cx, |this, cx| {
                    this.open_image_context_menu(request, window, cx);
                });
            })
        };

        let on_resize_table_columns: TableColResizeHandler = {
            let weak = weak.clone();

            Rc::new(move |table_key, next_widths, _window, cx| {
                let _ = weak.update(cx, |this, cx| {
                    this.set_table_col_widths(table_key, next_widths, cx);
                });
            })
        };

        let on_html_preview_action: HtmlPreviewActionHandler = {
            let weak = weak.clone();

            Rc::new(move |action, window, cx| {
                let _ = weak.update(cx, |this, cx| {
                    this.handle_html_preview_action(action, window, cx);
                });
            })
        };

        Self {
            on_copy_text: cb_update(&weak, |_this, text, cx| {
                cx.emit(ChatViewEvent::CopyText(text));
                cx.emit(ChatViewEvent::FocusComposer);
            }),
            on_open_image: cb_emit(&weak, ChatViewEvent::OpenImageLightbox),
            on_image_context_menu,
            on_open_mermaid: cb_emit(&weak, ChatViewEvent::OpenMermaidLightbox),
            on_html_preview_action,
            on_open_url: cb_emit(&weak, ChatViewEvent::OpenUrl),
            on_open_file: cb_emit(&weak, ChatViewEvent::OpenFile),
            on_reveal_file: cb_emit(&weak, ChatViewEvent::RevealFile),
            on_toggle_code_expand: cb_update(&weak, ChatView::toggle_code_block),
            on_toggle_markdown_view: cb_update(&weak, ChatView::toggle_markdown_view),
            on_resize_table_columns,
            on_toggle_plan_chip: cb_update(&weak, ChatView::toggle_plan_chip),
            on_toggle_work_group: cb_update(&weak, ChatView::toggle_work_group),
            on_toggle_semantic_group: cb_update(&weak, ChatView::toggle_semantic_group),
            on_toggle_tool_step: cb_update(&weak, ChatView::toggle_tool_step),
            on_toggle_diff_body: cb_update(&weak, ChatView::toggle_diff_body),
            on_toggle_diff_footer: cb_update(&weak, ChatView::toggle_diff_footer),
            on_review_diff_footer: cb_update(&weak, ChatView::review_diff_footer),
            on_show_all_diff_files: cb_update(&weak, ChatView::show_all_diff_files),
            on_toggle_diff_file: cb_update(&weak, ChatView::toggle_diff_file),
            on_copy_turn: cb_update(&weak, ChatView::copy_turn_replies),
            on_fork_turn: cb_update(&weak, |this, turn, cx| {
                let preview = this.turn_reply_preview(turn);
                let is_latest_turn = this.is_latest_turn(turn);

                cx.emit(ChatViewEvent::ForkTurn {
                    chat_id: this.chat_id.clone(),
                    turn,
                    preview,
                    is_latest_turn,
                });
            }),
            on_toggle_subagent_group: cb_update(&weak, ChatView::toggle_subagent_group),
            on_toggle_subagent_card: cb_update(&weak, ChatView::toggle_subagent_card),
            on_open_subagent: cb_update(&weak, |this, subagent_id, cx| {
                cx.emit(ChatViewEvent::OpenSubagent {
                    chat_id: this.chat_id.clone(),
                    subagent_id,
                });
            }),
            on_stop_subagent: cb_update(&weak, |this, subagent_id, cx| {
                cx.emit(ChatViewEvent::StopSubagent {
                    chat_id: this.chat_id.clone(),
                    subagent_id,
                });
            }),
            on_toggle_background_task_entry,
            on_open_background_task: cb_update(&weak, |this, task_id, cx| {
                cx.emit(ChatViewEvent::OpenBackgroundTask {
                    chat_id: this.chat_id.clone(),
                    task_id,
                });
            }),
            on_stop_background_task: cb_update(&weak, |this, task_id, cx| {
                cx.emit(ChatViewEvent::StopBackgroundTask {
                    chat_id: this.chat_id.clone(),
                    task_id,
                });
            }),
        }
    }
}
