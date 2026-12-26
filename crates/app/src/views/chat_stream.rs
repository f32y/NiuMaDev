//! Shared live chat stream lifecycle controller for `WorkspaceView` and `SideChatPane`.
//!
//! Owns initial snapshot hydration, empty-snapshot preservation, batched `ChatPatch`
//! pumping, and incremental lag/gap recovery inside a single drop-cancelling GPUI task.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use anyhow::Error;
use gpui::{
    AnyWindowHandle, App, AppContext, Context, Entity, SharedString, Task, WeakEntity, Window,
};
use nmd_base::id::ChatId;
use nmd_chat_core::{PrependOutcome, TranscriptStreamKey};
use nmd_chat_ui::{
    ChatTranscriptHost, ChatView, HtmlDocumentLoader, ImageByteLoader, PreparsedHistoryPage,
    PromptCardsPanel, PromptCardsPanelStyle,
};
use nmd_protocol::state::{ChatWidthPreference, FrameRateLimit};

use crate::app_runtime::{
    AppRuntime, AttachedChat, DEFAULT_HISTORY_TAIL_SIZE, HISTORY_PAGE_SIZE, PreparedHistoryPage,
    RecoveredChatStream,
};
use crate::utils::{BroadcastBatch, recv_broadcast_batch};

pub(crate) struct ChatViewHostConfig {
    pub workspace_root: Option<SharedString>,
    pub image_loader: Option<ImageByteLoader>,
    pub html_loader: Option<HtmlDocumentLoader>,
    pub render_window: Option<AnyWindowHandle>,
    pub display_refresh_interval: Option<Duration>,
    pub frame_rate_limit: FrameRateLimit,
    pub auto_load_external_images: bool,
    pub window_visible: bool,
    pub side_chat_action_enabled: bool,
    pub compact_subagent_mode: bool,
    pub suppress_empty_hint: bool,
}

impl ChatViewHostConfig {
    pub(crate) fn apply(&self, view: &mut ChatView, cx: &mut Context<ChatView>) {
        if self.compact_subagent_mode {
            view.set_compact_subagent_mode(true, cx);
        }
        if self.side_chat_action_enabled {
            view.set_side_chat_action_enabled(true);
        }
        if self.suppress_empty_hint {
            view.set_suppress_empty_hint(true);
        }

        view.set_workspace_root(self.workspace_root.clone());

        if let Some(loader) = self.image_loader.clone() {
            view.set_image_loader(loader);
        }
        if let Some(loader) = self.html_loader.clone() {
            view.set_html_loader(loader);
        }
        if let Some(window) = self.render_window {
            view.set_render_window(Some(window));
        }
        if self.display_refresh_interval.is_some() {
            view.set_display_refresh_interval(self.display_refresh_interval);
        }

        view.set_frame_rate_limit(self.frame_rate_limit, cx);
        view.set_auto_load_external_images(self.auto_load_external_images, cx);
        view.set_window_visible(self.window_visible, cx);
    }
}

pub(crate) fn spawn_chat_view<V>(
    chat_id: ChatId,
    workspace_name: impl Into<SharedString>,
    chat_width: ChatWidthPreference,
    config: &ChatViewHostConfig,
    cx: &mut Context<V>,
) -> Entity<ChatView> {
    let workspace_name = workspace_name.into();
    cx.new(|cx| {
        let mut view = ChatView::new(chat_id, workspace_name, chat_width, cx);
        config.apply(&mut view, cx);
        view
    })
}

pub(crate) fn spawn_bound_chat_view<V>(
    chat_id: ChatId,
    workspace_name: impl Into<SharedString>,
    chat_width: ChatWidthPreference,
    config: &ChatViewHostConfig,
    cx: &mut Context<V>,
) -> (ChatTranscriptHost, Entity<ChatView>) {
    let host = ChatTranscriptHost::new(cx);
    let view = spawn_chat_view(chat_id, workspace_name, chat_width, config, cx);
    host.bind_chat(&view, cx);
    (host, view)
}

pub(crate) fn spawn_prompt_cards_panel<V>(
    style: PromptCardsPanelStyle,
    image_loader: Option<ImageByteLoader>,
    cx: &mut Context<V>,
) -> Entity<PromptCardsPanel> {
    cx.new(|cx| {
        let mut panel = PromptCardsPanel::new(style, cx);
        if let Some(loader) = image_loader {
            panel.set_image_loader(loader);
        }
        panel
    })
}

pub(crate) fn prepend_history_page(
    pane: &mut ChatView,
    stream: TranscriptStreamKey,
    request_epoch: u64,
    expected_before_seq: usize,
    prepared: PreparedHistoryPage,
    cx: &mut Context<ChatView>,
) -> PrependOutcome {
    pane.prepend_preparsed_history_page(
        PreparsedHistoryPage {
            stream,
            request_epoch,
            expected_before_seq,
            start_seq: prepared.start_index,
            has_more_before: prepared.has_more_before,
            total_items: prepared.total_items,
            prepared: prepared.prepared_items,
        },
        cx,
    )
}

/// Loads one older main-chat history page off the UI thread and prepends it into `pane_weak`,
/// clearing the loading indicator on failure for matching `request_epoch`.
pub(crate) fn spawn_load_older_history_page<V: 'static>(
    runtime: &AppRuntime,
    pane_weak: WeakEntity<ChatView>,
    chat_id: ChatId,
    before_index: usize,
    request_epoch: u64,
    cx: &mut Context<V>,
) {
    let load_fut = runtime.load_history_page(&chat_id, before_index, HISTORY_PAGE_SIZE, cx);

    cx.spawn(async move |_, cx| {
        let res = load_fut.await;
        let stream = TranscriptStreamKey::Main(chat_id);

        let _ = pane_weak.update(cx, |pane, cx| match res {
            Ok(prepared) => {
                let _ =
                    prepend_history_page(pane, stream, request_epoch, before_index, prepared, cx);
            }
            Err(_) => pane.finish_older_history_load(request_epoch, cx),
        });
    })
    .detach();
}

/// Extracts non-whitespace selection text from `pane` (off-thread when needed) and runs `on_ready`
/// on `V` with the active `Window` handle when still alive. Returns `true` when extraction ran.
pub(crate) fn extract_chat_selection_with_window<V: 'static>(
    host: &mut V,
    pane: &Entity<ChatView>,
    clear_selection: bool,
    window: &mut Window,
    cx: &mut Context<V>,
    on_ready: impl Fn(&mut V, SharedString, Option<&mut Window>, &mut Context<V>) + 'static,
) -> bool {
    if !pane.read(cx).has_non_whitespace_selection() {
        return false;
    }

    if pane.read(cx).selection_needs_async_extract() {
        let weak_host = cx.weak_entity();
        let window_handle = window.window_handle();

        pane.update(cx, |pane, cx| {
            pane.extract_selected_text_for_action(cx, move |selected, pane, cx| {
                if clear_selection {
                    pane.clear_selection(cx);
                }

                let run = |cx: &mut App, window: Option<&mut Window>| {
                    let _ = weak_host.update(cx, |host, cx| {
                        on_ready(host, selected.clone(), window, cx);
                    });
                };

                if window_handle
                    .update(cx, |_, window, cx| run(cx, Some(window)))
                    .is_err()
                {
                    run(cx, None);
                }
            });
        });

        return true;
    }

    let selected = pane.read(cx).selected_text();

    if selected.trim().is_empty() {
        return false;
    }

    if clear_selection {
        pane.update(cx, |pane, cx| pane.clear_selection(cx));
    }

    on_ready(host, SharedString::from(selected), Some(window), cx);

    true
}

pub(crate) struct AttachedSnapshotMeta {
    pub has_unloaded_history: bool,
    pub title: String,
    pub latest_activity_at_ms: Option<u64>,
}

pub(crate) enum StreamAttachmentEvent {
    Attached(AttachedSnapshotMeta),
    AttachError(Error),
    Updated,
}

/// Manages a single `ChatView`'s live attachment to `AppRuntime`, cancelling attach,
/// patch pumping, and lag recovery automatically when dropped.
pub(crate) struct ChatStreamAttachment {
    attached_live: Rc<Cell<bool>>,
    _task: Option<Task<()>>,
}

impl ChatStreamAttachment {
    pub(crate) fn detached() -> Self {
        Self {
            attached_live: Rc::new(Cell::new(false)),
            _task: None,
        }
    }

    pub(crate) fn is_live(&self) -> bool {
        self.attached_live.get()
    }

    pub(crate) fn attach<V: 'static>(
        chat_id: ChatId,
        pane: &Entity<ChatView>,
        bridge: AppRuntime,
        mut on_event: impl FnMut(&mut V, StreamAttachmentEvent, &mut Context<V>) + 'static,
        cx: &mut Context<V>,
    ) -> Self {
        let attached_live = Rc::new(Cell::new(false));
        let attached_flag = Rc::clone(&attached_live);
        let pane_weak = pane.downgrade();
        let attach_fut = bridge.attach_chat(&chat_id, DEFAULT_HISTORY_TAIL_SIZE, cx);

        let task = cx.spawn(async move |this, cx| {
            let mut patches_rx = match attach_fut.await {
                Ok(AttachedChat::Live {
                    prepared_snapshot,
                    patches_rx,
                }) => {
                    let snap = prepared_snapshot.snapshot();
                    let has_unloaded_history = snap.cursor.start_index > 0;
                    let title = snap.slots.title.clone();
                    let incoming_is_empty = snap.cursor.revision == 0 && snap.items.is_empty();

                    let Ok(latest_activity_at_ms) = pane_weak.update(cx, |pane, cx| {
                        let existing_has_content =
                            pane.cursor().revision > 0 || !pane.items().is_empty();

                        if !(existing_has_content && incoming_is_empty) {
                            pane.apply_preparsed_snapshot(prepared_snapshot, cx);
                        }

                        pane.latest_activity_at_ms()
                    }) else {
                        return;
                    };

                    attached_flag.set(true);

                    if this
                        .update(cx, |this, cx| {
                            on_event(
                                this,
                                StreamAttachmentEvent::Attached(AttachedSnapshotMeta {
                                    has_unloaded_history,
                                    title,
                                    latest_activity_at_ms,
                                }),
                                cx,
                            );
                        })
                        .is_err()
                    {
                        return;
                    }

                    patches_rx
                }
                Err(err) => {
                    let _ = this.update(cx, |this, cx| {
                        on_event(this, StreamAttachmentEvent::AttachError(err), cx);
                    });
                    return;
                }
            };

            loop {
                match recv_broadcast_batch(&mut patches_rx, None).await {
                    BroadcastBatch::Items { items, lagged } => {
                        let Ok(summary) =
                            pane_weak.update(cx, |pane, cx| pane.apply_patches_batch(&items, cx))
                        else {
                            break;
                        };

                        if this
                            .update(cx, |this, cx| {
                                on_event(this, StreamAttachmentEvent::Updated, cx);
                            })
                            .is_err()
                        {
                            break;
                        }

                        if !(lagged || summary.revision_gap) {
                            continue;
                        }
                    }
                    BroadcastBatch::Lagged => {}
                    BroadcastBatch::Closed => break,
                }

                let Ok(revision) = pane_weak.read_with(cx, |pane, _| pane.cursor().revision) else {
                    break;
                };

                let recover_fut = cx.update(|cx| {
                    bridge.recover_chat_stream(&chat_id, revision, DEFAULT_HISTORY_TAIL_SIZE, cx)
                });

                let Ok(recovered) = recover_fut.await else {
                    continue;
                };

                match recovered {
                    RecoveredChatStream::Patches(missed) => {
                        if pane_weak
                            .update(cx, |pane, cx| {
                                pane.apply_patches_batch(&missed, cx);
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                    RecoveredChatStream::Snapshot(attached) => {
                        let AttachedChat::Live {
                            prepared_snapshot,
                            patches_rx: next_rx,
                        } = *attached;

                        if pane_weak
                            .update(cx, |pane, cx| {
                                pane.apply_preparsed_snapshot(prepared_snapshot, cx);
                            })
                            .is_err()
                        {
                            break;
                        }

                        patches_rx = next_rx;
                    }
                }

                if this
                    .update(cx, |this, cx| {
                        on_event(this, StreamAttachmentEvent::Updated, cx);
                    })
                    .is_err()
                {
                    break;
                }
            }
        });

        Self {
            attached_live,
            _task: Some(task),
        }
    }
}
