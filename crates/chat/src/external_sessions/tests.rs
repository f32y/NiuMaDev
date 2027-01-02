use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{fs, slice};

use nmd_agent_core::agent_client::ListedExternalChat;
use nmd_agent_core::harness::{
    HarnessArchiveSpec, HarnessRegistry, HarnessSessionArchive, MockHarness, ParsedExternalSummary,
    PreparedArchiveRoot,
};
use nmd_agent_core::jsonl::{FileWatermark, read_file_watermark};
use nmd_agent_core::time::now_ms;
use nmd_base::id::{BotId, ExternalChatId, ProviderId, TranscriptItemId, WorkspaceId};
use nmd_protocol::chat::{AssistantMessageItem, TranscriptItem, UserMessageItem};
use nmd_protocol::provider::{HarnessType, ProviderType};
use nmd_protocol::workspace::{
    ChatLifecycle, ExternalChatCandidate, ExternalChatPreview, ExternalChatPreviewMessage,
    ExternalChatPreviewRole, ExternalChatSource, ExternalChatSyncState, WorkspaceType,
};
use nmd_storage::Database;
use nmd_storage::blob_store::BlobStore;
use nmd_storage::provider::{HarnessOptions, ProviderConfig};
use nmd_storage::records::{ChatDeleteOptions, WorkspaceConfig};
use tempfile::TempDir;

use super::*;

struct MockArchiveRoot {
    files: Vec<(PathBuf, FileWatermark)>,
    provider_ids: Vec<ProviderId>,
    parse_calls: Arc<AtomicUsize>,
    cwd: String,
}

impl PreparedArchiveRoot for MockArchiveRoot {
    fn files(&self) -> &[(PathBuf, FileWatermark)] {
        &self.files
    }

    fn provider_ids(&self) -> &[ProviderId] {
        &self.provider_ids
    }

    fn parse_summary_blocking(
        &self,
        path: &Path,
        watermark: FileWatermark,
    ) -> Option<ParsedExternalSummary> {
        self.parse_calls.fetch_add(1, Ordering::SeqCst);
        let raw = fs::read_to_string(path).ok()?;
        let stem = path.file_stem()?.to_string_lossy().into_owned();
        let lines: Vec<&str> = raw.lines().filter(|l| !l.trim().is_empty()).collect();

        Some(ParsedExternalSummary {
            source: ExternalChatSource::Claude,
            provider_type: ProviderType::Claude,
            external_chat_id: ExternalChatId::from(stem.clone()),
            title: lines.first().copied().unwrap_or(&stem).to_string(),
            cwd: Some(self.cwd.clone()),
            created_at_ms: 1_000,
            updated_at_ms: 2_000,
            message_count: lines.len() as u64,
            preview_snippet: lines.last().map(|s| (*s).to_string()),
            model: Some("mock-model".to_string()),
            git_branch: Some("main".to_string()),
            file_path: path.to_string_lossy().into_owned(),
            watermark,
            skipped: false,
        })
    }
}

struct MockSessionArchive {
    cwd: String,
    parse_calls: Arc<AtomicUsize>,
}

impl HarnessSessionArchive for MockSessionArchive {
    fn archive_spec(&self) -> HarnessArchiveSpec {
        HarnessArchiveSpec {
            source: ExternalChatSource::Claude,
            display_name: "Mock Claude",
            supports_disk_scan: true,
            supports_remote_list: true,
            requires_cwd_match: true,
        }
    }

    fn discover_roots_blocking(
        &self,
        providers: &[ProviderConfig],
        roots_override: Option<&[PathBuf]>,
        max_files: usize,
    ) -> Vec<Box<dyn PreparedArchiveRoot>> {
        let Some(dirs) = roots_override else {
            return Vec::new();
        };

        let provider_ids: Vec<ProviderId> = providers
            .iter()
            .filter(|p| p.ty() == HarnessType::Claude)
            .map(|p| p.id.clone())
            .collect();

        dirs.iter()
            .map(|dir| {
                let mut files = Vec::new();

                if let Ok(entries) = fs::read_dir(dir) {
                    for entry in entries.flatten().take(max_files) {
                        let path = entry.path();

                        if path.extension().and_then(|e| e.to_str()) == Some("txt")
                            && let Some(wm) = read_file_watermark(&path)
                        {
                            files.push((path, wm));
                        }
                    }
                }

                Box::new(MockArchiveRoot {
                    files,
                    provider_ids: provider_ids.clone(),
                    parse_calls: Arc::clone(&self.parse_calls),
                    cwd: self.cwd.clone(),
                }) as Box<dyn PreparedArchiveRoot>
            })
            .collect()
    }

    fn preview_file_blocking(
        &self,
        candidate: &ExternalChatCandidate,
        max_messages: usize,
    ) -> Option<ExternalChatPreview> {
        let path = candidate.file_path.as_deref()?;
        let raw = fs::read_to_string(path).ok()?;
        let lines: Vec<&str> = raw.lines().filter(|l| !l.trim().is_empty()).collect();
        let truncated = lines.len() > max_messages;

        let messages: Vec<ExternalChatPreviewMessage> = lines
            .into_iter()
            .take(max_messages)
            .enumerate()
            .map(|(idx, line)| ExternalChatPreviewMessage {
                role: if idx % 2 == 0 {
                    ExternalChatPreviewRole::User
                } else {
                    ExternalChatPreviewRole::Assistant
                },
                text: line.to_string(),
                timestamp_ms: Some(1_000 + idx as u64),
            })
            .collect();

        let message_count = messages.len() as u64;

        Some(ExternalChatPreview {
            external_chat_id: candidate.external_chat_id.clone(),
            source: ExternalChatSource::Claude,
            title: candidate.external_chat_id.as_str().to_string(),
            cwd: Some(self.cwd.clone()),
            message_count,
            messages,
            truncated,
        })
    }

    fn load_full_file_blocking(
        &self,
        candidate: &ExternalChatCandidate,
        _blobs: &BlobStore,
    ) -> Vec<TranscriptItem> {
        let Some(path) = candidate.file_path.as_deref() else {
            return Vec::new();
        };
        let Ok(raw) = fs::read_to_string(path) else {
            return Vec::new();
        };

        raw.lines()
            .filter(|l| !l.trim().is_empty())
            .enumerate()
            .map(|(idx, line)| {
                if idx % 2 == 0 {
                    TranscriptItem::UserMessage(Box::new(UserMessageItem {
                        id: TranscriptItemId::from(format!("u-{idx}")),
                        turn: (idx / 2 + 1) as u32,
                        text: line.to_string(),
                        text_bytes: None,
                        text_omitted: false,
                        attachments: Vec::new(),
                        references: None,
                        async_question_replies: None,
                        created_at_ms: 1_000 + idx as u64,
                    }))
                } else {
                    TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
                        id: TranscriptItemId::from(format!("a-{idx}")),
                        turn: (idx / 2 + 1) as u32,
                        text: line.to_string(),
                        text_bytes: None,
                        text_omitted: false,
                        images: None,
                        async_questions: None,
                        streaming: false,
                        created_at_ms: 1_000 + idx as u64,
                    }))
                }
            })
            .collect()
    }
}

fn sample_workspace(root: &Path) -> WorkspaceConfig {
    WorkspaceConfig {
        id: WorkspaceId::from("ws-mock"),
        name: "Mock WS".to_string(),
        root_path: root.to_string_lossy().into_owned(),
        additional_dirs: Vec::new(),
        trust_policy: None,
        default_provider_id: None,
        workspace_type: WorkspaceType::Standard,
        bot_id: None,
        temporary: false,
        pinned: false,
        created_at_ms: 1_000,
        updated_at_ms: 1_000,
    }
}

fn mock_provider() -> ProviderConfig {
    ProviderConfig {
        id: ProviderId::from("p-mock"),
        name: "Mock Claude".to_string(),
        icon: "claude".to_string(),
        accent_color: None,
        enabled: true,
        is_builtin: true,
        options: HarnessOptions::default_for(ProviderType::Claude),
        env: Vec::new(),
        models: None,
        prompt_cache_ttl: None,
        sort_order: 0,
    }
}

#[tokio::test]
async fn scan_caches_watermarks_merges_remote_previews_imports_and_tracks_sync() {
    let tmp = TempDir::new().expect("tempdir");
    let ws_dir = tmp.path().join("repo");
    let archive_dir = tmp.path().join("archives");
    fs::create_dir_all(&ws_dir).unwrap();
    fs::create_dir_all(&archive_dir).unwrap();

    let session_file = archive_dir.join("sess-1.txt");
    fs::write(&session_file, "First prompt\nFirst answer\nFollow-up\n").unwrap();

    let parse_calls = Arc::new(AtomicUsize::new(0));
    let archive = Arc::new(MockSessionArchive {
        cwd: ws_dir.to_string_lossy().into_owned(),
        parse_calls: Arc::clone(&parse_calls),
    });
    let harnesses = Arc::new(HarnessRegistry::from_harnesses(vec![Arc::new(
        MockHarness::new(HarnessType::Claude).with_archive(archive),
    )]));

    let db = Database::open_in_memory().unwrap();
    let blobs = Arc::new(BlobStore::open(tmp.path().join("blobs")).unwrap());
    let workspace = sample_workspace(&ws_dir);
    let provider = mock_provider();

    let ws_seed = workspace.clone();
    let prov_seed = provider.clone();

    db.write(move |db| {
        db.upsert_workspace(&ws_seed, None)?;
        db.upsert_provider(&prov_seed, now_ms())
    })
    .await
    .unwrap();

    let overrides =
        ExternalScanRootsOverride::new().with_roots(HarnessType::Claude, vec![archive_dir]);

    // First scan parses on cache miss.
    let first_scan = scan_external_chats_on_disk(
        Arc::clone(&harnesses),
        &db,
        &workspace,
        slice::from_ref(&provider),
        Some(&overrides),
        DEFAULT_MAX_FILES_PER_SOURCE,
    )
    .await;

    assert_eq!(first_scan.len(), 1);
    assert_eq!(parse_calls.load(Ordering::SeqCst), 1);
    assert!(first_scan[0].cwd_matches_workspace);
    assert_eq!(first_scan[0].title, "First prompt");

    // Second scan hits SQLite watermark cache without reparsing.
    let cached_scan = scan_external_chats_on_disk(
        Arc::clone(&harnesses),
        &db,
        &workspace,
        slice::from_ref(&provider),
        Some(&overrides),
        DEFAULT_MAX_FILES_PER_SOURCE,
    )
    .await;
    assert_eq!(cached_scan.len(), 1);
    assert_eq!(parse_calls.load(Ordering::SeqCst), 1);

    // Remote merge enriches existing candidate and adds remote-only entries.
    let harnesses_for_merge = Arc::clone(&harnesses);
    let cached_for_merge = cached_scan.clone();

    let remote_for_merge = vec![DiscoveredRemoteChat {
        provider_id: provider.id.clone(),
        provider_type: ProviderType::Claude,
        chat: ListedExternalChat {
            external_chat_id: ExternalChatId::from("remote-only"),
            title: Some("Remote Session".to_string()),
            cwd: Some(ws_dir.to_string_lossy().into_owned()),
            updated_at_ms: Some(3_000),
        },
    }];

    let ws_for_merge = workspace.clone();

    let merged = db
        .read(move |db| {
            Ok(merge_remote_external_chats(
                &harnesses_for_merge,
                cached_for_merge,
                remote_for_merge,
                db,
                &ws_for_merge,
            ))
        })
        .await
        .unwrap();
    assert_eq!(merged.len(), 2);
    assert!(
        merged
            .iter()
            .any(|c| c.external_chat_id.as_str() == "remote-only")
    );

    // Preview respects max_messages and marks truncated.
    let preview = preview_external_chat_file(
        &harnesses,
        ExternalChatSource::Claude,
        &first_scan[0].external_chat_id,
        &session_file,
        2,
    )
    .expect("preview");
    assert_eq!(preview.messages.len(), 2);
    assert!(preview.truncated);

    // Import loads transcript and records watermark.
    let (record, outcome) = import_external_chat(
        Arc::clone(&harnesses),
        &db,
        Arc::clone(&blobs),
        workspace.clone(),
        provider.clone(),
        first_scan[0].clone(),
    )
    .await
    .expect("import");

    assert!(!outcome.already_existed);
    assert_eq!(outcome.imported_item_count, 3);
    assert_eq!(record.lifecycle, ChatLifecycle::Closed);

    // Disk append flips sync status to Modified; dismiss clears it back to UpToDate.
    assert_eq!(
        inspect_chat_external_sync(&record, now_ms()).status,
        ExternalChatSyncState::UpToDate
    );

    fs::write(
        &session_file,
        "First prompt\nFirst answer\nFollow-up\nNew reply\n",
    )
    .unwrap();

    assert_eq!(
        inspect_chat_external_sync(&record, now_ms()).status,
        ExternalChatSyncState::Modified
    );
    let dismissed = dismiss_chat_external_sync(&db, &record.chat_id)
        .await
        .unwrap()
        .expect("dismissed");
    assert_eq!(dismissed.status, ExternalChatSyncState::UpToDate);

    // Deletion records tombstone and subsequent scan marks was_deleted.
    let del_id = record.chat_id.clone();
    let del_ext = record.external_chat_id.clone();

    db.write(move |db| {
        db.delete_chat(
            &del_id,
            &ChatDeleteOptions {
                provider_type: Some(ProviderType::Claude),
                external_chat_id: Some(del_ext),
                deleted_at_ms: Some(now_ms()),
            },
        )
    })
    .await
    .unwrap();

    let after_delete = scan_external_chats_on_disk(
        harnesses,
        &db,
        &workspace,
        slice::from_ref(&provider),
        Some(&overrides),
        DEFAULT_MAX_FILES_PER_SOURCE,
    )
    .await;
    assert!(after_delete[0].was_deleted);
}

#[tokio::test]
async fn bot_home_external_sessions_are_flagged_is_bot() {
    let tmp = TempDir::new().expect("tempdir");
    let std_dir = tmp.path().join("repo");
    let bot_home_dir = tmp.path().join("bots").join("reviewer");
    let archive_dir = tmp.path().join("archives");
    fs::create_dir_all(&std_dir).unwrap();
    fs::create_dir_all(&bot_home_dir).unwrap();
    fs::create_dir_all(&archive_dir).unwrap();

    let session_file = archive_dir.join("bot-ext-1.txt");
    fs::write(&session_file, "Bot daily check\nAll green\n").unwrap();

    let db = Database::open_in_memory().expect("in-memory db");
    let std_workspace = sample_workspace(&std_dir);

    let bot_workspace = WorkspaceConfig {
        id: WorkspaceId::from("ws-bot-reviewer"),
        name: "Reviewer Bot".to_string(),
        root_path: bot_home_dir.to_string_lossy().into_owned(),
        additional_dirs: Vec::new(),
        trust_policy: None,
        default_provider_id: None,
        workspace_type: WorkspaceType::BotHome,
        bot_id: Some(BotId::from("bot-reviewer")),
        temporary: false,
        pinned: false,
        created_at_ms: 1_000,
        updated_at_ms: 1_000,
    };

    let std_ws_db = std_workspace.clone();
    let bot_ws_db = bot_workspace.clone();

    db.write(move |tx| {
        tx.upsert_workspace(&std_ws_db, None)?;
        tx.upsert_workspace(&bot_ws_db, None)?;
        Ok(())
    })
    .await
    .unwrap();

    let provider = mock_provider();
    let parse_calls = Arc::new(AtomicUsize::new(0));
    let archive = Arc::new(MockSessionArchive {
        cwd: bot_home_dir.to_string_lossy().into_owned(),
        parse_calls,
    });
    let harnesses = Arc::new(HarnessRegistry::from_harnesses(vec![Arc::new(
        MockHarness::new(HarnessType::Claude).with_archive(archive),
    )]));

    let overrides =
        ExternalScanRootsOverride::new().with_roots(HarnessType::Claude, vec![archive_dir]);

    let scanned = scan_external_chats_on_disk(
        harnesses,
        &db,
        &std_workspace,
        slice::from_ref(&provider),
        Some(&overrides),
        DEFAULT_MAX_FILES_PER_SOURCE,
    )
    .await;

    assert_eq!(scanned.len(), 1);
    assert!(
        scanned[0].is_bot,
        "external candidate whose cwd falls inside a BotHome workspace must be flagged is_bot"
    );
}
