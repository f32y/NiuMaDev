use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc as std_mpsc};
use std::time::Duration;

use gpui::{Modifiers, TestAppContext, VisualTestContext};
use gpui_tokio::Tokio;
use nmd_app_core::MAX_CACHED_BACKGROUND_VIEWS;
use nmd_base::FieldPatch;
use nmd_base::id::{ChatId, ExternalChatId, ProviderId, SubagentId, ToolCallId};
use nmd_chat::agent_client::{
    BoxFuture, ChatSessionStart, ClientCapabilities, ClientEvent, InitializeOutcome, PromptOutcome,
    PromptStopReason, PromptSubmission, SharedAgentClient, SubagentDelta, TranscriptEvent,
};
use nmd_chat::error::ChatError;
use nmd_chat::external_sessions::ExternalScanRootsOverride;
use nmd_chat::handoff::FORK_HANDOFF_OPEN_TAG;
use nmd_chat::test_support::{TestAgentClient, fn_client_factory, simple_client_factory};
use nmd_chat_ui::{MessageActionTarget, PreparedRow};
use nmd_protocol::chat::{
    ChatConfigOption, ChatPhase, ConfigSelectOption, PermissionOption, PermissionOptionType,
    PermissionPrompt, SubagentOperation, SubagentStatus, ToolCallType, TranscriptItem,
};
use nmd_protocol::provider::{
    DiscoveredProviderModel, ModelOptionChoice, ModelOptionDescriptor, ProviderType,
};
use nmd_protocol::workspace::ChatLifecycle;
use nmd_storage::mcp::McpServerConfig;
use nmd_storage::preferences::StatusBarItemId;
use parking_lot::Mutex;
use tempfile::TempDir;
use tokio::sync::{mpsc, oneshot};
use tokio::time::sleep;

use super::super::test_support::{
    click_debug, click_debug_no_park, init_test_app, mount_main_view, mount_main_view_raw,
    pump_until, wait_for_runtime, wait_until,
};
use super::helpers::{
    ScriptedSubagentClient, ScriptedSubagentState, mock_capture_factory, mock_streaming_factory,
};
use crate::app_runtime::{AppRuntime, now_ms};
use crate::views::composer_view::ComposerEvent;

#[gpui::test]
async fn live_runtime_streaming_turn_and_lru_view_eviction(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge =
        AppRuntime::open_in_memory_with_factory(temp_dir.path(), Some(mock_streaming_factory()))
            .expect("open mock runtime bridge");
    init_test_app(cx);
    let (view, visual_cx) = mount_main_view_raw(bridge, cx);

    // Wait for Tokio ChatRuntime boot to settle on real wall time.
    pump_until(visual_cx, |visual_cx| {
        view.read_with(visual_cx, |v, cx| v.state().read(cx).runtime_ready())
    })
    .await;
    let store = view.read_with(visual_cx, |v, _| v.state().clone());
    assert!(store.read_with(visual_cx, |s, _| s.runtime_ready()));

    let ws_id = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace("/tmp/e2e-repo".to_string(), Some("E2E".to_string()), cx)
            .expect("add workspace");
        store
            .create_chat(Some(ws.id.clone()), None, Some("Live Turn".to_string()), cx)
            .expect("create chat");

        ws.id
    });

    visual_cx.run_until_parked();
    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    visual_cx.update(|window, cx| {
        composer.update(cx, |composer, cx| {
            composer.set_draft_text("Please update lib.rs", window, cx);
            composer.submit_current(window, cx);
        });
    });

    // Wait for mock turn stream + TurnFooter diff summary to arrive in ChatView.
    for _ in 0..50 {
        visual_cx.run_until_parked();

        let settled = view.read_with(visual_cx, |v, cx| {
            let Some(pane) = v.workspace_view().read(cx).active_chat_view() else {
                return false;
            };

            pane.read(cx)
                .rows()
                .iter()
                .any(|row| matches!(row.as_ref(), PreparedRow::TurnFooter(_)))
        });

        if settled {
            break;
        }

        let wait = visual_cx.update(|_window, cx| {
            Tokio::spawn(cx, async {
                sleep(Duration::from_millis(15)).await;
            })
        });
        let _ = wait.await;
    }

    let has_expected_rows = view.read_with(visual_cx, |v, cx| {
        let pane = v
            .workspace_view()
            .read(cx)
            .active_chat_view()
            .expect("chat pane");
        let rows = pane.read(cx).rows();
        let has_user = rows
            .iter()
            .any(|row| matches!(row.as_ref(), PreparedRow::UserMessage(_)));

        let has_work = rows
            .iter()
            .any(|row| matches!(row.as_ref(), PreparedRow::WorkGroup(_)));
        let has_assistant = rows
            .iter()
            .any(|row| matches!(row.as_ref(), PreparedRow::AssistantMarkdown(_)));

        let has_diff_footer = rows.iter().any(|row| {
            matches!(
                row.as_ref(),
                PreparedRow::TurnFooter(footer) if footer.diff_files.len() == 1 && footer.total_added == 2
            )
        });

        has_user && has_work && has_assistant && has_diff_footer
    });

    assert!(
        has_expected_rows,
        "expected UserMessage, WorkGroup, AssistantMarkdown, and TurnFooter with diff counts"
    );

    // Toggle status bar preference item and verify store state updates cleanly.
    store.update(visual_cx, |store, cx| {
        store.toggle_status_bar_item(StatusBarItemId::Ttft, cx);

        let ttft_visible = store
            .preferences()
            .status_bar_items
            .iter()
            .find(|item| item.id == StatusBarItemId::Ttft)
            .is_some_and(|item| item.visible);
        assert!(!ttft_visible);
    });

    // Creating more than MAX_CACHED_BACKGROUND_VIEWS chats evicts oldest cached panes.
    for idx in 0..8 {
        store.update(visual_cx, |store, cx| {
            store
                .create_chat(
                    Some(ws_id.clone()),
                    None,
                    Some(format!("Extra Chat {idx}")),
                    cx,
                )
                .expect("create extra chat");
        });

        visual_cx.run_until_parked();
    }

    let cached_count = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).cached_chat_count()
    });
    assert!(
        cached_count <= MAX_CACHED_BACKGROUND_VIEWS,
        "cached chat panes ({cached_count}) must not exceed MAX_CACHED_BACKGROUND_VIEWS"
    );
}

#[gpui::test]
async fn fork_from_historical_turn_confirms_truncates_and_sends_handoff_context(
    cx: &mut TestAppContext,
) {
    init_test_app(cx);
    let data_dir = TempDir::new().expect("data dir");
    let project_dir = TempDir::new().expect("project dir");
    let captured = Arc::new(Mutex::new(Vec::new()));

    let bridge = AppRuntime::open_in_memory_with_factory(
        data_dir.path(),
        Some(mock_capture_factory(Arc::clone(&captured))),
    )
    .expect("open runtime");
    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);
    wait_for_runtime(&bridge, visual_cx).await;
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |s, cx| {
        s.add_workspace(
            project_dir.path().to_string_lossy().to_string(),
            Some("ForkWS".to_string()),
            cx,
        )
        .expect("add workspace")
    });

    let source_chat = store.update(visual_cx, |s, cx| {
        s.create_chat(
            Some(ws.id.clone()),
            None,
            Some("Architecture Plan".to_string()),
            cx,
        )
        .expect("create chat")
    });

    visual_cx.run_until_parked();

    let (chat_view, composer) = view.read_with(visual_cx, |v, cx| {
        let ws_view = v.workspace_view().read(cx);
        (
            ws_view.active_chat_view().expect("active chat view"),
            ws_view.composer_view().clone(),
        )
    });

    // Run 2 real completed turns through ChatRuntime + Composer.
    for (expected_footers, prompt) in [
        (1usize, "First turn architecture question"),
        (2usize, "Second turn deep dive excluded"),
    ] {
        composer.update_in(visual_cx, |composer, window, cx| {
            composer.set_draft_text(prompt, window, cx);
            composer.submit_current(window, cx);
        });

        for _ in 0..120 {
            visual_cx.run_until_parked();

            let footer_count = chat_view.read_with(visual_cx, |pane, _| {
                pane.rows()
                    .iter()
                    .filter(|row| matches!(row.as_ref(), PreparedRow::TurnFooter(_)))
                    .count()
            });

            if footer_count >= expected_footers {
                break;
            }

            visual_cx
                .background_executor
                .timer(Duration::from_millis(15))
                .await;
        }
    }

    visual_cx.run_until_parked();

    let turn_1_footer_key = chat_view.read_with(visual_cx, |pane, _| {
        pane.rows()
            .iter()
            .find_map(|row| match row.as_ref() {
                PreparedRow::TurnFooter(footer) if footer.turn == 1 => Some(footer.key.clone()),
                _ => None,
            })
            .expect("turn 1 footer row")
    });

    // Hover Turn 1 so its quick-action bar fades in and click its Fork button.
    assert_eq!(turn_1_footer_key.as_ref(), "turn-footer-1");

    chat_view.update(visual_cx, |pane, cx| {
        pane.set_message_row_hover(
            turn_1_footer_key.clone(),
            MessageActionTarget::AgentTurn(1),
            true,
            cx,
        );
    });

    wait_until(visual_cx, 40, 16, |visual_cx| {
        visual_cx.debug_bounds("turn-fork:turn-footer-1").is_some()
    })
    .await;
    click_debug_no_park(visual_cx, "turn-fork:turn-footer-1");
    visual_cx.run_until_parked();
    let cancel_bounds = visual_cx
        .debug_bounds("confirm-cancel:confirm-fork-turn")
        .expect("fork confirm cancel button");

    assert!(
        visual_cx
            .debug_bounds("confirm-ok:confirm-fork-turn")
            .is_some(),
        "fork confirm dialog must appear"
    );

    // Cancelling must leave the chat list unchanged.
    visual_cx.simulate_click(cancel_bounds.center(), Modifiers::none());

    wait_until(visual_cx, 20, 20, |visual_cx| {
        visual_cx
            .debug_bounds("confirm-ok:confirm-fork-turn")
            .is_none()
    })
    .await;

    assert_eq!(store.read_with(visual_cx, |s, _| s.chats().len()), 1);

    // Re-hover Turn 1 (clicking Cancel moved pointer away) and confirm Fork from Turn 1.
    chat_view.update(visual_cx, |pane, cx| {
        pane.set_message_row_hover(
            turn_1_footer_key.clone(),
            MessageActionTarget::AgentTurn(1),
            true,
            cx,
        );
    });

    wait_until(visual_cx, 40, 16, |visual_cx| {
        visual_cx.debug_bounds("turn-fork:turn-footer-1").is_some()
    })
    .await;
    click_debug(visual_cx, "turn-fork:turn-footer-1");

    click_debug(visual_cx, "confirm-ok:confirm-fork-turn");

    assert!(
        pump_until(visual_cx, |vcx| {
            store.read_with(vcx, |s, _| {
                s.active_chat_id()
                    .is_some_and(|id| id != &source_chat.chat_id)
            })
        })
        .await,
        "confirming fork from turn should switch to forked chat"
    );

    let forked_chat_id = store
        .read_with(visual_cx, |s, _| s.active_chat_id().cloned())
        .expect("active forked chat id");
    assert_ne!(forked_chat_id, source_chat.chat_id);
    assert_eq!(store.read_with(visual_cx, |s, _| s.chats().len()), 2);

    let forked_summary = store
        .read_with(visual_cx, |s, _| {
            s.chats()
                .iter()
                .find(|c| c.chat_id == forked_chat_id)
                .cloned()
        })
        .expect("forked chat summary");

    assert_eq!(forked_summary.title, "Architecture Plan (Fork #1)");
    assert_eq!(
        forked_summary.parent_chat_id,
        Some(source_chat.chat_id.clone())
    );
    assert_eq!(forked_summary.forked_from_turn, Some(1));
    assert!(forked_summary.forked_from_item_id.is_some());

    let forked_view = view.read_with(visual_cx, |v, cx| {
        v.workspace_view()
            .read(cx)
            .active_chat_view()
            .expect("forked active chat view")
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            forked_view.read_with(vcx, |pane, _| !pane.items().is_empty())
        })
        .await,
        "forked chat view should hydrate inherited turns from SQLite"
    );

    assert!(
        forked_view.read_with(visual_cx, |pane, _| {
            !pane.items().is_empty() && pane.items().iter().all(|item| item.turn() <= 1)
        }),
        "forked chat view must only hydrate turns 1..=1"
    );

    assert!(
        forked_view.read_with(visual_cx, |pane, _| {
            matches!(
                pane.rows().first().map(AsRef::as_ref),
                Some(PreparedRow::ForkBanner(_))
            ) && matches!(
                pane.rows().last().map(AsRef::as_ref),
                Some(PreparedRow::ForkBoundary(_))
            )
        }),
        "forked chat must show fork context banner at top and boundary divider after inherited turn 1"
    );

    assert!(visual_cx.debug_bounds("fork-context-banner").is_some());
    assert!(visual_cx.debug_bounds("fork-open-parent-btn").is_some());
    assert!(visual_cx.debug_bounds("fork-boundary-divider").is_some());

    // Submit a prompt in the forked chat and verify handoff context reaches the provider.
    captured.lock().clear();
    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Try Option B instead", window, cx);
        composer.submit_current(window, cx);
    });
    wait_until(visual_cx, 120, 15, |_visual_cx| !captured.lock().is_empty()).await;

    let submissions = captured.lock().clone();

    assert_eq!(submissions.len(), 1);
    assert!(submissions[0].text.starts_with(FORK_HANDOFF_OPEN_TAG));
    assert!(
        submissions[0]
            .text
            .contains("First turn architecture question")
    );
    assert!(
        !submissions[0]
            .text
            .contains("Second turn deep dive excluded")
    );
    assert!(submissions[0].text.ends_with("Try Option B instead"));

    // Wait for the follow-up turn to settle and verify ForkBoundary remains between turn 1 and turn 2.
    for _ in 0..120 {
        visual_cx.run_until_parked();

        let footer_count = forked_view.read_with(visual_cx, |pane, _| {
            pane.rows()
                .iter()
                .filter(|row| matches!(row.as_ref(), PreparedRow::TurnFooter(_)))
                .count()
        });

        if footer_count >= 2 {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    visual_cx.run_until_parked();

    forked_view.read_with(visual_cx, |pane, _| {
        let rows = pane.rows();
        let footer_1_idx = rows
            .iter()
            .position(|row| matches!(row.as_ref(), PreparedRow::TurnFooter(f) if f.turn == 1))
            .expect("inherited turn 1 footer");

        let boundary_idx = rows
            .iter()
            .position(|row| matches!(row.as_ref(), PreparedRow::ForkBoundary(_)))
            .expect("fork boundary divider");
        let user_2_idx = rows
            .iter()
            .position(|row| matches!(row.as_ref(), PreparedRow::UserMessage(u) if u.turn == 2))
            .expect("new turn 2 user message");

        assert_eq!(boundary_idx, footer_1_idx + 1);
        assert_eq!(user_2_idx, boundary_idx + 1);
    });

    // Clicking Open parent navigates back to the parent chat.
    click_debug(visual_cx, "fork-open-parent-btn");
    assert_eq!(
        store.read_with(visual_cx, |s, _| s.active_chat_id().cloned()),
        Some(source_chat.chat_id.clone())
    );

    // Return to the forked chat and delete the parent chat: banner stays visible without Open parent.
    store.update(visual_cx, |store, cx| {
        store.select_chat(&forked_chat_id, cx);
    });
    visual_cx.run_until_parked();

    store.update(visual_cx, |store, cx| {
        store
            .delete_chat(&source_chat.chat_id, cx)
            .expect("delete parent chat");
    });

    visual_cx.run_until_parked();
    assert!(visual_cx.debug_bounds("fork-context-banner").is_some());
    assert!(visual_cx.debug_bounds("fork-open-parent-btn").is_none());
}

#[gpui::test]
async fn rewind_turn_ui_gates_by_capability_selects_scope_truncates_and_prefills_composer(
    cx: &mut TestAppContext,
) {
    use nmd_chat::agent_client::{RewindChatOutcome, RewindChatRequest};
    use nmd_protocol::chat::RewindScope;
    use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
    use tokio::time::sleep;

    struct MockRewindClient {
        events_tx: UnboundedSender<ClientEvent>,
        rewinds: Arc<Mutex<Vec<RewindChatRequest>>>,
        supports_rewind: bool,
    }

    impl TestAgentClient for MockRewindClient {
        fn initialize(&self) -> BoxFuture<'_, Result<InitializeOutcome, ChatError>> {
            let supports_rewind = self.supports_rewind;

            Box::pin(async move {
                Ok(InitializeOutcome {
                    agent_name: Some("MockRewind".to_string()),
                    agent_version: Some("1.0".to_string()),
                    capabilities: ClientCapabilities {
                        supports_images: true,
                        supports_rewind_conversation: supports_rewind,
                        supports_rewind_files: supports_rewind,
                        ..ClientCapabilities::default()
                    },
                })
            })
        }

        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
            let tx = self.events_tx.clone();

            Box::pin(async move {
                let _ = tx.send(ClientEvent::AssistantTextDelta {
                    delta: format!("ok: {}", submission.text),
                });
                sleep(Duration::from_millis(15)).await;

                Ok(PromptOutcome {
                    stop_reason: PromptStopReason::EndTurn,
                    usage: None,
                })
            })
        }

        fn rewind_chat(
            &self,
            request: RewindChatRequest,
        ) -> BoxFuture<'_, Result<RewindChatOutcome, ChatError>> {
            self.rewinds.lock().push(request);
            Box::pin(async { Ok(RewindChatOutcome::default()) })
        }
    }

    init_test_app(cx);
    let data_dir = TempDir::new().expect("data dir");
    let project_dir = TempDir::new().expect("project dir");
    let rewinds = Arc::new(Mutex::new(Vec::new()));
    let rewinds_for_factory = Arc::clone(&rewinds);

    let factory = fn_client_factory(move |request| {
        let (events_tx, rx) = unbounded_channel();

        let client: SharedAgentClient = Arc::new(MockRewindClient {
            events_tx,
            rewinds: Arc::clone(&rewinds_for_factory),
            supports_rewind: request.provider.ty() == ProviderType::Claude,
        });

        Ok((client, rx))
    });

    let bridge = AppRuntime::open_in_memory_with_factory(data_dir.path(), Some(factory))
        .expect("in-memory bridge");
    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);
    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let workspace = store.update(visual_cx, |s, cx| {
        s.add_workspace(
            project_dir.path().to_string_lossy().to_string(),
            Some("Rewind WS".to_string()),
            cx,
        )
        .expect("add workspace")
    });

    let providers = store.read_with(visual_cx, |s, _| s.providers().to_vec());

    let claude_provider = providers
        .iter()
        .find(|p| p.ty() == ProviderType::Claude)
        .cloned()
        .expect("builtin claude provider");

    let acp_provider = providers
        .iter()
        .find(|p| p.ty() == ProviderType::Antigravity)
        .cloned()
        .expect("builtin antigravity provider");

    let acp_chat = store.update(visual_cx, |s, cx| {
        s.create_chat(
            Some(workspace.id.clone()),
            Some(acp_provider.id.clone()),
            Some("ACP No Rewind".to_string()),
            cx,
        )
        .expect("create acp chat")
    });

    visual_cx.run_until_parked();

    let (acp_view, composer) = view.read_with(visual_cx, |v, cx| {
        let ws_view = v.workspace_view().read(cx);
        (
            ws_view.active_chat_view().expect("acp active chat view"),
            ws_view.composer_view().clone(),
        )
    });

    // 1. Run 1 turn on ACP/Antigravity chat and verify Rewind button stays hidden on hover.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("No native rewind here", window, cx);
        composer.submit_current(window, cx);
    });

    for _ in 0..120 {
        visual_cx.run_until_parked();

        let footers = acp_view.read_with(visual_cx, |pane, _| {
            pane.rows()
                .iter()
                .filter(|row| matches!(row.as_ref(), PreparedRow::TurnFooter(_)))
                .count()
        });

        if footers >= 1 {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    let acp_user_key = acp_view.read_with(visual_cx, |pane, _| {
        pane.rows()
            .iter()
            .find_map(|row| match row.as_ref() {
                PreparedRow::UserMessage(u) if u.turn == 1 => Some(u.key.clone()),
                _ => None,
            })
            .expect("acp turn 1 user row")
    });

    acp_view.update(visual_cx, |pane, cx| {
        pane.set_message_row_hover(
            acp_user_key.clone(),
            MessageActionTarget::User(acp_user_key.clone()),
            true,
            cx,
        );
    });

    for _ in 0..20 {
        visual_cx.run_until_parked();
        visual_cx
            .background_executor
            .timer(Duration::from_millis(16))
            .await;
    }

    assert!(
        visual_cx.debug_bounds("user-rewind:turn-1").is_none(),
        "ACP chat must hide Rewind button"
    );
    let _ = acp_chat;

    // 2. Create Claude chat, run 2 real turns, hover Turn 2 user bubble, pick scope, and rewind.
    let chat = store.update(visual_cx, |s, cx| {
        s.create_chat(
            Some(workspace.id.clone()),
            Some(claude_provider.id.clone()),
            Some("Rewind UI Chat".to_string()),
            cx,
        )
        .expect("create claude chat")
    });

    visual_cx.run_until_parked();

    let chat_view = view.read_with(visual_cx, |v, cx| {
        v.workspace_view()
            .read(cx)
            .active_chat_view()
            .expect("claude active chat view")
    });

    for (expected_footers, prompt) in [
        (1usize, "First prompt stays"),
        (2usize, "Second prompt to edit"),
    ] {
        composer.update_in(visual_cx, |composer, window, cx| {
            composer.set_draft_text(prompt, window, cx);
            composer.submit_current(window, cx);
        });

        for _ in 0..120 {
            visual_cx.run_until_parked();

            let footers = chat_view.read_with(visual_cx, |pane, _| {
                pane.rows()
                    .iter()
                    .filter(|row| matches!(row.as_ref(), PreparedRow::TurnFooter(_)))
                    .count()
            });

            if footers >= expected_footers {
                break;
            }

            visual_cx
                .background_executor
                .timer(Duration::from_millis(15))
                .await;
        }
    }

    let turn_2_user_key = chat_view.read_with(visual_cx, |pane, _| {
        pane.rows()
            .iter()
            .find_map(|row| match row.as_ref() {
                PreparedRow::UserMessage(u) if u.turn == 2 => Some(u.key.clone()),
                _ => None,
            })
            .expect("claude turn 2 user row")
    });

    chat_view.update(visual_cx, |pane, cx| {
        pane.set_message_row_hover(
            turn_2_user_key.clone(),
            MessageActionTarget::User(turn_2_user_key.clone()),
            true,
            cx,
        );
    });

    wait_until(visual_cx, 40, 16, |visual_cx| {
        visual_cx.debug_bounds("user-rewind:turn-2").is_some()
    })
    .await;
    click_debug(visual_cx, "user-rewind:turn-2");

    click_debug(visual_cx, "rewind-scope:conversation");

    click_debug_no_park(visual_cx, "confirm-ok:confirm-rewind-turn");

    for _ in 0..120 {
        visual_cx.run_until_parked();

        if !rewinds.lock().is_empty()
            && chat_view.read_with(visual_cx, |pane, _| {
                !pane.items().is_empty() && pane.items().iter().all(|item| item.turn() < 2)
            })
        {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(16))
            .await;
    }

    let _ = chat;
    let captured_rewinds = rewinds.lock().clone();
    assert_eq!(captured_rewinds.len(), 1);
    assert_eq!(captured_rewinds[0].target_turn, 2);
    assert_eq!(captured_rewinds[0].scope, RewindScope::ConversationOnly);

    assert!(
        chat_view.read_with(visual_cx, |pane, _| {
            !pane.items().is_empty() && pane.items().iter().all(|item| item.turn() < 2)
        }),
        "chat view must truncate turn 2 items after rewind"
    );

    let composer_text = view.read_with(visual_cx, |v, cx| {
        v.workspace_view()
            .read(cx)
            .composer_view()
            .read(cx)
            .draft_text(cx)
    });

    assert_eq!(
        composer_text, "Second prompt to edit",
        "rewound prompt must be restored to composer"
    );
}

#[gpui::test]
async fn hibernated_chat_persists_across_restart_closes_and_resumes_with_background_warmup(
    cx: &mut TestAppContext,
) {
    use tokio::sync::Notify;

    init_test_app(cx);

    // Part 1: Hibernated flag persists in SQLite `sessions.hibernated` across restart,
    // and the Hibernated card's Close Tab button honors `confirm_before_close_tab`.
    let persist_dir = TempDir::new().expect("persist data dir");

    let (ws_id, chat_a_id) = {
        let bridge =
            AppRuntime::open_at(persist_dir.path().to_path_buf()).expect("open persistent db");
        let (view, visual_cx) = mount_main_view(bridge, cx);

        let store = view.read_with(visual_cx, |v, _| v.state().clone());

        let (ws, chat_a) = store.update(visual_cx, |s, cx| {
            let ws = s
                .add_workspace(
                    "/tmp/niumadev-hib-persist".to_string(),
                    Some("PersistWs".to_string()),
                    cx,
                )
                .expect("add workspace");

            let chat_a = s
                .create_chat(Some(ws.id.clone()), None, Some("Sleeping".to_string()), cx)
                .expect("create chat a");
            let chat_b = s
                .create_chat(Some(ws.id.clone()), None, Some("Awake".to_string()), cx)
                .expect("create chat b");
            s.ensure_chat_persisted(&chat_a.chat_id);
            s.ensure_chat_persisted(&chat_b.chat_id);

            s.select_chat(&chat_a.chat_id, cx);
            s.hibernate_chat(&chat_a.chat_id, cx);

            (ws, chat_a)
        });

        visual_cx.run_until_parked();
        assert!(visual_cx.debug_bounds("hibernated-chat-card").is_some());
        assert!(visual_cx.debug_bounds("hibernated-resume-btn").is_some());
        assert!(visual_cx.debug_bounds("hibernated-close-btn").is_some());
        store
            .read_with(visual_cx, |s, _| s.runtime().clone())
            .flush_db()
            .await;

        (ws.id, chat_a.chat_id)
    };

    // Reopen from the same SQLite directory to simulate an app restart.
    {
        let reopened =
            AppRuntime::open_at(persist_dir.path().to_path_buf()).expect("reopen persistent db");
        let (view, visual_cx) = mount_main_view(reopened, cx);
        let (store, overlays) =
            view.read_with(visual_cx, |v, _| (v.state().clone(), v.overlays().clone()));

        store.read_with(visual_cx, |s, _| {
            let active = s.active_chat().expect("restored active chat");
            assert_eq!(active.chat_id, chat_a_id);
            assert!(
                active.hibernated,
                "hibernated flag must survive restart via sessions table"
            );
            assert!(!s.background_views().contains(&chat_a_id));
        });

        assert!(
            visual_cx.debug_bounds("hibernated-chat-card").is_some(),
            "reopened hibernated chat must render hibernated card"
        );

        // Close Tab button respects confirm_before_close_tab.
        store.update(visual_cx, |s, cx| {
            s.update_prefs(|p| p.confirm_before_close_tab = Some(true), cx);
        });
        visual_cx.run_until_parked();
        click_debug(visual_cx, "hibernated-close-btn");
        assert!(overlays.read_with(visual_cx, |o, _| o.is_confirm_open()));

        click_debug(visual_cx, "confirm-ok:confirm-close-chat");

        let close_bridge = store.read_with(visual_cx, |s, _| {
            assert!(!s.chats().iter().any(|c| c.chat_id == chat_a_id));
            s.runtime().clone()
        });
        let history = close_bridge
            .list_workspace_chat_history(&ws_id)
            .await
            .expect("history records");
        let closed = history
            .iter()
            .find(|r| r.chat_id == chat_a_id)
            .expect("closed chat preserved in history");

        assert_eq!(closed.lifecycle, ChatLifecycle::Closed);
        assert!(!closed.hibernated);
    }

    // Part 2: Resuming immediately loads persisted messages, kicks off background harness startup
    // without a resuming spinner, and sending while starting shows `Starting` while reusing the
    // single in-flight harness startup.
    struct PausedWarmClient {
        events_tx: mpsc::UnboundedSender<ClientEvent>,
        startup_barrier: Option<Arc<Notify>>,
        paused_in_init: Option<Arc<AtomicBool>>,
    }

    impl TestAgentClient for PausedWarmClient {
        fn initialize(&self) -> BoxFuture<'_, Result<InitializeOutcome, ChatError>> {
            let startup_barrier = self.startup_barrier.clone();
            let paused_in_init = self.paused_in_init.clone();

            Box::pin(async move {
                if let Some(entered) = paused_in_init {
                    entered.store(true, Ordering::SeqCst);
                }
                if let Some(notify) = startup_barrier {
                    notify.notified().await;
                }

                Ok(InitializeOutcome {
                    capabilities: ClientCapabilities {
                        supports_resume: true,
                        ..ClientCapabilities::default()
                    },
                    agent_name: Some("Warm Test".to_string()),
                    agent_version: Some("1.0".to_string()),
                })
            })
        }

        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
            let events_tx = self.events_tx.clone();

            Box::pin(async move {
                let _ = events_tx.send(ClientEvent::AssistantTextDelta {
                    delta: format!("Echo: {}", submission.text),
                });

                Ok(PromptOutcome {
                    stop_reason: PromptStopReason::EndTurn,
                    usage: None,
                })
            })
        }
    }

    let data_dir = TempDir::new().expect("warm data dir");
    let ws_dir = TempDir::new().expect("warm ws dir");
    let spawn_count = Arc::new(AtomicUsize::new(0));
    let pause_next = Arc::new(AtomicBool::new(false));
    let startup_barrier = Arc::new(Notify::new());
    let paused_in_init = Arc::new(AtomicBool::new(false));
    let spawn_count_for_factory = Arc::clone(&spawn_count);
    let pause_next_for_factory = Arc::clone(&pause_next);
    let barrier_for_factory = Arc::clone(&startup_barrier);
    let paused_for_factory = Arc::clone(&paused_in_init);

    let factory = simple_client_factory(move |events_tx| {
        spawn_count_for_factory.fetch_add(1, Ordering::SeqCst);
        let should_pause = pause_next_for_factory.load(Ordering::SeqCst);

        PausedWarmClient {
            events_tx,
            startup_barrier: should_pause.then(|| Arc::clone(&barrier_for_factory)),
            paused_in_init: should_pause.then(|| Arc::clone(&paused_for_factory)),
        }
    });

    let bridge = AppRuntime::open_in_memory_with_factory(data_dir.path(), Some(factory))
        .expect("warm bridge");
    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);
    wait_for_runtime(&bridge, visual_cx).await;

    let runtime = bridge.chat_runtime().expect("runtime started");
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |s, cx| {
        s.add_workspace(
            ws_dir.path().to_string_lossy().to_string(),
            Some("WarmWs".to_string()),
            cx,
        )
        .expect("add workspace")
    });

    let chat = store.update(visual_cx, |s, cx| {
        s.create_chat(
            Some(ws.id.clone()),
            Some(ProviderId::from("codex")),
            Some("Warm Resume".to_string()),
            cx,
        )
        .expect("create chat")
    });

    visual_cx.run_until_parked();

    // Complete turn 1 so we have persisted messages to verify upon resume.
    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("First turn before sleep", window, cx);
        composer.submit_current(window, cx);
    });

    wait_until(visual_cx, 120, 10, |visual_cx| {
        view.read_with(visual_cx, |v, cx| {
            v.workspace_view()
                .read(cx)
                .active_chat_view()
                .is_some_and(|pane| pane.read(cx).items().len() >= 2)
        })
    })
    .await;

    assert_eq!(spawn_count.load(Ordering::SeqCst), 1);

    // Hibernate and verify ActiveChat is evicted from ChatRuntime memory.
    store.update(visual_cx, |s, cx| {
        s.hibernate_chat(&chat.chat_id, cx);
    });
    wait_until(visual_cx, 80, 10, |_visual_cx| {
        runtime.get_active_chat(&chat.chat_id).is_none()
    })
    .await;
    assert!(
        runtime.get_active_chat(&chat.chat_id).is_none(),
        "hibernating must evict ActiveChat from ChatRuntime"
    );
    assert!(visual_cx.debug_bounds("hibernated-chat-card").is_some());

    // Pause the next harness spawn so we can observe immediate message hydration and
    // concurrent prompt submission while background warm-up is still in flight.
    pause_next.store(true, Ordering::SeqCst);
    click_debug(visual_cx, "hibernated-resume-btn");

    // Immediately after clicking Resume (while harness initialize is still blocked):
    // 1. Hibernated card is gone (no resuming spinner).
    // 2. Persisted turn 1 messages are already loaded in ChatView.
    assert!(visual_cx.debug_bounds("hibernated-chat-card").is_none());

    assert!(
        pump_until(visual_cx, |vcx| {
            view.read_with(vcx, |v, cx| {
                v.workspace_view()
                    .read(cx)
                    .active_chat_view()
                    .is_some_and(|pane| pane.read(cx).items().len() >= 2)
            })
        })
        .await,
        "resumed chat must load persisted messages from SQLite while harness warms up"
    );

    let loaded_count = view.read_with(visual_cx, |v, cx| {
        v.workspace_view()
            .read(cx)
            .active_chat_view()
            .expect("chat view mounted immediately")
            .read(cx)
            .items()
            .len()
    });

    assert!(
        loaded_count >= 2,
        "resumed chat must immediately load persisted messages, got {loaded_count}"
    );

    // Wait for background warm-up to enter initialize().
    wait_until(visual_cx, 80, 10, |_visual_cx| {
        paused_in_init.load(Ordering::SeqCst)
    })
    .await;
    assert!(
        paused_in_init.load(Ordering::SeqCst),
        "resuming must start the harness in the background"
    );
    assert_eq!(spawn_count.load(Ordering::SeqCst), 2);

    // Send a prompt while background warm-up is still blocked -> shows Starting just like a new tab.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Second turn while warming", window, cx);
        composer.submit_current(window, cx);
    });
    visual_cx.run_until_parked();
    let phase_while_starting =
        store.read_with(visual_cx, |s, _| s.active_chat().map(|entry| entry.phase));

    assert_eq!(
        phase_while_starting,
        Some(ChatPhase::Starting),
        "sending while resumed harness is still starting must enter Starting phase"
    );

    // Release the background startup barrier -> turn 2 finishes using the SAME warmed harness.
    startup_barrier.notify_waiters();

    wait_until(visual_cx, 120, 10, |visual_cx| {
        view.read_with(visual_cx, |v, cx| {
            v.workspace_view()
                .read(cx)
                .active_chat_view()
                .is_some_and(|pane| pane.read(cx).items().len() >= 4)
        })
    })
    .await;

    assert_eq!(
        spawn_count.load(Ordering::SeqCst),
        2,
        "sending while background warm-up is in flight must reuse the single starting harness"
    );

    let final_items = view.read_with(visual_cx, |v, cx| {
        v.workspace_view()
            .read(cx)
            .active_chat_view()
            .expect("active chat view")
            .read(cx)
            .items()
            .len()
    });

    assert!(
        final_items >= 4,
        "turn 2 must complete after background harness finishes starting, got {final_items}"
    );
}

#[gpui::test]
async fn submitting_prompt_shows_optimistic_bubble_before_background_trust_and_dispatch(
    cx: &mut TestAppContext,
) {
    init_test_app(cx);
    let data_dir = TempDir::new().expect("data dir");
    let project_dir = TempDir::new().expect("project dir");

    fs::write(
        project_dir.path().join(".mcp.json"),
        "{\"mcpServers\":{\"local\":{\"command\":\"node\"}}}\n",
    )
    .expect("write .mcp.json");

    let bridge =
        AppRuntime::open_in_memory_with_factory(data_dir.path(), Some(mock_streaming_factory()))
            .expect("open runtime");
    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);
    wait_for_runtime(&bridge, visual_cx).await;
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                project_dir.path().to_string_lossy().to_string(),
                Some("InstantSendRepo".to_string()),
                cx,
            )
            .expect("add workspace")
    });

    store.update(visual_cx, |store, cx| {
        store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Instant Bubble Check".to_string()),
                cx,
            )
            .expect("create chat");
    });

    visual_cx.run_until_parked();
    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Instant first message", window, cx);
        composer.submit_current(window, cx);
    });

    // Immediately after submit_current (before background trust scanning completes),
    // the optimistic user bubble and cleared draft must already be visible.
    let (user_texts, phase_after_submit, trust_modal_open_yet, remaining_draft) =
        view.read_with(visual_cx, |v, cx| {
            let ws_view = v.workspace_view().read(cx);

            let chat_view = ws_view.active_chat_view().expect("active chat view");

            let texts: Vec<String> = chat_view
                .read(cx)
                .rows()
                .iter()
                .filter_map(|row| match row.as_ref() {
                    PreparedRow::UserMessage(user) => Some(user.text.to_string()),
                    _ => None,
                })
                .collect();

            (
                texts,
                chat_view.read(cx).slots().phase,
                ws_view.has_pending_trust_modal(),
                ws_view.composer_view().read(cx).draft_text(cx),
            )
        });

    assert_eq!(user_texts, vec!["Instant first message".to_string()]);
    assert_eq!(phase_after_submit, ChatPhase::Starting);
    assert!(
        !trust_modal_open_yet,
        "workspace trust scan must run in the background without blocking prompt submit"
    );
    assert!(remaining_draft.is_empty());

    // Once background trust scanning finishes, the trust modal opens for .mcp.json.
    assert!(
        pump_until(visual_cx, |vcx| {
            vcx.debug_bounds("modal-card:workspace-trust-modal")
                .is_some()
        })
        .await,
        "WorkspaceTrust modal must open after background trust scanning completes"
    );

    click_debug_no_park(visual_cx, "trust-approve-btn");
    let mut turn_1_done = false;

    for _ in 0..120 {
        visual_cx.run_until_parked();

        turn_1_done = view.read_with(visual_cx, |v, cx| {
            v.workspace_view()
                .read(cx)
                .active_chat_view()
                .is_some_and(|chat| {
                    chat.read(cx).slots().phase == ChatPhase::Ready
                        && chat
                            .read(cx)
                            .rows()
                            .iter()
                            .any(|row| matches!(row.as_ref(), PreparedRow::TurnFooter(_)))
                })
        });

        if turn_1_done {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    assert!(turn_1_done, "first turn must finish and return to Ready");

    // Second send on the now-live chat must also show the optimistic bubble and enter Prompting
    // synchronously inside submit_current before the runtime task runs.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Instant live follow-up", window, cx);
        composer.submit_current(window, cx);
    });

    let (turn_2_users, turn_2_phase) = view.read_with(visual_cx, |v, cx| {
        let chat_view = v
            .workspace_view()
            .read(cx)
            .active_chat_view()
            .expect("active chat view");

        let texts: Vec<String> = chat_view
            .read(cx)
            .rows()
            .iter()
            .filter_map(|row| match row.as_ref() {
                PreparedRow::UserMessage(user) => Some(user.text.to_string()),
                _ => None,
            })
            .collect();

        (texts, chat_view.read(cx).slots().phase)
    });

    assert_eq!(
        turn_2_users,
        vec![
            "Instant first message".to_string(),
            "Instant live follow-up".to_string(),
        ]
    );
    assert_eq!(turn_2_phase, ChatPhase::Prompting);
}

#[gpui::test]
async fn external_sessions_import_preview_batch_tombstones_and_hot_reload_roundtrip(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let workspace_dir = TempDir::new().expect("workspace dir");
    let other_dir = TempDir::new().expect("other dir");
    let claude_root = TempDir::new().expect("claude root");
    let codex_root = TempDir::new().expect("codex root");

    let ws_cwd = workspace_dir.path().to_string_lossy().to_string();
    let other_cwd = other_dir.path().to_string_lossy().to_string();

    // Seed Claude session matching workspace + one from another folder.
    let claude_proj_dir = claude_root.path().join("projects").join("demo-ws");
    fs::create_dir_all(&claude_proj_dir).expect("create claude projects dir");
    let claude_file = claude_proj_dir.join("claude-ext-1.jsonl");

    let claude_lines = [
        serde_json::json!({
            "type": "user",
            "cwd": ws_cwd,
            "gitBranch": "main",
            "timestamp": "2026-04-10T10:00:00Z",
            "message": { "role": "user", "content": "Inspect the build script" }
        })
        .to_string(),
        serde_json::json!({
            "type": "assistant",
            "cwd": ws_cwd,
            "timestamp": "2026-04-10T10:00:05Z",
            "message": {
                "role": "assistant",
                "model": "claude-sonnet-4-6",
                "content": [
                    { "type": "thinking", "thinking": "Reading build config" },
                    { "type": "text", "text": "The build script looks healthy." }
                ]
            }
        })
        .to_string(),
    ];
    fs::write(&claude_file, format!("{}\n", claude_lines.join("\n"))).expect("write claude jsonl");
    let claude_other_file = claude_proj_dir.join("claude-other-1.jsonl");

    let claude_other_line = serde_json::json!({
        "type": "user",
        "cwd": other_cwd,
        "timestamp": "2026-04-09T09:00:00Z",
        "message": { "role": "user", "content": "Unrelated repository work" }
    })
    .to_string();

    fs::write(&claude_other_file, format!("{claude_other_line}\n"))
        .expect("write other claude jsonl");

    // Seed Codex session matching workspace.
    let codex_day_dir = codex_root
        .path()
        .join("sessions")
        .join("2026")
        .join("04")
        .join("11");
    fs::create_dir_all(&codex_day_dir).expect("create codex sessions dir");
    let codex_file = codex_day_dir.join("rollout-2026-04-11T12-00-00-codex-ext-1.jsonl");

    let codex_lines = [
        serde_json::json!({
            "type": "session_meta",
            "timestamp": "2026-04-11T12:00:00Z",
            "payload": {
                "id": "codex-ext-1",
                "cwd": ws_cwd,
                "git": { "branch": "feat/import" }
            }
        })
        .to_string(),
        serde_json::json!({
            "type": "response_item",
            "timestamp": "2026-04-11T12:00:02Z",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": "Summarize codex history" }]
            }
        })
        .to_string(),
        serde_json::json!({
            "type": "response_item",
            "timestamp": "2026-04-11T12:00:06Z",
            "payload": {
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": "Codex history is ready." }]
            }
        })
        .to_string(),
    ];
    fs::write(&codex_file, format!("{}\n", codex_lines.join("\n"))).expect("write codex jsonl");
    let bridge = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("open bridge");

    bridge.set_external_scan_roots_override(Some(ExternalScanRootsOverride {
        claude_dirs: Some(vec![claude_root.path().to_path_buf()]),
        codex_dirs: Some(vec![codex_root.path().to_path_buf()]),
        antigravity_dirs: Some(Vec::new()),
    }));

    init_test_app(cx);
    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);

    // Add workspace + an initial blank chat so composer `/import` is active.
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store
        .update(visual_cx, |s, cx| {
            s.add_workspace(ws_cwd.clone(), Some("Demo Repo".to_string()), cx)
        })
        .expect("add workspace");

    let default_provider =
        store.read_with(visual_cx, |s, _| s.default_provider().map(|p| p.id.clone()));

    let blank_chat = store
        .update(visual_cx, |s, cx| {
            s.create_chat(Some(ws.id.clone()), default_provider, None, cx)
        })
        .expect("create initial chat");

    visual_cx.run_until_parked();

    // 1. Trigger `/import` from composer -> Settings opens on External Sessions and scans disk.
    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("/import", window, cx);
        composer.submit_current(window, cx);
    });
    let mut scanned = false;

    for _ in 0..80 {
        visual_cx.run_until_parked();

        if visual_cx
            .debug_bounds("external-session-row:claude-ext-1")
            .is_some()
            && visual_cx
                .debug_bounds("external-session-row:codex-ext-1")
                .is_some()
        {
            scanned = true;
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    assert!(
        visual_cx
            .debug_bounds("settings-external-sessions-panel")
            .is_some(),
        "/import must open Settings directly to the External Sessions panel"
    );
    assert!(
        scanned,
        "workspace-scoped scan must list both claude-ext-1 and codex-ext-1"
    );
    assert!(
        visual_cx
            .debug_bounds("external-session-row:claude-other-1")
            .is_none(),
        "unrelated folder session must be hidden until All folders is toggled"
    );

    // 2. Toggle All folders -> unrelated session appears; toggle back off.
    click_debug_no_park(visual_cx, "external-sessions-all-folders-toggle");
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("external-session-row:claude-other-1")
            .is_some(),
        "toggling All folders must reveal sessions from other directories"
    );

    click_debug(visual_cx, "external-sessions-all-folders-toggle");

    assert!(
        visual_cx
            .debug_bounds("external-session-row:claude-other-1")
            .is_none()
    );

    // 3. Select Claude candidate, wait for preview, and run single lazy import.
    click_debug_no_park(visual_cx, "external-session-row:claude-ext-1");

    wait_until(visual_cx, 60, 10, |visual_cx| {
        visual_cx
            .debug_bounds("external-sessions-primary-action-btn")
            .is_some()
    })
    .await;

    click_debug_no_park(visual_cx, "external-sessions-primary-action-btn");
    let mut imported_claude_id: Option<ChatId> = None;

    for _ in 0..80 {
        visual_cx.run_until_parked();

        imported_claude_id = bridge
            .list_workspace_chat_history(&ws.id)
            .await
            .expect("list workspace history")
            .into_iter()
            .find(|c| c.title.contains("Inspect the build script"))
            .map(|c| {
                assert_eq!(
                    c.lifecycle,
                    ChatLifecycle::Closed,
                    "newly imported external session must be saved as Closed"
                );
                c.chat_id
            });

        if imported_claude_id.is_some() {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    let claude_chat_id =
        imported_claude_id.expect("claude-ext-1 must be imported into SQLite history");

    assert!(
        store.read_with(visual_cx, |s, _| {
            !s.chats().iter().any(|c| c.chat_id == claude_chat_id)
                && s.active_chat_id() == Some(&blank_chat.chat_id)
        }),
        "single import must not automatically open the imported session"
    );
    assert!(
        visual_cx
            .debug_bounds("settings-external-sessions-panel")
            .is_some(),
        "Settings External Sessions panel must remain open after importing"
    );

    // 4. Batch import remaining Codex session via Import All button.
    let mut batch_ready = false;

    for _ in 0..60 {
        visual_cx.run_until_parked();

        if visual_cx
            .debug_bounds("external-sessions-import-all-btn")
            .is_some()
        {
            batch_ready = true;
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    assert!(
        batch_ready,
        "Import All button must be visible for remaining codex session"
    );
    click_debug_no_park(visual_cx, "external-sessions-import-all-btn");
    let mut imported_codex_id: Option<ChatId> = None;

    for _ in 0..80 {
        visual_cx.run_until_parked();

        imported_codex_id = bridge
            .list_workspace_chat_history(&ws.id)
            .await
            .expect("list workspace history")
            .into_iter()
            .find(|c| c.title.contains("Summarize codex history"))
            .map(|c| {
                assert_eq!(
                    c.lifecycle,
                    ChatLifecycle::Closed,
                    "batch-imported external session must be saved as Closed"
                );
                c.chat_id
            });

        if imported_codex_id.is_some()
            && visual_cx
                .debug_bounds("external-sessions-import-all-btn")
                .is_none()
        {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    let codex_chat_id = imported_codex_id.expect("codex-ext-1 must be batch-imported");

    assert!(
        visual_cx
            .debug_bounds("external-sessions-import-all-btn")
            .is_none(),
        "Import All button must hide once all workspace sessions are imported"
    );
    assert!(
        store.read_with(visual_cx, |s, _| {
            !s.chats().iter().any(|c| c.chat_id == claude_chat_id)
                && !s.chats().iter().any(|c| c.chat_id == codex_chat_id)
                && s.active_chat_id() == Some(&blank_chat.chat_id)
        }),
        "batch import must not automatically open imported sessions"
    );

    // 5. Delete imported Codex chat -> tombstone excludes it from Import All until Clear Deleted is clicked.
    store
        .update(visual_cx, |s, cx| s.delete_chat(&codex_chat_id, cx))
        .expect("delete imported codex chat");
    click_debug_no_park(visual_cx, "external-sessions-refresh-btn");
    let mut tombstone_visible = false;

    for _ in 0..80 {
        visual_cx.run_until_parked();

        if visual_cx
            .debug_bounds("external-sessions-clear-deleted-btn")
            .is_some()
            && visual_cx
                .debug_bounds("external-sessions-import-all-btn")
                .is_none()
        {
            tombstone_visible = true;
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    assert!(
        tombstone_visible,
        "deleted imported session must be tombstoned (excluded from Import All) and show Clear Deleted button"
    );
    click_debug_no_park(visual_cx, "external-sessions-clear-deleted-btn");
    let mut codex_restored = false;

    for _ in 0..80 {
        visual_cx.run_until_parked();

        if visual_cx
            .debug_bounds("external-sessions-clear-deleted-btn")
            .is_none()
            && visual_cx
                .debug_bounds("external-sessions-import-all-btn")
                .is_some()
        {
            codex_restored = true;
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    assert!(
        codex_restored,
        "clearing deleted tombstones must hide Clear Deleted and re-enable Import All for codex-ext-1"
    );

    // 6. Close settings, manually reopen imported Claude chat from history, and verify hydrated transcript renders.
    view.update(visual_cx, |v, cx| {
        v.overlays().update(cx, |o, cx| o.dismiss_dialogs(cx));
    });

    store
        .update(visual_cx, |s, cx| {
            s.reopen_chat_from_history(&claude_chat_id, cx)
        })
        .await
        .expect("reopen imported claude chat from history");

    let claude_phase = store.read_with(visual_cx, |s, _| {
        s.chats()
            .iter()
            .find(|c| c.chat_id == claude_chat_id)
            .map(|c| c.phase)
    });

    assert_eq!(
        claude_phase,
        Some(ChatPhase::Idle),
        "reopening an imported session must stay idle without starting a live subprocess"
    );

    assert!(
        pump_until(visual_cx, |vcx| {
            view.read_with(vcx, |v, cx| {
                v.workspace_view()
                    .read(cx)
                    .active_chat_view()
                    .is_some_and(|pane| {
                        pane.read(cx).rows().iter().any(|row| {
                            matches!(
                                row.as_ref(),
                                PreparedRow::AssistantMarkdown(msg)
                                    if msg
                                        .preview_text
                                        .as_deref()
                                        .is_some_and(|text| text.contains("The build script looks healthy."))
                            )
                        })
                    })
            })
        })
        .await,
        "hydrated Claude assistant message must load into ChatView"
    );

    let initial_assistant_texts: Vec<String> = view.read_with(visual_cx, |v, cx| {
        v.workspace_view()
            .read(cx)
            .active_chat_view()
            .expect("active imported chat view")
            .read(cx)
            .rows()
            .iter()
            .filter_map(|row| match row.as_ref() {
                PreparedRow::AssistantMarkdown(msg) => {
                    msg.preview_text.as_ref().map(ToString::to_string)
                }
                _ => None,
            })
            .collect()
    });

    assert!(
        initial_assistant_texts
            .iter()
            .any(|text| text.contains("The build script looks healthy.")),
        "hydrated Claude assistant message must render in ChatView: {initial_assistant_texts:?}"
    );

    // 7. External Sync detection: append a new external turn on disk -> banner + sidebar amber dot.
    {
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(&claude_file)
            .expect("open claude jsonl for append");

        let appended_user = serde_json::json!({
            "type": "user",
            "cwd": ws_cwd,
            "timestamp": "2026-04-10T10:05:00Z",
            "message": { "role": "user", "content": "Run clippy too" }
        });

        let appended_assistant = serde_json::json!({
            "type": "assistant",
            "cwd": ws_cwd,
            "timestamp": "2026-04-10T10:05:05Z",
            "message": {
                "role": "assistant",
                "model": "claude-sonnet-4-6",
                "content": [{ "type": "text", "text": "Clippy passed with zero warnings." }]
            }
        });

        writeln!(file, "{appended_user}").expect("append user line");
        writeln!(file, "{appended_assistant}").expect("append assistant line");
    }

    let ws_view = view.read_with(visual_cx, |v, _| v.workspace_view().clone());

    // Default preference is off: triggering sync check runs zero detection and shows no banner.
    assert!(!store.read_with(visual_cx, |s, _| {
        s.preferences().monitor_external_session_changes
    }));
    ws_view.update(visual_cx, |ws, cx| {
        ws.trigger_external_sync_check_for_test(cx);
    });

    for _ in 0..20 {
        visual_cx.run_until_parked();
        visual_cx
            .background_executor
            .timer(Duration::from_millis(10))
            .await;
    }

    assert!(
        visual_cx.debug_bounds("external-sync-banner").is_none(),
        "external-sync-banner must stay hidden when monitoring toggle is off"
    );
    assert!(
        !store.read_with(visual_cx, |s, _| {
            s.chats()
                .iter()
                .find(|c| c.chat_id == claude_chat_id)
                .is_some_and(|c| c.has_external_update)
        }),
        "sidebar amber dot must stay off when monitoring toggle is off"
    );

    // Enabling the preference immediately runs external sync detection and surfaces the banner.
    store.update(visual_cx, |store, cx| {
        store.update_prefs(|p| p.monitor_external_session_changes = Some(true), cx);
    });
    let mut banner_appeared = false;

    for _ in 0..80 {
        visual_cx.run_until_parked();

        if visual_cx.debug_bounds("external-sync-banner").is_some() {
            banner_appeared = true;
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    assert!(
        banner_appeared,
        "external file modification must surface external-sync-banner"
    );

    let has_sidebar_dot = store.read_with(visual_cx, |s, _| {
        s.chats()
            .iter()
            .find(|c| c.chat_id == claude_chat_id)
            .is_some_and(|c| c.has_external_update)
    });

    assert!(
        has_sidebar_dot,
        "external file modification must set has_external_update for sidebar dot"
    );

    // Turning monitoring back off clears the banner and dot immediately; re-enabling restores them.
    store.update(visual_cx, |store, cx| {
        store.update_prefs(|p| p.monitor_external_session_changes = Some(false), cx);
    });
    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds("external-sync-banner").is_none(),
        "disabling monitoring must immediately hide active external-sync-banner"
    );
    assert!(
        !store.read_with(visual_cx, |s, _| {
            s.chats()
                .iter()
                .find(|c| c.chat_id == claude_chat_id)
                .is_some_and(|c| c.has_external_update)
        }),
        "disabling monitoring must immediately clear sidebar amber dot"
    );

    store.update(visual_cx, |store, cx| {
        store.update_prefs(|p| p.monitor_external_session_changes = Some(true), cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            vcx.debug_bounds("external-sync-banner").is_some()
        })
        .await,
        "re-enabling monitoring must re-detect unmodified pending external changes"
    );

    // 8. Dismiss hides banner & clears dot until another external write arrives.
    // Let earlier Settings import toasts expire so the top-right ToastViewport does not occlude
    // the banner's right-aligned Dismiss button.
    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(4_500));
    visual_cx.run_until_parked();
    click_debug_no_park(visual_cx, "external-sync-dismiss-btn");
    wait_until(visual_cx, 60, 10, |visual_cx| {
        visual_cx.debug_bounds("external-sync-banner").is_none()
    })
    .await;

    assert!(
        visual_cx.debug_bounds("external-sync-banner").is_none(),
        "dismissing external sync must hide the banner"
    );
    assert!(
        !store.read_with(visual_cx, |s, _| {
            s.chats()
                .iter()
                .find(|c| c.chat_id == claude_chat_id)
                .is_some_and(|c| c.has_external_update)
        }),
        "dismissing external sync must clear sidebar amber dot"
    );

    // 9. Another external write supersedes dismissed watermark -> Reload hot-reloads transcript!
    {
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(&claude_file)
            .expect("open claude jsonl for second append");

        let second_assistant = serde_json::json!({
            "type": "assistant",
            "cwd": ws_cwd,
            "timestamp": "2026-04-10T10:06:00Z",
            "message": {
                "role": "assistant",
                "model": "claude-sonnet-4-6",
                "content": [{ "type": "text", "text": "Final hot-reloaded external message." }]
            }
        });

        writeln!(file, "{second_assistant}").expect("append second assistant line");
    }

    ws_view.update(visual_cx, |ws, cx| {
        ws.trigger_external_sync_check_for_test(cx);
    });
    let mut banner_reappeared = false;

    for _ in 0..80 {
        visual_cx.run_until_parked();

        if visual_cx.debug_bounds("external-sync-banner").is_some() {
            banner_reappeared = true;
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    assert!(
        banner_reappeared,
        "newer external write must supersede dismissed watermark and show banner again"
    );
    click_debug_no_park(visual_cx, "external-sync-reload-btn");
    let mut reloaded_rendered = false;

    for _ in 0..80 {
        visual_cx.run_until_parked();

        let texts: Vec<String> = view.read_with(visual_cx, |v, cx| {
            v.workspace_view()
                .read(cx)
                .active_chat_view()
                .map(|chat_view| {
                    chat_view
                        .read(cx)
                        .rows()
                        .iter()
                        .filter_map(|row| match row.as_ref() {
                            PreparedRow::AssistantMarkdown(msg) => {
                                msg.preview_text.as_ref().map(ToString::to_string)
                            }
                            _ => None,
                        })
                        .collect()
                })
                .unwrap_or_default()
        });

        if texts
            .iter()
            .any(|text| text.contains("Final hot-reloaded external message."))
            && visual_cx.debug_bounds("external-sync-banner").is_none()
        {
            reloaded_rendered = true;
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    assert!(
        reloaded_rendered,
        "clicking Reload must re-hydrate the updated external transcript and clear the banner"
    );
}

#[gpui::test]
async fn subagent_end_to_end_live_stream_rebind_nesting_needs_you_stop_and_dormant_reload(
    cx: &mut TestAppContext,
) {
    init_test_app(cx);
    let data_dir = TempDir::new().expect("data dir");
    let project_dir = TempDir::new().expect("project dir");

    let state = Arc::new(ScriptedSubagentState {
        events_tx: Mutex::new(None),
        turn_release: Mutex::new(None),
        stopped_subagents: Mutex::new(Vec::new()),
    });
    let state_for_factory = Arc::clone(&state);

    let bridge = AppRuntime::open_in_memory_with_factory(
        data_dir.path(),
        Some(simple_client_factory(move |tx| {
            *state_for_factory.events_tx.lock() = Some(tx);
            ScriptedSubagentClient {
                state: Arc::clone(&state_for_factory),
            }
        })),
    )
    .expect("open runtime bridge");
    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);

    assert!(
        pump_until(visual_cx, |vcx| {
            view.read_with(vcx, |v, cx| v.state().read(cx).runtime_ready())
        })
        .await,
        "runtime must boot"
    );

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let (ws_id, chat_id) = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                project_dir.path().to_string_lossy().to_string(),
                Some("SubagentRepo".to_string()),
                cx,
            )
            .expect("add workspace");

        let chat = store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Subagent E2E".to_string()),
                cx,
            )
            .expect("create chat");

        (ws.id, chat.chat_id)
    });
    let _ = ws_id;
    visual_cx.run_until_parked();

    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Investigate auth across modules", window, cx);
        composer.submit_current(window, cx);
    });

    assert!(
        pump_until(visual_cx, |_| state.events_tx.lock().is_some()).await,
        "mock client must start and expose events channel"
    );
    let tx = state.events_tx.lock().as_ref().expect("events tx").clone();

    // 1. Spawn a provisional subagent and verify standalone card renders; ActiveSubagentsBar
    // stays hidden while the inline card is still visible in the viewport.
    let mut provisional_delta = SubagentDelta::new(SubagentId::from("provisional:t1"));
    provisional_delta.label = Some("Auth Explorer".to_string());
    provisional_delta.agent_type = Some("Explore".to_string());
    provisional_delta.model = Some("claude-sonnet".to_string());
    provisional_delta.status = Some(SubagentStatus::Running);
    provisional_delta.started_at_ms = Some(now_ms().saturating_sub(2_000));
    provisional_delta.current_operation = FieldPatch::Set(SubagentOperation {
        tool_name: "Read".to_string(),
        summary: Some("src/auth.rs".to_string()),
    });
    provisional_delta.can_stop = Some(true);
    provisional_delta.has_transcript = Some(true);

    tx.send(ClientEvent::SubagentUpserted(provisional_delta))
        .expect("send provisional subagent");

    assert!(
        pump_until(visual_cx, |vcx| {
            vcx.debug_bounds("subagent-card:provisional:t1").is_some()
        })
        .await,
        "standalone subagent card must render while running"
    );

    assert!(
        visual_cx.debug_bounds("active-subagents-bar").is_none(),
        "ActiveSubagentsBar must stay undocked while the inline subagent card is visible"
    );

    // 2. Click inline card header to toggle inline preview without opening SubagentSheet.
    click_debug(visual_cx, "subagent-card-header:provisional:t1");
    assert!(
        visual_cx.debug_bounds("subagent-sheet-drawer").is_none(),
        "clicking card header must toggle inline preview, not open sheet"
    );

    // 3. Click open-details button to open SubagentSheet and stream live child deltas.
    click_debug_no_park(visual_cx, "subagent-card-open:provisional:t1");

    assert!(
        pump_until(visual_cx, |vcx| {
            vcx.debug_bounds("subagent-sheet-drawer").is_some()
        })
        .await,
        "clicking open button must open SubagentSheet"
    );

    tx.send(ClientEvent::SubagentTranscript {
        subagent_id: SubagentId::from("provisional:t1"),
        parent_subagent_id: None,
        event: TranscriptEvent::AssistantTextDelta("Investigating auth module".to_string()),
    })
    .expect("send child delta");

    assert!(
        pump_until(visual_cx, |vcx| {
            view.read_with(vcx, |v, cx| {
                v.workspace_view()
                    .read(cx)
                    .subagent_sheet()
                    .is_some_and(|sheet| {
                        sheet
                            .read(cx)
                            .chat_view()
                            .read(cx)
                            .rows()
                            .iter()
                            .any(|row| match row.as_ref() {
                                PreparedRow::AssistantMarkdown(msg) => msg
                                    .preview_text
                                    .as_deref()
                                    .is_some_and(|text| text.contains("Investigating auth module")),
                                _ => false,
                            })
                    })
            })
        })
        .await,
        "SubagentSheet must stream live assistant deltas"
    );

    // 4. Rebind provisional:t1 -> agent-canon-1 while sheet is open and continue streaming.
    tx.send(ClientEvent::SubagentRebound {
        from_subagent_id: SubagentId::from("provisional:t1"),
        to_subagent_id: SubagentId::from("agent-canon-1"),
    })
    .expect("send rebind");

    tx.send(ClientEvent::SubagentTranscript {
        subagent_id: SubagentId::from("agent-canon-1"),
        parent_subagent_id: None,
        event: TranscriptEvent::AssistantTextDelta(" and checking tokens.".to_string()),
    })
    .expect("send post-rebind delta");

    assert!(
        pump_until(visual_cx, |vcx| {
            view.read_with(vcx, |v, cx| {
                v.workspace_view()
                    .read(cx)
                    .subagent_sheet()
                    .is_some_and(|sheet| {
                        let s = sheet.read(cx);

                        s.active_subagent_id().as_str() == "agent-canon-1"
                            && s.chat_view()
                                .read(cx)
                                .rows()
                                .iter()
                                .any(|row| match row.as_ref() {
                                    PreparedRow::AssistantMarkdown(msg) => {
                                        msg.preview_text.as_deref().is_some_and(|text| {
                                            text.contains(
                                                "Investigating auth module and checking tokens.",
                                            )
                                        })
                                    }
                                    _ => false,
                                })
                    })
            })
        })
        .await,
        "open SubagentSheet must migrate cleanly across provisional->canonical rebind"
    );

    // 5. Spawn nested grandchild subagent, drill down from inside sheet, then return via breadcrumb.
    let mut grand_delta = SubagentDelta::new(SubagentId::from("grand-1"));
    grand_delta.parent_subagent_id = Some(SubagentId::from("agent-canon-1"));
    grand_delta.label = Some("Token Verifier".to_string());
    grand_delta.status = Some(SubagentStatus::Running);
    grand_delta.can_stop = Some(true);
    grand_delta.has_transcript = Some(true);
    tx.send(ClientEvent::SubagentUpserted(grand_delta))
        .expect("send grandchild subagent");

    tx.send(ClientEvent::SubagentTranscript {
        subagent_id: SubagentId::from("grand-1"),
        parent_subagent_id: Some(SubagentId::from("agent-canon-1")),
        event: TranscriptEvent::AssistantTextDelta("Verified JWT signatures.".to_string()),
    })
    .expect("send grandchild text");

    assert!(
        pump_until(visual_cx, |vcx| {
            vcx.debug_bounds("subagent-card-open:grand-1").is_some()
        })
        .await,
        "nested grandchild card must appear inside parent SubagentSheet"
    );

    click_debug_no_park(visual_cx, "subagent-card-open:grand-1");

    assert!(
        pump_until(visual_cx, |vcx| {
            vcx.debug_bounds("subagent-sheet-parent:agent-canon-1")
                .is_some()
                && view.read_with(vcx, |v, cx| {
                    v.workspace_view()
                        .read(cx)
                        .subagent_sheet()
                        .is_some_and(|sheet| {
                            sheet.read(cx).active_subagent_id().as_str() == "grand-1"
                        })
                })
        })
        .await,
        "drilling into grandchild must switch sheet and show parent breadcrumb"
    );

    click_debug_no_park(visual_cx, "subagent-sheet-parent:agent-canon-1");

    assert!(
        pump_until(visual_cx, |vcx| {
            view.read_with(vcx, |v, cx| {
                v.workspace_view()
                    .read(cx)
                    .subagent_sheet()
                    .is_some_and(|sheet| {
                        sheet.read(cx).active_subagent_id().as_str() == "agent-canon-1"
                    })
            })
        })
        .await,
        "clicking parent breadcrumb must navigate back to parent subagent"
    );

    // 6. Emit a permission prompt from grand-1 while viewing agent-canon-1 -> needsYou banner jumps!
    let (perm_tx, _perm_rx) = oneshot::channel();

    tx.send(ClientEvent::PermissionRequested {
        prompt: PermissionPrompt {
            permission_request_id: "perm-grand-1".to_string(),
            tool_call_id: ToolCallId::from("tc-grand-1"),
            title: "Run cargo test".to_string(),
            tool_type: ToolCallType::Execute,
            raw_input_preview: Some("cargo test".to_string()),
            is_question: false,
            subagent_id: Some(SubagentId::from("grand-1")),
            subagent_label: Some("Token Verifier".to_string()),
            options: vec![PermissionOption {
                option_id: "allow".to_string(),
                name: "Allow".to_string(),
                option_type: PermissionOptionType::AllowOnce,
                warning: None,
            }],
            mcp_target: None,
        },
        responder: perm_tx,
    })
    .expect("send subagent permission");

    assert!(
        pump_until(visual_cx, |vcx| {
            vcx.debug_bounds("subagent-sheet-needs-you-banner")
                .is_some()
        })
        .await,
        "needsYou banner must appear when another subagent awaits approval"
    );

    click_debug_no_park(visual_cx, "subagent-sheet-needs-you-jump");

    assert!(
        pump_until(visual_cx, |vcx| {
            vcx.debug_bounds("subagent-sheet-prompts-slot").is_some()
                && vcx
                    .debug_bounds("subagent-sheet-needs-you-banner")
                    .is_none()
                && view.read_with(vcx, |v, cx| {
                    v.workspace_view()
                        .read(cx)
                        .subagent_sheet()
                        .is_some_and(|sheet| {
                            sheet.read(cx).active_subagent_id().as_str() == "grand-1"
                        })
                })
        })
        .await,
        "clicking Jump must switch to grand-1 and render its scoped approval card"
    );

    // 7. Close sheet -> composer renders clickable subagent pill -> click pill reopens grand-1!
    click_debug_no_park(visual_cx, "subagent-sheet-close-btn");

    assert!(
        pump_until(visual_cx, |vcx| {
            vcx.debug_bounds("subagent-sheet-drawer").is_none()
                && vcx.debug_bounds("prompt-subagent-pill:grand-1").is_some()
        })
        .await,
        "closing sheet must show clickable subagent pill in main composer"
    );

    click_debug_no_park(visual_cx, "prompt-subagent-pill:grand-1");

    assert!(
        pump_until(visual_cx, |vcx| {
            vcx.debug_bounds("subagent-sheet-drawer").is_some()
                && view.read_with(vcx, |v, cx| {
                    v.workspace_view()
                        .read(cx)
                        .subagent_sheet()
                        .is_some_and(|sheet| {
                            sheet.read(cx).active_subagent_id().as_str() == "grand-1"
                        })
                })
        })
        .await,
        "clicking permission subagent pill must open SubagentSheet for that subagent"
    );

    // 8. Click Stop inside SubagentSheet and verify driver receives stop_subagent("grand-1").
    click_debug_no_park(visual_cx, "subagent-sheet-stop-btn");

    assert!(
        pump_until(visual_cx, |_| {
            state
                .stopped_subagents
                .lock()
                .iter()
                .any(|id| id.as_str() == "grand-1")
        })
        .await,
        "clicking Stop must invoke AgentClient::stop_subagent"
    );

    // 8b. Stream tall main-chat output so the active subagent card scrolls out of view above
    // the viewport; ActiveSubagentsBar must dock above the composer, then dismiss on settle.
    click_debug_no_park(visual_cx, "subagent-sheet-close-btn");
    let tall_body: String = (0..60)
        .map(|i| format!("Long streaming status update paragraph #{i}\n\n"))
        .collect();
    tx.send(ClientEvent::AssistantTextDelta { delta: tall_body })
        .expect("send tall assistant text");

    assert!(
        pump_until(visual_cx, |vcx| {
            vcx.debug_bounds("active-subagents-bar").is_some()
        })
        .await,
        "ActiveSubagentsBar must dock above the composer once the inline card scrolls out of view"
    );

    // Settle both subagents and release the turn; ActiveSubagentsBar must disappear.
    let mut done_grand = SubagentDelta::new(SubagentId::from("grand-1"));
    done_grand.status = Some(SubagentStatus::Stopped);
    let mut done_parent = SubagentDelta::new(SubagentId::from("agent-canon-1"));
    done_parent.status = Some(SubagentStatus::Completed);
    done_parent.last_message = Some("Auth review complete.".to_string());
    tx.send(ClientEvent::SubagentUpserted(done_grand))
        .expect("settle grand");
    tx.send(ClientEvent::SubagentUpserted(done_parent))
        .expect("settle parent");

    if let Some(release) = state.turn_release.lock().take() {
        let _ = release.send(());
    }

    assert!(
        pump_until(visual_cx, |vcx| {
            vcx.debug_bounds("active-subagents-bar").is_none()
        })
        .await,
        "ActiveSubagentsBar must dismiss once all subagents settle"
    );

    // 9. Verify dormant SQLite reload returns persisted transcript items.
    let (dormant_tx, dormant_rx) = std_mpsc::channel();

    visual_cx.update(|_window, cx| {
        bridge.open_subagent(
            chat_id.clone(),
            SubagentId::from("agent-canon-1"),
            Some(50),
            cx,
            move |opened, _cx| {
                let has_text = opened.is_some_and(|entry| {
                    entry
                        .prepared_view
                        .snapshot()
                        .items
                        .iter()
                        .any(|item| match item {
                            TranscriptItem::AssistantMessage(msg) => msg
                                .text
                                .contains("Investigating auth module and checking tokens."),
                            _ => false,
                        })
                });
                let _ = dormant_tx.send(has_text);
            },
        );
    });

    assert!(
        pump_until(visual_cx, |_| dormant_rx.try_recv().ok() == Some(true)).await,
        "reopening settled subagent must return persisted transcript items"
    );
}

#[gpui::test]
async fn antigravity_startup_and_resume_preserve_provider_defaults_and_saved_options(
    cx: &mut TestAppContext,
) {
    use nmd_storage::provider::{
        ModelThoughtLevelSpec, ModelThoughtLevelsPolicy, ProviderModelSettings,
    };

    struct AntigravityDefaultsClient {
        events_tx: mpsc::UnboundedSender<ClientEvent>,
        call_log: Arc<Mutex<Vec<String>>>,
        options: Arc<Mutex<Vec<ChatConfigOption>>>,
    }

    impl TestAgentClient for AntigravityDefaultsClient {
        fn initialize(&self) -> BoxFuture<'_, Result<InitializeOutcome, ChatError>> {
            Box::pin(async {
                Ok(InitializeOutcome {
                    agent_name: Some("MockAntigravity".to_string()),
                    agent_version: Some("1.5.25".to_string()),
                    capabilities: ClientCapabilities {
                        supports_images: true,
                        supports_load: true,
                        supports_resume: true,
                        supports_fork: true,
                        supports_list: true,
                        supports_additional_dirs: true,
                        ..ClientCapabilities::default()
                    },
                })
            })
        }

        fn start_chat(
            &self,
            _cwd: String,
            _additional_dirs: Vec<String>,
            _mcp_servers: Vec<McpServerConfig>,
        ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
            let initial_options = self.options.lock().clone();

            Box::pin(async move {
                Ok(ChatSessionStart {
                    external_chat_id: ExternalChatId::from("agy-fresh-1"),
                    config_options: initial_options,
                    commands: Vec::new(),
                })
            })
        }

        fn load_chat(
            &self,
            external_chat_id: ExternalChatId,
            _cwd: String,
            _additional_dirs: Vec<String>,
            _mcp_servers: Vec<McpServerConfig>,
        ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
            let initial_options = self.options.lock().clone();

            Box::pin(async move {
                Ok(ChatSessionStart {
                    external_chat_id,
                    config_options: initial_options,
                    commands: Vec::new(),
                })
            })
        }

        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
            let call_log = Arc::clone(&self.call_log);
            let tx = self.events_tx.clone();

            Box::pin(async move {
                call_log
                    .lock()
                    .push(format!("send_prompt:{}", submission.text));
                let _ = tx.send(ClientEvent::AssistantTextDelta {
                    delta: "ok".to_string(),
                });

                Ok(PromptOutcome {
                    stop_reason: PromptStopReason::EndTurn,
                    usage: None,
                })
            })
        }

        fn set_mode(
            &self,
            _external_chat_id: ExternalChatId,
            mode_id: String,
        ) -> BoxFuture<'_, Result<(), ChatError>> {
            let call_log = Arc::clone(&self.call_log);
            let options = Arc::clone(&self.options);
            let tx = self.events_tx.clone();

            Box::pin(async move {
                call_log.lock().push(format!("set_mode:{mode_id}"));

                let snapshot = {
                    let mut guard = options.lock();

                    for opt in guard.iter_mut() {
                        if opt.id == "mode" {
                            opt.current_value = mode_id.clone();
                        }
                    }

                    guard.clone()
                };

                let _ = tx.send(ClientEvent::ModeChanged { mode_id });
                let _ = tx.send(ClientEvent::ConfigOptionsUpdated(snapshot));

                Ok(())
            })
        }

        fn set_config_option(
            &self,
            _external_chat_id: ExternalChatId,
            config_id: String,
            value: String,
        ) -> BoxFuture<'_, Result<Vec<ChatConfigOption>, ChatError>> {
            let call_log = Arc::clone(&self.call_log);
            let options = Arc::clone(&self.options);
            let tx = self.events_tx.clone();

            Box::pin(async move {
                call_log
                    .lock()
                    .push(format!("set_config:{config_id}={value}"));

                let snapshot = {
                    let mut guard = options.lock();

                    for opt in guard.iter_mut() {
                        if opt.id == config_id {
                            opt.current_value = value.clone();
                        }
                    }

                    guard.clone()
                };

                let _ = tx.send(ClientEvent::ConfigOptionsUpdated(snapshot.clone()));

                Ok(snapshot)
            })
        }
    }

    let temp_dir = TempDir::new().expect("temp dir");
    let workspace_dir = temp_dir.path().join("agy-defaults-repo");
    fs::create_dir_all(&workspace_dir).expect("create workspace dir");
    let call_log = Arc::new(Mutex::new(Vec::new()));

    let harness_defaults = vec![
        ChatConfigOption::select(
            "model",
            "Model",
            "gemini-4-neon",
            vec![
                ConfigSelectOption::new("gemini-4-neon", "Gemini 4 Neon"),
                ConfigSelectOption::new("claude-opus-5-5", "Claude Opus 5.5"),
            ],
        ),
        ChatConfigOption::select(
            "thought_level",
            "Thinking Level",
            "high",
            vec![
                ConfigSelectOption::new("low", "Low"),
                ConfigSelectOption::new("high", "High"),
                ConfigSelectOption::new("xhigh", "Extra"),
            ],
        ),
        ChatConfigOption::select(
            "mode",
            "Mode",
            "default",
            vec![
                ConfigSelectOption::new("default", "Default"),
                ConfigSelectOption::new("accept-edits", "Accept edits"),
                ConfigSelectOption::new("auto", "Auto"),
                ConfigSelectOption::new("plan", "Plan"),
            ],
        ),
    ];

    let call_log_for_factory = Arc::clone(&call_log);

    let factory = simple_client_factory(move |events_tx| AntigravityDefaultsClient {
        events_tx,
        call_log: Arc::clone(&call_log_for_factory),
        options: Arc::new(Mutex::new(harness_defaults.clone())),
    });
    let bridge = AppRuntime::open_in_memory_with_factory(temp_dir.path(), Some(factory))
        .expect("open bridge");
    init_test_app(cx);
    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);
    wait_for_runtime(&bridge, visual_cx).await;

    let (store, composer) = view.read_with(visual_cx, |main_view, cx| {
        (
            main_view.state().clone(),
            main_view.workspace_view().read(cx).composer_view().clone(),
        )
    });

    // Configure Antigravity with default_mode = None (UI Auto) and per-model Extra thought level.
    let (save_antigravity_task, ws_id) = store.update(visual_cx, |s, cx| {
        let mut antigravity = s
            .provider_by_id(&ProviderId::from("antigravity"))
            .cloned()
            .expect("builtin antigravity");
        let mut specs = BTreeMap::new();

        specs.insert(
            "gemini-4-neon".to_string(),
            ModelThoughtLevelSpec {
                supported: ModelThoughtLevelsPolicy::Inherit,
                default_level: Some("xhigh".to_string()),
            },
        );

        antigravity.models = Some(ProviderModelSettings {
            default_mode: None,
            model_thought_specs: specs,
            ..ProviderModelSettings::default()
        });

        let save_task = s.save_provider(antigravity, cx);

        s.set_provider_discovered_models(
            ProviderId::from("antigravity"),
            vec![DiscoveredProviderModel {
                slug: "gemini-4-neon".to_string(),
                name: "Gemini 4 Neon".to_string(),
                description: None,
                is_default: Some(true),
                options: Some(vec![ModelOptionDescriptor::Select {
                    id: "thought_level".to_string(),
                    label: "Thinking Level".to_string(),
                    description: None,
                    choices: vec![
                        ModelOptionChoice {
                            value: "low".to_string(),
                            label: "Low".to_string(),
                            description: None,
                            is_default: Some(false),
                        },
                        ModelOptionChoice {
                            value: "high".to_string(),
                            label: "High".to_string(),
                            description: None,
                            is_default: Some(true),
                        },
                        ModelOptionChoice {
                            value: "xhigh".to_string(),
                            label: "Extra".to_string(),
                            description: None,
                            is_default: Some(false),
                        },
                    ],
                }]),
            }],
            cx,
        );

        let ws_id = s
            .add_workspace(workspace_dir.to_string_lossy().into_owned(), None, cx)
            .expect("add workspace")
            .id;

        (save_task, ws_id)
    });
    save_antigravity_task.await.expect("save antigravity");

    // 1. Fresh Antigravity tab must show Auto + Extra before start and preserve them after start.
    let fresh_chat_id = store
        .update(visual_cx, |s, cx| {
            s.create_chat(
                Some(ws_id.clone()),
                Some(ProviderId::from("antigravity")),
                None,
                cx,
            )
            .expect("create fresh antigravity chat")
        })
        .chat_id;

    visual_cx.run_until_parked();

    let option_value = |vcx: &mut VisualTestContext, id: &str| -> Option<String> {
        composer.read_with(vcx, |c, _| {
            c.session_config_options()
                .iter()
                .find(|opt| opt.id == id)
                .map(|opt| opt.current_value.clone())
        })
    };
    assert_eq!(option_value(visual_cx, "mode").as_deref(), Some("auto"));
    assert_eq!(
        option_value(visual_cx, "thought_level").as_deref(),
        Some("xhigh")
    );

    composer.update(visual_cx, |_c, cx| {
        cx.emit(ComposerEvent::SubmitPrompt {
            text: "first".to_string(),
            attachments: Vec::new(),
            references: Vec::new(),
            steer: false,
        });
    });

    assert!(
        pump_until(visual_cx, |_| {
            call_log
                .lock()
                .iter()
                .any(|entry| entry == "send_prompt:first")
        })
        .await,
        "fresh Antigravity prompt must complete"
    );

    assert_eq!(
        *call_log.lock(),
        vec![
            "set_mode:auto".to_string(),
            "set_config:thought_level=xhigh".to_string(),
            "send_prompt:first".to_string(),
        ],
        "fresh Antigravity start must push Auto mode and Extra thought level before prompt"
    );

    assert!(
        pump_until(visual_cx, |vcx| {
            option_value(vcx, "mode").as_deref() == Some("auto")
                && option_value(vcx, "thought_level").as_deref() == Some("xhigh")
        })
        .await,
        "live composer must remain on Auto and Extra after fresh start"
    );

    // 2. Hibernating and resuming an existing Antigravity chat (non-local external_chat_id)
    //    must restore saved selections instead of resetting to harness defaults (default/high).
    composer.update(visual_cx, |_c, cx| {
        cx.emit(ComposerEvent::SetMode("accept-edits".to_string()));
        cx.emit(ComposerEvent::SetConfigOption {
            config_id: "thought_level".to_string(),
            value: "low".to_string(),
        });
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            option_value(vcx, "mode").as_deref() == Some("accept-edits")
                && option_value(vcx, "thought_level").as_deref() == Some("low")
        })
        .await,
        "manual live option switches must apply before hibernation"
    );

    call_log.lock().clear();
    store.update(visual_cx, |s, cx| {
        s.hibernate_chat(&fresh_chat_id, cx);
    });
    assert!(
        pump_until(visual_cx, |_| !bridge.is_chat_live(&fresh_chat_id)).await,
        "hibernated chat must detach live client"
    );
    store.update(visual_cx, |s, cx| {
        s.resume_chat(&fresh_chat_id, cx);
    });

    assert!(
        pump_until(visual_cx, |_| {
            call_log.lock().len() >= 2
                && call_log.lock().iter().any(|e| e == "set_mode:accept-edits")
                && call_log
                    .lock()
                    .iter()
                    .any(|e| e == "set_config:thought_level=low")
        })
        .await,
        "resumed Antigravity warm-up must reconcile saved accept-edits + low onto harness"
    );

    assert!(
        pump_until(visual_cx, |vcx| {
            option_value(vcx, "mode").as_deref() == Some("accept-edits")
                && option_value(vcx, "thought_level").as_deref() == Some("low")
        })
        .await,
        "composer must stay on saved accept-edits + low after resume warm-up"
    );
}

#[gpui::test]
async fn antigravity_live_resume_and_working_turn_do_not_trigger_false_external_sync_banner(
    cx: &mut TestAppContext,
) {
    use nmd_chat::external_sessions::{
        LOCAL_WRITE_SUPPRESSION_MS, inspect_chat_external_sync, read_file_watermark,
    };
    use nmd_protocol::chat::ExternalImportMeta;
    use nmd_protocol::workspace::{ExternalChatSource, ExternalChatSyncState};
    use nmd_storage::records::ChatRecordPatch;

    init_test_app(cx);

    struct ResumeWriteAntigravityClient {
        events_tx: mpsc::UnboundedSender<ClientEvent>,
        log_path: PathBuf,
        resume_writes: Arc<AtomicUsize>,
        turn_release: Arc<Mutex<Option<oneshot::Sender<()>>>>,
    }

    impl TestAgentClient for ResumeWriteAntigravityClient {
        fn start_chat(
            &self,
            _cwd: String,
            _additional_dirs: Vec<String>,
            _mcp_servers: Vec<McpServerConfig>,
        ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
            Box::pin(async {
                Ok(ChatSessionStart {
                    external_chat_id: ExternalChatId::from("ag-live-sync-1"),
                    config_options: Vec::new(),
                    commands: Vec::new(),
                })
            })
        }

        fn load_chat(
            &self,
            external_chat_id: ExternalChatId,
            _cwd: String,
            _additional_dirs: Vec<String>,
            _mcp_servers: Vec<McpServerConfig>,
        ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
            let log_path = self.log_path.clone();
            let resume_writes = Arc::clone(&self.resume_writes);

            Box::pin(async move {
                let count = resume_writes.fetch_add(1, Ordering::SeqCst) + 1;
                let pad = "r".repeat(2048);
                let mut file = fs::OpenOptions::new()
                    .append(true)
                    .open(&log_path)
                    .expect("open ag transcript during resume");

                writeln!(
                    file,
                    "{{\"step_index\":{},\"source\":\"SYSTEM\",\"type\":\"SYSTEM_MESSAGE\",\"content\":\"resume-{count}-{pad}\"}}",
                    10 + count
                )
                .expect("append resume notice");

                Ok(ChatSessionStart {
                    external_chat_id,
                    config_options: Vec::new(),
                    commands: Vec::new(),
                })
            })
        }

        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            _submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
            let log_path = self.log_path.clone();
            let tx = self.events_tx.clone();
            let turn_release = Arc::clone(&self.turn_release);

            Box::pin(async move {
                let (release_tx, release_rx) = oneshot::channel();
                *turn_release.lock() = Some(release_tx);
                let pad = "w".repeat(2200);
                let mut file = fs::OpenOptions::new()
                    .append(true)
                    .open(&log_path)
                    .expect("open ag transcript during working turn");

                writeln!(
                    file,
                    "{{\"step_index\":50,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"content\":\"working-{pad}\"}}"
                )
                .expect("append working turn output");

                let _ = tx.send(ClientEvent::AssistantTextDelta {
                    delta: "Working on task...".to_string(),
                });
                let _ = release_rx.await;

                Ok(PromptOutcome {
                    stop_reason: PromptStopReason::EndTurn,
                    usage: None,
                })
            })
        }
    }

    let data_dir = TempDir::new().expect("data dir");
    let workspace_dir = data_dir.path().join("ag-sync-repo");

    let logs_dir = data_dir
        .path()
        .join("brain")
        .join("ag-live-sync-1")
        .join(".system_generated")
        .join("logs");

    fs::create_dir_all(&workspace_dir).expect("workspace dir");
    fs::create_dir_all(&logs_dir).expect("logs dir");
    let log_path = logs_dir.join("transcript_full.jsonl");

    fs::write(
        &log_path,
        "{\"step_index\":0,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"created_at\":\"2026-12-08T10:00:00Z\",\"content\":\"<USER_REQUEST>\\nHello\\n</USER_REQUEST>\"}\n",
    )
    .expect("seed ag transcript");

    let initial_watermark = read_file_watermark(&log_path).expect("initial watermark");
    let resume_writes = Arc::new(AtomicUsize::new(0));
    let turn_release: Arc<Mutex<Option<oneshot::Sender<()>>>> = Arc::new(Mutex::new(None));
    let log_path_for_factory = log_path.clone();
    let resume_writes_for_factory = Arc::clone(&resume_writes);
    let turn_release_for_factory = Arc::clone(&turn_release);

    let bridge = AppRuntime::open_in_memory_with_factory(
        data_dir.path(),
        Some(simple_client_factory(move |events_tx| {
            ResumeWriteAntigravityClient {
                events_tx,
                log_path: log_path_for_factory.clone(),
                resume_writes: Arc::clone(&resume_writes_for_factory),
                turn_release: Arc::clone(&turn_release_for_factory),
            }
        })),
    )
    .expect("open runtime bridge");
    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);

    assert!(
        pump_until(visual_cx, |vcx| {
            view.read_with(vcx, |v, cx| v.state().read(cx).runtime_ready())
        })
        .await,
        "runtime must boot"
    );

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ag_provider_id = store
        .read_with(visual_cx, |s, _| {
            s.providers()
                .iter()
                .find(|p| p.ty() == ProviderType::Antigravity)
                .map(|p| p.id.clone())
        })
        .expect("builtin antigravity provider");

    let ws = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                workspace_dir.to_string_lossy().to_string(),
                Some("AG Sync Repo".to_string()),
                cx,
            )
            .expect("add workspace")
    });

    let imported_chat = store.update(visual_cx, |store, cx| {
        store
            .create_chat(
                Some(ws.id.clone()),
                Some(ag_provider_id.clone()),
                Some("Imported Antigravity".to_string()),
                cx,
            )
            .expect("create chat")
    });
    let chat_id = imported_chat.chat_id.clone();
    store.update(visual_cx, |store, _| {
        store.ensure_chat_persisted(&chat_id);
    });

    // Seed the chat record as an up-to-date imported Antigravity session.
    {
        let db = bridge.db_for_test();
        let seed_chat_id = chat_id.clone();
        let ws_path_seed = workspace_dir.to_string_lossy().to_string();
        let log_path_seed = log_path.to_string_lossy().to_string();

        db.write(move |db| {
            let mut record = db.read().get_chat(&seed_chat_id)?.expect("chat record");
            record.external_chat_id = ExternalChatId::from("ag-live-sync-1");

            record.backend_meta.external_import = Some(ExternalImportMeta {
                source: ExternalChatSource::Antigravity,
                imported_at_ms: now_ms(),
                source_cwd: Some(ws_path_seed),
                file_path: Some(log_path_seed),
                synced_mtime_ms: Some(initial_watermark.mtime_ms),
                synced_size_bytes: Some(initial_watermark.size_bytes),
                dismissed_mtime_ms: None,
                dismissed_size_bytes: None,
                last_local_write_at_ms: None,
            });

            db.upsert_chat(&record)
        })
        .await
        .unwrap();
    }

    // 0. With default monitoring off, resuming performs zero watermark disk sync or banner checks.
    assert!(!store.read_with(visual_cx, |s, _| {
        s.preferences().monitor_external_session_changes
    }));

    store.update(visual_cx, |store, cx| {
        store.hibernate_chat(&chat_id, cx);
    });
    assert!(
        pump_until(visual_cx, |_| !bridge.is_chat_live(&chat_id)).await,
        "chat must hibernate before off-mode resume"
    );
    store.update(visual_cx, |store, cx| {
        store.resume_chat(&chat_id, cx);
    });

    assert!(
        pump_until(visual_cx, |_| {
            resume_writes.load(Ordering::SeqCst) >= 1 && bridge.is_chat_live(&chat_id)
        })
        .await,
        "off-mode resume must attach live client"
    );

    let read_id = chat_id.clone();

    let off_mode_record = bridge
        .db_for_test()
        .read(move |db| db.get_chat(&read_id))
        .await
        .unwrap()
        .unwrap();

    assert_eq!(
        off_mode_record
            .backend_meta
            .external_import
            .as_ref()
            .and_then(|meta| meta.synced_size_bytes),
        Some(initial_watermark.size_bytes),
        "with monitoring off, resume must not spend I/O refreshing synced watermark"
    );

    // Enabling monitoring live baselines the active chat without a false banner.
    store.update(visual_cx, |store, cx| {
        store.update_prefs(|p| p.monitor_external_session_changes = Some(true), cx);
    });

    for _ in 0..20 {
        visual_cx.run_until_parked();
        visual_cx
            .background_executor
            .timer(Duration::from_millis(10))
            .await;
    }

    assert!(
        visual_cx.debug_bounds("external-sync-banner").is_none(),
        "enabling monitoring on an already live chat must baseline it without false banner"
    );

    // 1. Resume/warm up the imported Antigravity chat with monitoring enabled: resume_chat appends
    //    +2 KB to disk. Switching windows back must NOT trigger the external changes banner, and
    //    the synced watermark in SQLite must match disk even well past the suppression window.
    let resumes_before_monitored = resume_writes.load(Ordering::SeqCst);
    store.update(visual_cx, |store, cx| {
        store.hibernate_chat(&chat_id, cx);
    });
    assert!(
        pump_until(visual_cx, |_| !bridge.is_chat_live(&chat_id)).await,
        "chat must hibernate before resume"
    );
    store.update(visual_cx, |store, cx| {
        store.resume_chat(&chat_id, cx);
    });

    assert!(
        pump_until(visual_cx, |_| {
            resume_writes.load(Ordering::SeqCst) > resumes_before_monitored
                && bridge.is_chat_live(&chat_id)
        })
        .await,
        "resuming imported Antigravity chat must run resume_chat and attach live client"
    );

    let ws_view = view.read_with(visual_cx, |v, _| v.workspace_view().clone());

    ws_view.update(visual_cx, |ws, cx| {
        ws.set_window_active(false, cx);
        ws.set_window_active(true, cx);
        ws.trigger_external_sync_check_for_test(cx);
    });

    for _ in 0..20 {
        visual_cx.run_until_parked();
        visual_cx
            .background_executor
            .timer(Duration::from_millis(10))
            .await;
    }

    assert!(
        visual_cx.debug_bounds("external-sync-banner").is_none(),
        "resume-induced disk write must not surface external-sync-banner on window focus"
    );
    let read_id = chat_id.clone();

    let post_resume_record = bridge
        .db_for_test()
        .read(move |db| db.get_chat(&read_id))
        .await
        .unwrap()
        .unwrap();

    let far_future_status = inspect_chat_external_sync(
        &post_resume_record,
        now_ms().saturating_add(LOCAL_WRITE_SUPPRESSION_MS + 60_000),
    );

    assert_eq!(
        far_future_status.status,
        ExternalChatSyncState::UpToDate,
        "resume must advance persisted synced watermark so future checks stay UpToDate"
    );

    // 2. Active working turn writes +2.2 KB while user switches windows back.
    //    Even with an expired DB last_local_write_at_ms, live working state must suppress banner.
    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Run long check", window, cx);
        composer.submit_current(window, cx);
    });
    assert!(
        pump_until(visual_cx, |_| turn_release.lock().is_some()).await,
        "working turn must be in flight after writing to transcript_full.jsonl"
    );

    // Expire SQLite last_local_write_at_ms to prove live ActiveChat busy state alone suppresses it.
    {
        let db = bridge.db_for_test();
        let write_id = chat_id.clone();

        db.write(move |db| {
            let mut rec = db.read().get_chat(&write_id)?.expect("chat record");

            if let Some(meta) = rec.backend_meta.external_import.as_mut() {
                meta.last_local_write_at_ms = Some(1);
            }

            db.update_chat(
                &write_id,
                &ChatRecordPatch {
                    backend_meta: Some(rec.backend_meta),
                    ..ChatRecordPatch::default()
                },
            )?;

            Ok(())
        })
        .await
        .unwrap();
    }

    ws_view.update(visual_cx, |ws, cx| {
        ws.trigger_external_sync_check_for_test(cx);
    });

    for _ in 0..20 {
        visual_cx.run_until_parked();
        visual_cx
            .background_executor
            .timer(Duration::from_millis(10))
            .await;
    }

    assert!(
        visual_cx.debug_bounds("external-sync-banner").is_none(),
        "working turn writing to transcript must not show external-sync-banner"
    );

    if let Some(tx) = turn_release.lock().take() {
        let _ = tx.send(());
    }

    assert!(
        pump_until(visual_cx, |vcx| {
            store.read_with(vcx, |s, _| {
                s.chats()
                    .iter()
                    .find(|c| c.chat_id == chat_id)
                    .is_some_and(|c| c.phase == ChatPhase::Ready)
            })
        })
        .await,
        "turn must settle cleanly to Ready"
    );

    // 3. Genuine offline external modification BEFORE resume must NOT be swallowed by resume_chat.
    store.update(visual_cx, |store, cx| {
        store.hibernate_chat(&chat_id, cx);
    });
    assert!(
        pump_until(visual_cx, |_| !bridge.is_chat_live(&chat_id)).await,
        "chat must hibernate before offline external edit"
    );

    {
        let db = bridge.db_for_test();
        let write_id = chat_id.clone();

        db.write(move |db| {
            let mut rec = db.read().get_chat(&write_id)?.expect("chat record");

            if let Some(meta) = rec.backend_meta.external_import.as_mut() {
                meta.last_local_write_at_ms = Some(1);
            }

            db.update_chat(
                &write_id,
                &ChatRecordPatch {
                    backend_meta: Some(rec.backend_meta),
                    ..ChatRecordPatch::default()
                },
            )?;

            Ok(())
        })
        .await
        .unwrap();
    }

    {
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(&log_path)
            .expect("open ag transcript for genuine external edit");

        writeln!(
            file,
            "{{\"step_index\":99,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"created_at\":\"2026-12-08T11:30:00Z\",\"content\":\"<USER_REQUEST>\\nExternal CLI prompt\\n</USER_REQUEST>\"}}"
        )
        .expect("append external prompt");
    }

    let resumes_before = resume_writes.load(Ordering::SeqCst);
    store.update(visual_cx, |store, cx| {
        store.resume_chat(&chat_id, cx);
    });

    assert!(
        pump_until(visual_cx, |_| {
            resume_writes.load(Ordering::SeqCst) > resumes_before && bridge.is_chat_live(&chat_id)
        })
        .await,
        "resumed chat must finish startup"
    );

    assert!(
        pump_until(visual_cx, |vcx| {
            vcx.debug_bounds("external-sync-banner").is_some()
        })
        .await,
        "genuine offline external edit prior to resume must still surface external-sync-banner"
    );

    // 4. Clicking Reload re-hydrates and re-resumes (which writes +2 KB again) without re-triggering banner.
    click_debug_no_park(visual_cx, "external-sync-reload-btn");

    assert!(
        pump_until(visual_cx, |vcx| {
            vcx.debug_bounds("external-sync-banner").is_none()
        })
        .await,
        "reloading live Antigravity chat must keep external-sync-banner hidden after post-reload resume"
    );
}

#[gpui::test]
async fn create_local_chat_defers_sqlite_persistence_until_session_or_dependent_write(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let ws_dir = TempDir::new().expect("workspace dir");
    let bridge =
        AppRuntime::open_in_memory_with_factory(temp_dir.path(), Some(mock_streaming_factory()))
            .expect("open in-memory bridge");
    init_test_app(cx);
    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);
    wait_for_runtime(&bridge, visual_cx).await;
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let (ws, chat_close, chat_drawer, chat_send) = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                ws_dir.path().to_string_lossy().to_string(),
                Some("LazyPersist".to_string()),
                cx,
            )
            .expect("add workspace");

        let chat_close = store
            .create_chat(Some(ws.id.clone()), None, None, cx)
            .expect("chat_close");
        let chat_drawer = store
            .create_chat(Some(ws.id.clone()), None, None, cx)
            .expect("chat_drawer");
        let chat_send = store
            .create_chat(Some(ws.id.clone()), None, None, cx)
            .expect("chat_send");

        (ws, chat_close, chat_drawer, chat_send)
    });

    visual_cx.run_until_parked();

    // 1. Newly created empty local chats must NOT write any rows into SQLite `chats`.
    assert!(
        bridge
            .list_workspace_chat_history(&ws.id)
            .await
            .expect("history before writes")
            .is_empty(),
        "create_local_chat must not immediately insert a row into SQLite"
    );

    // 2. Metadata mutations (rename, pin, hibernate/resume) stay in memory without creating a DB row.
    store.update(visual_cx, |store, cx| {
        store
            .rename_chat(&chat_send.chat_id, Some("Draft Custom Title"), cx)
            .expect("rename unpersisted chat");
        store
            .set_chat_pinned(&chat_send.chat_id, true, cx)
            .expect("pin unpersisted chat");
        store.hibernate_chat(&chat_close.chat_id, cx);
        store.resume_chat(&chat_close.chat_id, cx);
    });

    visual_cx.run_until_parked();

    assert!(
        bridge
            .list_workspace_chat_history(&ws.id)
            .await
            .expect("history after metadata mutations")
            .is_empty(),
        "metadata mutations on an empty local chat must not create a SQLite row"
    );

    // 3. Closing an unpersisted empty chat removes it from memory without touching SQLite.
    store.update(visual_cx, |store, cx| {
        store
            .close_chat_tab(&chat_close.chat_id, cx)
            .expect("close unpersisted chat");
    });

    visual_cx.run_until_parked();

    assert!(
        bridge
            .list_workspace_chat_history(&ws.id)
            .await
            .expect("history after closing unpersisted chat")
            .is_empty(),
        "closing an unpersisted empty chat must not leave a Closed row in SQLite"
    );

    // 4. Opening a bound terminal drawer materializes its owning chat first (FK-safe).
    let drawer = store.update(visual_cx, |store, cx| {
        store
            .open_or_create_chat_drawer(&chat_drawer.chat_id, cx)
            .expect("open drawer on unpersisted chat")
    });

    visual_cx.run_until_parked();

    bridge.flush_db().await;
    let drawer_chat_id = chat_drawer.chat_id.clone();
    let drawer_id = drawer.id.clone();

    let (drawer_chat_row, drawer_term_row) = bridge
        .db_for_test()
        .read(move |db| Ok((db.get_chat(&drawer_chat_id)?, db.get_terminal(&drawer_id)?)))
        .await
        .expect("query drawer chat and terminal");

    assert!(
        drawer_chat_row.is_some(),
        "opening a bound terminal drawer must materialize its chat row first"
    );
    assert!(
        drawer_term_row.is_some(),
        "bound terminal drawer must persist cleanly with foreign key intact"
    );

    // 5. Sending the first prompt materializes the chat preserving pre-start rename & pin.
    store.update(visual_cx, |store, cx| {
        store.select_chat(&chat_send.chat_id, cx);
    });
    visual_cx.run_until_parked();
    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Persist me now", window, cx);
        composer.submit_current(window, cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            store.read_with(vcx, |s, _| {
                s.chats()
                    .iter()
                    .find(|c| c.chat_id == chat_send.chat_id)
                    .is_some_and(|c| c.phase == ChatPhase::Ready)
            })
        })
        .await,
        "first prompt must start session and settle cleanly"
    );

    bridge.flush_db().await;
    let send_id = chat_send.chat_id.clone();

    let persisted_send = bridge
        .db_for_test()
        .read(move |db| db.get_chat(&send_id))
        .await
        .expect("read materialized chat")
        .expect("chat must exist in SQLite after first prompt");
    assert_eq!(persisted_send.effective_title(), "Draft Custom Title");
    assert!(persisted_send.pinned);
    assert!(persisted_send.last_activity_at_ms.is_some());

    // 6. Resetting via `/new` keeps the fresh replacement chat unpersisted in SQLite.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("/new", window, cx);
        composer.submit_current(window, cx);
    });
    visual_cx.run_until_parked();
    let reset_chat_id = store
        .read_with(visual_cx, |s, _| s.active_chat_id().cloned())
        .expect("replacement chat after /new");
    assert_ne!(reset_chat_id, chat_send.chat_id);
    bridge.flush_db().await;
    let reset_check_id = reset_chat_id.clone();

    let reset_row = bridge
        .db_for_test()
        .read(move |db| db.get_chat(&reset_check_id))
        .await
        .expect("read reset chat");

    assert!(
        reset_row.is_none(),
        "replacement empty chat from /new must stay unpersisted until used"
    );
}
