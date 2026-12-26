//! Prebuilt `WeakEntity<ChatView>` row callbacks shared across all transcript rows.

use std::rc::Rc;

use gpui::{App, Context, SharedString, WeakEntity, Window};
use nmd_base::id::{BackgroundTaskId, ChatId, SubagentId};

use super::{ChatView, ChatViewEvent};
use crate::disclosures::DisclosureToggleHandler;
use crate::html_frame::HtmlPreviewActionHandler;
use crate::image_cache::{ImageContextMenuHandler, ImageOpenHandler};
use crate::markdown::TableColResizeHandler;
use crate::mermaid::MermaidLightboxRequest;

type ValueHandler<T> = Rc<dyn Fn(T, &mut Window, &mut App)>;

type BiValueHandler<A, B> = Rc<dyn Fn(A, B, &mut Window, &mut App)>;

type BackgroundTaskToggleHandler =
    Rc<dyn Fn(SharedString, SharedString, BackgroundTaskId, bool, &mut Window, &mut App)>;

/// Reusable row callbacks constructed once in `ChatView::new` using `WeakEntity<ChatView>`,
/// eliminating dozens of per-row closure heap allocations on every transcript render frame.
pub(super) struct ChatRowCallbacks {
    pub(super) on_copy_text: ValueHandler<SharedString>,
    pub(super) on_open_image: ImageOpenHandler,
    pub(super) on_image_context_menu: ImageContextMenuHandler,
    pub(super) on_open_mermaid: ValueHandler<MermaidLightboxRequest>,
    pub(super) on_html_preview_action: HtmlPreviewActionHandler,
    pub(super) on_open_url: ValueHandler<SharedString>,
    pub(super) on_open_file: ValueHandler<SharedString>,
    pub(super) on_reveal_file: ValueHandler<SharedString>,
    pub(super) on_toggle_code_expand: ValueHandler<SharedString>,
    pub(super) on_toggle_markdown_view: ValueHandler<SharedString>,
    pub(super) on_resize_table_columns: TableColResizeHandler,
    pub(super) on_toggle_disclosure: DisclosureToggleHandler,
    pub(super) on_review_diff_footer: ValueHandler<SharedString>,
    pub(super) on_show_all_diff_files: ValueHandler<SharedString>,
    pub(super) on_copy_turn: ValueHandler<u32>,
    pub(super) on_fork_turn: ValueHandler<u32>,
    pub(super) on_open_subagent: ValueHandler<SubagentId>,
    pub(super) on_stop_subagent: ValueHandler<SubagentId>,
    pub(super) on_toggle_background_task_entry: BackgroundTaskToggleHandler,
    pub(super) on_open_background_task: ValueHandler<BackgroundTaskId>,
    pub(super) on_stop_background_task: ValueHandler<BackgroundTaskId>,
}

fn cb_emit<T: 'static>(
    weak: &WeakEntity<ChatView>,
    make_event: fn(T) -> ChatViewEvent,
) -> ValueHandler<T> {
    cb_update(weak, move |this, value, cx| {
        this.cancel_pending_drag(cx);
        cx.emit(make_event(value));
    })
}

fn cb_chat_event<T: 'static>(
    weak: &WeakEntity<ChatView>,
    make_event: impl Fn(ChatId, T) -> ChatViewEvent + 'static,
) -> ValueHandler<T> {
    cb_update(weak, move |this, value, cx| {
        cx.emit(make_event(this.chat_id.clone(), value));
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

fn cb_update_win<T: 'static>(
    weak: &WeakEntity<ChatView>,
    f: impl Fn(&mut ChatView, T, &mut Window, &mut Context<ChatView>) + 'static,
) -> ValueHandler<T> {
    let weak = weak.clone();
    Rc::new(move |value, window, cx| {
        let _ = weak.update(cx, |this, cx| f(this, value, window, cx));
    })
}

fn cb_update2<A: 'static, B: 'static>(
    weak: &WeakEntity<ChatView>,
    f: impl Fn(&mut ChatView, A, B, &mut Context<ChatView>) + 'static,
) -> BiValueHandler<A, B> {
    let weak = weak.clone();
    Rc::new(move |a, b, _window, cx| {
        let _ = weak.update(cx, |this, cx| f(this, a, b, cx));
    })
}

impl ChatRowCallbacks {
    pub(super) fn new(weak: WeakEntity<ChatView>) -> Self {
        let weak_bg = weak.clone();

        Self {
            on_copy_text: cb_update(&weak, |_this, text, cx| {
                cx.emit(ChatViewEvent::CopyText(text));
                cx.emit(ChatViewEvent::FocusComposer);
            }),
            on_open_image: cb_emit(&weak, ChatViewEvent::OpenImageLightbox),
            on_image_context_menu: cb_update_win(&weak, ChatView::open_image_context_menu),
            on_open_mermaid: cb_emit(&weak, ChatViewEvent::OpenMermaidLightbox),
            on_html_preview_action: cb_update_win(&weak, ChatView::handle_html_preview_action),
            on_open_url: cb_emit(&weak, ChatViewEvent::OpenUrl),
            on_open_file: cb_emit(&weak, ChatViewEvent::OpenFile),
            on_reveal_file: cb_emit(&weak, ChatViewEvent::RevealFile),
            on_toggle_code_expand: cb_update(&weak, ChatView::toggle_code_block),
            on_toggle_markdown_view: cb_update(&weak, ChatView::toggle_markdown_view),
            on_resize_table_columns: cb_update2(&weak, ChatView::set_table_col_widths),
            on_toggle_disclosure: cb_update2(&weak, ChatView::toggle_disclosure),
            on_review_diff_footer: cb_update(&weak, ChatView::review_diff_footer),
            on_show_all_diff_files: cb_update(&weak, ChatView::show_all_diff_files),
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
            on_open_subagent: cb_chat_event(&weak, |chat_id, subagent_id| {
                ChatViewEvent::OpenSubagent {
                    chat_id,
                    subagent_id,
                }
            }),
            on_stop_subagent: cb_chat_event(&weak, |chat_id, subagent_id| {
                ChatViewEvent::StopSubagent {
                    chat_id,
                    subagent_id,
                }
            }),
            on_toggle_background_task_entry: Rc::new(
                move |entry_key, row_key, task_id, needs_lazy_load, _window, cx| {
                    let _ = weak_bg.update(cx, |this, cx| {
                        this.toggle_background_task_entry(
                            entry_key,
                            row_key,
                            task_id,
                            needs_lazy_load,
                            cx,
                        );
                    });
                },
            ),
            on_open_background_task: cb_chat_event(&weak, |chat_id, task_id| {
                ChatViewEvent::OpenBackgroundTask { chat_id, task_id }
            }),
            on_stop_background_task: cb_chat_event(&weak, |chat_id, task_id| {
                ChatViewEvent::StopBackgroundTask { chat_id, task_id }
            }),
        }
    }
}
