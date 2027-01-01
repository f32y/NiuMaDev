//! Shared live chat stream lifecycle controller for `WorkspaceView` and `SideChatPane`.
//!
//! Owns initial snapshot loading, empty-snapshot preservation, batched `ChatDelta`
//! pumping, and incremental lag/gap recovery inside a single drop-cancelling GPUI task.

use std::cell::Cell;
use std::future::Future;
use std::rc::Rc;
use std::time::Duration;

use anyhow::Error;
use gpui::{
    AnyWindowHandle, App, AppContext, AsyncApp, Context, Entity, SharedString, Task, WeakEntity,
    Window,
};
use gpui_tokio::Tokio;
use nmd_base::id::{ChatId, DeviceId};
use nmd_chat_core::{PrependOutcome, TranscriptStreamKey};
use nmd_chat_ui::{
    ChatTranscriptHost, ChatView, HtmlDocumentLoader, ImageByteLoader, PreparsedHistoryPage,
    PromptCardsPanel, PromptCardsPanelStyle,
};
use nmd_protocol::state::{ChatWidthPreference, FrameRateLimit};

use crate::app_runtime::{
    AppRuntime, AttachedChat, DEFAULT_HISTORY_TAIL_SIZE, DesktopRemoteClientManager,
    HISTORY_PAGE_SIZE, PreparedHistoryPage, RecoveredChatStream,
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

/// Loads one older remote main-chat history page off the UI thread and prepends it into
/// `pane_weak`, clearing the loading indicator on failure for matching `request_epoch`.
pub(crate) fn spawn_load_older_remote_history_page<V: 'static>(
    manager: DesktopRemoteClientManager,
    host_id: DeviceId,
    pane_weak: WeakEntity<ChatView>,
    chat_id: ChatId,
    before_index: usize,
    request_epoch: u64,
    cx: &mut Context<V>,
) {
    let chat_for_load = chat_id.clone();

    let load_task = Tokio::spawn(cx, async move {
        manager
            .load_history_page(host_id, chat_for_load, before_index, HISTORY_PAGE_SIZE)
            .await
    });

    cx.spawn(async move |_, cx| {
        let res = load_task.await;
        let stream = TranscriptStreamKey::Main(chat_id);

        let _ = pane_weak.update(cx, |pane, cx| match res {
            Ok(Ok(prepared)) => {
                let _ =
                    prepend_history_page(pane, stream, request_epoch, before_index, prepared, cx);
            }
            _ => pane.finish_older_history_load(request_epoch, cx),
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StreamAttachmentState {
    Detached,
    Attaching,
    Live,
    Failed,
}

/// Manages a single `ChatView`'s live attachment to `AppRuntime` or a remote peer, cancelling
/// attach, patch pumping, and lag recovery automatically when dropped.
pub(crate) struct ChatStreamAttachment {
    state: Rc<Cell<StreamAttachmentState>>,
    _task: Option<Task<()>>,
}

impl ChatStreamAttachment {
    pub(crate) fn detached() -> Self {
        Self {
            state: Rc::new(Cell::new(StreamAttachmentState::Detached)),
            _task: None,
        }
    }

    pub(crate) fn is_live(&self) -> bool {
        self.state.get() == StreamAttachmentState::Live
    }

    pub(crate) fn is_attaching(&self) -> bool {
        self.state.get() == StreamAttachmentState::Attaching
    }

    pub(crate) fn attach<V: 'static>(
        chat_id: ChatId,
        pane: &Entity<ChatView>,
        bridge: AppRuntime,
        on_event: impl FnMut(&mut V, StreamAttachmentEvent, &mut Context<V>) + 'static,
        cx: &mut Context<V>,
    ) -> Self {
        let attach_fut = bridge.attach_chat(&chat_id, DEFAULT_HISTORY_TAIL_SIZE, cx);

        Self::attach_with(
            pane,
            attach_fut,
            move |revision, cx| {
                let fut = cx.update(|cx| {
                    bridge.recover_chat_stream(&chat_id, revision, DEFAULT_HISTORY_TAIL_SIZE, cx)
                });
                async move { fut.await.ok() }
            },
            (),
            on_event,
            cx,
        )
    }

    pub(crate) fn attach_remote<V: 'static>(
        host_id: DeviceId,
        chat_id: ChatId,
        pane: &Entity<ChatView>,
        manager: DesktopRemoteClientManager,
        on_event: impl FnMut(&mut V, StreamAttachmentEvent, &mut Context<V>) + 'static,
        cx: &mut Context<V>,
    ) -> Self {
        struct RemoteDetachGuard {
            manager: DesktopRemoteClientManager,
            host_id: DeviceId,
            chat_id: ChatId,
        }

        impl Drop for RemoteDetachGuard {
            fn drop(&mut self) {
                self.manager
                    .detach_chat(self.host_id.clone(), self.chat_id.clone());
            }
        }

        let attach_manager = manager.clone();
        let attach_host = host_id.clone();
        let attach_chat = chat_id.clone();

        let attach_task = Tokio::spawn(cx, async move {
            attach_manager
                .attach_chat(attach_host, attach_chat, DEFAULT_HISTORY_TAIL_SIZE)
                .await
        });

        let attach_fut = async move {
            match attach_task.await {
                Ok(Ok(attached)) => Ok(attached),
                Ok(Err(err)) => Err(err.into()),
                Err(err) => Err(err.into()),
            }
        };

        let detach_guard = RemoteDetachGuard {
            manager: manager.clone(),
            host_id: host_id.clone(),
            chat_id: chat_id.clone(),
        };

        Self::attach_with(
            pane,
            attach_fut,
            move |revision, cx| {
                let recover_manager = manager.clone();
                let recover_host = host_id.clone();
                let recover_chat = chat_id.clone();

                let recover_task = cx.update(|cx| {
                    Tokio::spawn(cx, async move {
                        recover_manager
                            .recover_chat_stream(
                                recover_host,
                                recover_chat,
                                revision,
                                DEFAULT_HISTORY_TAIL_SIZE,
                            )
                            .await
                    })
                });

                async move { recover_task.await.ok().and_then(Result::ok) }
            },
            detach_guard,
            on_event,
            cx,
        )
    }

    fn attach_with<V, FAttach, FRecover, FRecoverFut, G>(
        pane: &Entity<ChatView>,
        attach_fut: FAttach,
        mut recover: FRecover,
        guard: G,
        mut on_event: impl FnMut(&mut V, StreamAttachmentEvent, &mut Context<V>) + 'static,
        cx: &mut Context<V>,
    ) -> Self
    where
        V: 'static,
        FAttach: Future<Output = Result<AttachedChat, Error>> + 'static,
        FRecover: FnMut(u64, &mut AsyncApp) -> FRecoverFut + 'static,
        FRecoverFut: Future<Output = Option<RecoveredChatStream>> + 'static,
        G: 'static,
    {
        let state = Rc::new(Cell::new(StreamAttachmentState::Attaching));
        let state_flag = Rc::clone(&state);
        let pane_weak = pane.downgrade();

        let task = cx.spawn(async move |this, cx| {
            let _guard = guard;

            let mut patches_rx = match attach_fut.await {
                Ok(AttachedChat {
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
                        state_flag.set(StreamAttachmentState::Failed);
                        return;
                    };

                    state_flag.set(StreamAttachmentState::Live);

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
                    state_flag.set(StreamAttachmentState::Failed);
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
                            pane_weak.update(cx, |pane, cx| pane.apply_deltas_batch(&items, cx))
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

                let Some(recovered) = recover(revision, cx).await else {
                    continue;
                };

                match recovered {
                    RecoveredChatStream::Patches(missed) => {
                        if pane_weak
                            .update(cx, |pane, cx| {
                                pane.apply_deltas_batch(&missed, cx);
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                    RecoveredChatStream::Snapshot(attached) => {
                        let AttachedChat {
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
            state,
            _task: Some(task),
        }
    }
}
