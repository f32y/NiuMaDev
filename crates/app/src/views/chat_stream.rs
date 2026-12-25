//! Shared live chat stream lifecycle controller for `WorkspaceView` and `SideChatPane`.
//!
//! Owns initial snapshot hydration, empty-snapshot preservation, batched `ChatPatch`
//! pumping, and incremental lag/gap recovery inside a single drop-cancelling GPUI task.

use std::cell::Cell;
use std::rc::Rc;

use anyhow::Error;
use gpui::{Context, Entity, Task};
use nmd_base::id::ChatId;
use nmd_chat_ui::ChatView;

use crate::app_runtime::{
    AppRuntime, AttachedChat, DEFAULT_HISTORY_TAIL_SIZE, RecoveredChatStream,
};
use crate::utils::{BroadcastBatch, recv_broadcast_batch};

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
