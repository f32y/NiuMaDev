use std::collections::HashMap;
use std::future::Future;
use std::hash::Hash;
use std::sync::Arc;

use parking_lot::Mutex;
use tokio::sync::{mpsc, oneshot};

use crate::agent_client::ClientEvent;

/// Tracks cancellable in-flight permission, question, or URL prompts keyed by driver request ID.
pub struct PendingInteractionMap<K> {
    cancels: HashMap<K, oneshot::Sender<()>>,
}

impl<K> Default for PendingInteractionMap<K> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K> PendingInteractionMap<K> {
    pub fn new() -> Self {
        Self {
            cancels: HashMap::new(),
        }
    }

    pub fn insert(&mut self, key: K, cancel_tx: oneshot::Sender<()>)
    where
        K: Eq + Hash,
    {
        self.cancels.insert(key, cancel_tx);
    }

    pub fn remove(&mut self, key: &K)
    where
        K: Eq + Hash,
    {
        self.cancels.remove(key);
    }

    pub fn cancel(&mut self, key: &K) -> bool
    where
        K: Eq + Hash,
    {
        if let Some(cancel_tx) = self.cancels.remove(key) {
            let _ = cancel_tx.send(());
            true
        } else {
            false
        }
    }

    pub fn cancel_all(&mut self) {
        for (_, cancel_tx) in self.cancels.drain() {
            let _ = cancel_tx.send(());
        }
    }
}

enum BridgeDispatch<D> {
    Dispatched {
        resp_rx: oneshot::Receiver<D>,
        cancel_rx: oneshot::Receiver<()>,
    },
    ChannelClosed,
}

fn begin_cancellable_interaction<S, K, D, FMap, FEvent>(
    state: &Arc<Mutex<S>>,
    map_mut: &FMap,
    key: &K,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    make_event: FEvent,
) -> BridgeDispatch<D>
where
    K: Eq + Hash + Clone,
    FMap: Fn(&mut S) -> &mut PendingInteractionMap<K>,
    FEvent: FnOnce(oneshot::Sender<D>) -> ClientEvent,
{
    let (resp_tx, resp_rx) = oneshot::channel::<D>();
    let (cancel_tx, cancel_rx) = oneshot::channel::<()>();

    {
        let mut guard = state.lock();
        map_mut(&mut guard).insert(key.clone(), cancel_tx);
    }

    if events_tx.send(make_event(resp_tx)).is_err() {
        let mut guard = state.lock();
        map_mut(&mut guard).remove(key);
        return BridgeDispatch::ChannelClosed;
    }

    BridgeDispatch::Dispatched { resp_rx, cancel_rx }
}

fn spawn_bridge_waiter<S, K, D, FMap, FReply, Fut>(
    state: &Arc<Mutex<S>>,
    map_mut: FMap,
    key: K,
    resp_rx: oneshot::Receiver<D>,
    cancel_rx: oneshot::Receiver<()>,
    cancelled_decision: D,
    reply: FReply,
) where
    S: Send + 'static,
    K: Eq + Hash + Clone + Send + 'static,
    D: Send + 'static,
    FMap: Fn(&mut S) -> &mut PendingInteractionMap<K> + Send + Sync + 'static,
    FReply: FnOnce(D) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let state_clone = Arc::clone(state);

    tokio::spawn(async move {
        tokio::select! {
            _ = cancel_rx => {
                let mut guard = state_clone.lock();
                map_mut(&mut guard).remove(&key);
            }

            res = resp_rx => {
                {
                    let mut guard = state_clone.lock();
                    map_mut(&mut guard).remove(&key);
                }
                let decision = res.unwrap_or(cancelled_decision);
                reply(decision).await;
            }
        }
    });
}

/// Bridges one driver interactive request (permission, question, or URL elicitation) to
/// `ClientEvent`, registering cancellation in `PendingInteractionMap` and delivering the
/// resulting decision via `reply` (synchronously when the event channel is already closed).
pub fn bridge_cancellable_interaction<S, K, D, FMap, FEvent, FReply>(
    state: &Arc<Mutex<S>>,
    map_mut: FMap,
    key: K,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    make_event: FEvent,
    cancelled_decision: D,
    reply: FReply,
) where
    S: Send + 'static,
    K: Eq + Hash + Clone + Send + 'static,
    D: Send + 'static,
    FMap: Fn(&mut S) -> &mut PendingInteractionMap<K> + Send + Sync + 'static,
    FEvent: FnOnce(oneshot::Sender<D>) -> ClientEvent,
    FReply: FnOnce(D) + Send + 'static,
{
    match begin_cancellable_interaction(state, &map_mut, &key, events_tx, make_event) {
        BridgeDispatch::ChannelClosed => reply(cancelled_decision),
        BridgeDispatch::Dispatched { resp_rx, cancel_rx } => spawn_bridge_waiter(
            state,
            map_mut,
            key,
            resp_rx,
            cancel_rx,
            cancelled_decision,
            move |decision| async move { reply(decision) },
        ),
    }
}

/// Async variant of `bridge_cancellable_interaction` for drivers whose reply path awaits an
/// asynchronous transport call (such as DSH `$events/result`).
pub fn bridge_cancellable_interaction_async<S, K, D, FMap, FEvent, FReply, Fut>(
    state: &Arc<Mutex<S>>,
    map_mut: FMap,
    key: K,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    make_event: FEvent,
    cancelled_decision: D,
    reply: FReply,
) where
    S: Send + 'static,
    K: Eq + Hash + Clone + Send + 'static,
    D: Send + 'static,
    FMap: Fn(&mut S) -> &mut PendingInteractionMap<K> + Send + Sync + 'static,
    FEvent: FnOnce(oneshot::Sender<D>) -> ClientEvent,
    FReply: FnOnce(D) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    match begin_cancellable_interaction(state, &map_mut, &key, events_tx, make_event) {
        BridgeDispatch::ChannelClosed => {
            tokio::spawn(reply(cancelled_decision));
        }
        BridgeDispatch::Dispatched { resp_rx, cancel_rx } => spawn_bridge_waiter(
            state,
            map_mut,
            key,
            resp_rx,
            cancel_rx,
            cancelled_decision,
            reply,
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use nmd_protocol::chat::UrlPrompt;
    use tokio::sync::Notify;

    use super::*;
    use crate::agent_client::UrlDecision;

    #[derive(Default)]
    struct DummyState {
        pending: PendingInteractionMap<String>,
    }

    fn dummy_url_prompt() -> UrlPrompt {
        UrlPrompt {
            elicitation_request_id: "req-1".to_string(),
            elicitation_id: "elicit-1".to_string(),
            tool_call_id: None,
            message: "Sign in".to_string(),
            url: "https://example.com".to_string(),
            display_host: "example.com".to_string(),
            subagent_id: None,
            subagent_label: None,
        }
    }

    #[tokio::test]
    async fn bridge_delivers_user_decision_and_clears_pending_entry() {
        let state = Arc::new(Mutex::new(DummyState::default()));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let replied = Arc::new(Notify::new());
        let accepted = Arc::new(AtomicBool::new(false));

        let replied_cb = Arc::clone(&replied);
        let accepted_cb = Arc::clone(&accepted);

        bridge_cancellable_interaction(
            &state,
            |s| &mut s.pending,
            "req-1".to_string(),
            &tx,
            |responder| ClientEvent::UrlRequested {
                prompt: dummy_url_prompt(),
                responder,
            },
            UrlDecision::Cancelled,
            move |decision| {
                accepted_cb.store(matches!(decision, UrlDecision::Accepted), Ordering::Release);
                replied_cb.notify_one();
            },
        );

        let ClientEvent::UrlRequested { responder, .. } = rx.recv().await.expect("event") else {
            panic!("expected UrlRequested");
        };

        let _ = responder.send(UrlDecision::Accepted);
        replied.notified().await;
        assert!(accepted.load(Ordering::Acquire));
        assert!(!state.lock().pending.cancel(&"req-1".to_string()));
    }

    #[tokio::test]
    async fn bridge_falls_back_synchronously_when_receiver_is_closed() {
        let state = Arc::new(Mutex::new(DummyState::default()));
        let (tx, rx) = mpsc::unbounded_channel();
        drop(rx);
        let called = Arc::new(AtomicBool::new(false));
        let called_cb = Arc::clone(&called);

        bridge_cancellable_interaction(
            &state,
            |s| &mut s.pending,
            "req-closed".to_string(),
            &tx,
            |responder| ClientEvent::UrlRequested {
                prompt: dummy_url_prompt(),
                responder,
            },
            UrlDecision::Cancelled,
            move |decision| {
                called_cb.store(
                    matches!(decision, UrlDecision::Cancelled),
                    Ordering::Release,
                );
            },
        );

        assert!(called.load(Ordering::Acquire));
        assert!(!state.lock().pending.cancel(&"req-closed".to_string()));
    }
}
