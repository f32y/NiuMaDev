//! Prebuilt `WeakEntity<ChatView>` row callbacks shared across all transcript rows.

use std::rc::Rc;

use gpui::{App, SharedString, WeakEntity, Window};
use nmd_protocol::id::{BackgroundTaskId, SubagentId};

use crate::image_cache::ImageOpenHandler;
use crate::mermaid::MermaidLightboxRequest;

use super::{ChatView, ChatViewEvent};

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
    pub(super) on_open_mermaid: MermaidOpenHandler,
    pub(super) on_open_url: SharedStringHandler,
    pub(super) on_open_file: SharedStringHandler,
    pub(super) on_reveal_file: SharedStringHandler,
    pub(super) on_toggle_code_expand: SharedStringHandler,
    pub(super) on_toggle_mermaid_code: SharedStringHandler,
    pub(super) on_toggle_plan_chip: SharedStringHandler,
    pub(super) on_toggle_work_group: SharedStringHandler,
    pub(super) on_toggle_semantic_group: SharedStringHandler,
    pub(super) on_toggle_tool_step: SharedStringHandler,
    pub(super) on_toggle_diff_body: SharedStringHandler,
    pub(super) on_toggle_diff_footer: SharedStringHandler,
    pub(super) on_review_diff_footer: SharedStringHandler,
    pub(super) on_show_all_diff_files: SharedStringHandler,
    pub(super) on_toggle_diff_file: SharedStringHandler,
    pub(super) on_fork_turn: TurnHandler,
    pub(super) on_toggle_subagent_group: SharedStringHandler,
    pub(super) on_toggle_subagent_card: SharedStringHandler,
    pub(super) on_open_subagent: SubagentIdHandler,
    pub(super) on_stop_subagent: SubagentIdHandler,
    pub(super) on_toggle_background_task_entry: BackgroundTaskToggleHandler,
    pub(super) on_open_background_task: BackgroundTaskIdHandler,
    pub(super) on_stop_background_task: BackgroundTaskIdHandler,
}

impl ChatRowCallbacks {
    pub(super) fn new(weak: WeakEntity<ChatView>) -> Self {
        let on_copy_text = {
            let weak = weak.clone();
            Rc::new(move |text, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |_this, cx| cx.emit(ChatViewEvent::CopyText(text)));
            })
        };

        let on_open_image: ImageOpenHandler = {
            let weak = weak.clone();
            Rc::new(move |request, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |_this, cx| {
                    cx.emit(ChatViewEvent::OpenImageLightbox(request));
                });
            })
        };

        let on_open_mermaid: MermaidOpenHandler = {
            let weak = weak.clone();
            Rc::new(move |request, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |_this, cx| {
                    cx.emit(ChatViewEvent::OpenMermaidLightbox(request));
                });
            })
        };

        let on_open_url = {
            let weak = weak.clone();
            Rc::new(move |url, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |_this, cx| cx.emit(ChatViewEvent::OpenUrl(url)));
            })
        };

        let on_open_file = {
            let weak = weak.clone();
            Rc::new(move |path, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |_this, cx| cx.emit(ChatViewEvent::OpenFile(path)));
            })
        };

        let on_reveal_file = {
            let weak = weak.clone();
            Rc::new(move |path, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |_this, cx| cx.emit(ChatViewEvent::RevealFile(path)));
            })
        };

        let on_toggle_code_expand = {
            let weak = weak.clone();
            Rc::new(move |block_key, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, cx| this.toggle_code_block(block_key, cx));
            })
        };

        let on_toggle_mermaid_code = {
            let weak = weak.clone();
            Rc::new(move |block_key, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, cx| this.toggle_mermaid_code(block_key, cx));
            })
        };

        let on_toggle_plan_chip = {
            let weak = weak.clone();
            Rc::new(move |key, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, cx| this.toggle_plan_chip(key, cx));
            })
        };

        let on_toggle_work_group = {
            let weak = weak.clone();
            Rc::new(move |key, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, cx| this.toggle_work_group(key, cx));
            })
        };

        let on_toggle_semantic_group = {
            let weak = weak.clone();
            Rc::new(move |id, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, cx| this.toggle_semantic_group(id, cx));
            })
        };

        let on_toggle_tool_step = {
            let weak = weak.clone();
            Rc::new(move |id, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, cx| this.toggle_tool_step(id, cx));
            })
        };

        let on_toggle_diff_body = {
            let weak = weak.clone();
            Rc::new(move |key, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, cx| this.toggle_diff_body(key, cx));
            })
        };

        let on_toggle_diff_footer = {
            let weak = weak.clone();
            Rc::new(move |key, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, cx| this.toggle_diff_footer(key, cx));
            })
        };

        let on_review_diff_footer = {
            let weak = weak.clone();
            Rc::new(move |key, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, cx| this.review_diff_footer(key, cx));
            })
        };

        let on_show_all_diff_files = {
            let weak = weak.clone();
            Rc::new(move |key, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, cx| this.show_all_diff_files(key, cx));
            })
        };

        let on_toggle_diff_file = {
            let weak = weak.clone();
            Rc::new(move |file_key, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, cx| this.toggle_diff_file(file_key, cx));
            })
        };

        let on_fork_turn = {
            let weak = weak.clone();
            Rc::new(move |turn: u32, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, cx| {
                    let preview = this.turn_reply_preview(turn);
                    let is_latest_turn = this.is_latest_turn(turn);

                    cx.emit(ChatViewEvent::ForkTurn {
                        chat_id: this.chat_id.clone(),
                        turn,
                        preview,
                        is_latest_turn,
                    });
                });
            })
        };

        let on_toggle_subagent_group = {
            let weak = weak.clone();
            Rc::new(move |key, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, cx| this.toggle_subagent_group(key, cx));
            })
        };

        let on_toggle_subagent_card = {
            let weak = weak.clone();
            Rc::new(move |key, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, cx| this.toggle_subagent_card(key, cx));
            })
        };

        let on_open_subagent = {
            let weak = weak.clone();
            Rc::new(move |subagent_id, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, cx| {
                    cx.emit(ChatViewEvent::OpenSubagent {
                        chat_id: this.chat_id.clone(),
                        subagent_id,
                    });
                });
            })
        };

        let on_stop_subagent = {
            let weak = weak.clone();
            Rc::new(move |subagent_id, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, cx| {
                    cx.emit(ChatViewEvent::StopSubagent {
                        chat_id: this.chat_id.clone(),
                        subagent_id,
                    });
                });
            })
        };

        let on_toggle_background_task_entry = {
            let weak = weak.clone();
            Rc::new(
                move |entry_key,
                      row_key,
                      task_id,
                      needs_lazy_load,
                      _window: &mut Window,
                      cx: &mut App| {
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

        let on_open_background_task = {
            let weak = weak.clone();
            Rc::new(move |task_id, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, cx| {
                    cx.emit(ChatViewEvent::OpenBackgroundTask {
                        chat_id: this.chat_id.clone(),
                        task_id,
                    });
                });
            })
        };

        let on_stop_background_task =
            Rc::new(move |task_id, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, cx| {
                    cx.emit(ChatViewEvent::StopBackgroundTask {
                        chat_id: this.chat_id.clone(),
                        task_id,
                    });
                });
            });

        Self {
            on_copy_text,
            on_open_image,
            on_open_mermaid,
            on_open_url,
            on_open_file,
            on_reveal_file,
            on_toggle_code_expand,
            on_toggle_mermaid_code,
            on_toggle_plan_chip,
            on_toggle_work_group,
            on_toggle_semantic_group,
            on_toggle_tool_step,
            on_toggle_diff_body,
            on_toggle_diff_footer,
            on_review_diff_footer,
            on_show_all_diff_files,
            on_toggle_diff_file,
            on_fork_turn,
            on_toggle_subagent_group,
            on_toggle_subagent_card,
            on_open_subagent,
            on_stop_subagent,
            on_toggle_background_task_entry,
            on_open_background_task,
            on_stop_background_task,
        }
    }
}
