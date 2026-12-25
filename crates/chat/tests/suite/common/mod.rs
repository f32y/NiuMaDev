pub mod conformance;

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use nmd_base::id::{ProviderId, WorkspaceId};
use nmd_chat::active_chat::ActiveChat;
use nmd_chat::runtime::{AgentClientFactory, ChatRuntime, ChatRuntimeConfig};
use nmd_protocol::chat::{ChatPhase, TranscriptItem, ViewSlots};
use nmd_protocol::workspace::WorkspaceType;
use nmd_storage::Database;
use nmd_storage::blob_store::BlobStore;
use nmd_storage::html_render_store::HtmlRenderStore;
use nmd_storage::provider::ProviderConfig;
use nmd_storage::records::WorkspaceConfig;
use tempfile::TempDir;
use tokio::time::{Instant, sleep};

pub const DEFAULT_WAIT: Duration = Duration::from_secs(5);

pub struct ChatTestEnv {
    pub temp: TempDir,
    pub workspace_id: WorkspaceId,
    pub workspace_dir: PathBuf,
    pub blobs: Arc<BlobStore>,
    pub html_renders: Arc<HtmlRenderStore>,
    pub runtime: Arc<ChatRuntime>,
}

pub async fn start_runtime_env(
    workspace_id: &str,
    workspace_name: &str,
    default_provider_id: Option<&str>,
    seed_provider: Option<&ProviderConfig>,
    factory: Arc<dyn AgentClientFactory>,
    coalesce_ms: u64,
) -> ChatTestEnv {
    let temp = TempDir::new().expect("temp dir");
    let workspace_dir = temp.path().join("workspace");
    fs::create_dir_all(&workspace_dir).expect("create workspace");
    let db = Database::open(temp.path().join("nmd.sqlite")).expect("open sqlite");

    let blobs = Arc::new(BlobStore::open(temp.path().join("blobs")).expect("open blobs"));
    let html_renders =
        Arc::new(HtmlRenderStore::open(temp.path().join("html-renders")).expect("open renders"));
    let workspace_id = WorkspaceId::from(workspace_id);
    let seed_provider_owned = seed_provider.cloned();

    let ws_seed = WorkspaceConfig {
        id: workspace_id.clone(),
        name: workspace_name.to_string(),
        root_path: workspace_dir.to_string_lossy().to_string(),
        additional_dirs: Vec::new(),
        trust_policy: None,
        default_provider_id: default_provider_id.map(ProviderId::from),
        workspace_type: WorkspaceType::Standard,
        bot_id: None,
        temporary: false,
        pinned: false,
        created_at_ms: 1,
        updated_at_ms: 1,
    };

    db.write(move |db| {
        if let Some(provider) = seed_provider_owned.as_ref() {
            db.upsert_provider(provider, provider.sort_order.into())?;
        }
        db.upsert_workspace(&ws_seed, None)
    })
    .await
    .expect("seed runtime env");

    let mut config = ChatRuntimeConfig::new(db, Arc::clone(&blobs), Arc::clone(&html_renders));
    config.coalesce_ms = coalesce_ms;
    config.client_factory = Some(factory);
    let runtime = ChatRuntime::start(config).await.expect("start runtime");

    ChatTestEnv {
        temp,
        workspace_id,
        workspace_dir,
        blobs,
        html_renders,
        runtime,
    }
}

pub async fn wait_for_phase(chat: &Arc<ActiveChat>, target: ChatPhase, limit: Duration) {
    let deadline = Instant::now() + limit;

    while Instant::now() < deadline {
        if chat.phase() == target {
            return;
        }
        sleep(Duration::from_millis(10)).await;
    }

    panic!(
        "timed out waiting for phase {target:?}, last phase={:?}",
        chat.phase()
    );
}

pub async fn wait_for_turns(chat: &Arc<ActiveChat>, expected: usize, limit: Duration) {
    let deadline = Instant::now() + limit;

    while Instant::now() < deadline {
        let (snap, _) = chat.attach(None);

        let count = snap
            .items
            .iter()
            .filter(|item| matches!(item, TranscriptItem::TurnStatus(_)))
            .count();

        if count >= expected {
            return;
        }

        sleep(Duration::from_millis(10)).await;
    }

    panic!("timed out waiting for {expected} completed turns");
}

async fn wait_for_slot<T>(
    chat: &Arc<ActiveChat>,
    label: &str,
    mut extract: impl FnMut(&ViewSlots) -> Option<T>,
) -> T {
    let deadline = Instant::now() + DEFAULT_WAIT;

    while Instant::now() < deadline {
        let (snap, _) = chat.attach(None);
        if let Some(value) = extract(&snap.slots) {
            return value;
        }
        sleep(Duration::from_millis(10)).await;
    }

    panic!("timed out waiting for {label}");
}

pub async fn wait_for_permission(chat: &Arc<ActiveChat>) -> String {
    wait_for_slot(chat, "pending permission prompt", |slots| {
        slots
            .pending_permissions
            .first()
            .map(|p| p.permission_request_id.clone())
    })
    .await
}

pub async fn wait_for_permission_ne(chat: &Arc<ActiveChat>, previous_id: &str) -> String {
    wait_for_slot(chat, "next permission prompt", |slots| {
        slots
            .pending_permissions
            .first()
            .filter(|p| p.permission_request_id != previous_id)
            .map(|p| p.permission_request_id.clone())
    })
    .await
}

pub async fn wait_for_question(chat: &Arc<ActiveChat>) -> String {
    wait_for_slot(chat, "pending question prompt", |slots| {
        slots
            .pending_questions
            .as_ref()
            .and_then(|list| list.first())
            .map(|p| p.question_request_id.clone())
    })
    .await
}

pub async fn wait_for_url(chat: &Arc<ActiveChat>) -> String {
    wait_for_slot(chat, "pending url prompt", |slots| {
        slots
            .pending_url_elicitations
            .as_ref()
            .and_then(|list| list.first())
            .map(|p| p.elicitation_request_id.clone())
    })
    .await
}

pub async fn wait_until_phase(chat: &Arc<ActiveChat>, target: ChatPhase) {
    wait_for_phase(chat, target, DEFAULT_WAIT).await;
}

pub async fn wait_for_turn_count(chat: &Arc<ActiveChat>, expected_turn_statuses: usize) {
    wait_for_turns(chat, expected_turn_statuses, DEFAULT_WAIT).await;
}
