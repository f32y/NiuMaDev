use nmd_base::id::{BackgroundTaskId, SubagentId, ToolCallId};
use nmd_protocol::chat::{
    BackgroundTask, BackgroundTaskResourceLink, BackgroundTaskStatus, BackgroundTaskType,
};
use rusqlite::{Connection, OptionalExtension, params};

use crate::database::{RemoteHostConfigPayload, StoredWtCertPayload};
use crate::error::StorageError;

pub const CURRENT_SCHEMA_VERSION: u32 = 15;

pub const SEARCH_INDEX_BACKFILL_STATE_KEY: &str = "search_index_backfill_v1";
pub const RECAP_STATS_BACKFILL_STATE_KEY: &str = "recap_stats_backfill_v1";

const REQUIRED_CORE_TABLES: &[&str] = &[
    "providers",
    "provider_secrets",
    "global_secrets",
    "provider_model_cache",
    "workspaces",
    "repo_script_trust",
    "mcp_servers",
    "mcp_secrets",
    "chats",
    "deleted_chats",
    "transcript_items",
    "transcript_item_stats",
    "transcript_search_docs",
    "transcript_search_fts",
    "transcript_media_refs",
    "chat_drafts",
    "chat_subagents",
    "subagent_transcript_items",
    "chat_background_tasks",
    "terminals",
    "app_state",
    "external_chat_cache",
    "remote_host_config",
    "remote_paired_devices",
    "bots",
    "bot_items",
    "bot_item_events",
    "bot_automations",
    "bot_automation_runs",
    "bot_memory_history",
];

const V3_BASELINE_SCHEMA_SQL: &str = r#"
CREATE TABLE providers (
  id              TEXT PRIMARY KEY,
  kind            TEXT NOT NULL CHECK (kind IN ('antigravity', 'claude', 'codex', 'dsh', 'acp')),
  name            TEXT NOT NULL,
  icon            TEXT NOT NULL DEFAULT '',
  accent_color    TEXT,
  enabled         INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
  is_builtin      INTEGER NOT NULL DEFAULT 0 CHECK (is_builtin IN (0, 1)),
  options_json    TEXT NOT NULL DEFAULT '{}',
  env_json        TEXT NOT NULL DEFAULT '[]',
  models_json     TEXT,
  cache_ttl_json  TEXT,
  sort_order      INTEGER NOT NULL DEFAULT 0,
  updated_at_ms   INTEGER NOT NULL
);

CREATE TABLE provider_secrets (
  provider_id     TEXT NOT NULL REFERENCES providers(id) ON DELETE CASCADE,
  env_name        TEXT NOT NULL,
  ciphertext      BLOB NOT NULL,
  updated_at_ms   INTEGER NOT NULL,
  PRIMARY KEY (provider_id, env_name)
);

CREATE TABLE global_secrets (
  env_name        TEXT PRIMARY KEY,
  ciphertext      BLOB NOT NULL,
  updated_at_ms   INTEGER NOT NULL
);

CREATE TABLE provider_model_cache (
  provider_id     TEXT PRIMARY KEY REFERENCES providers(id) ON DELETE CASCADE,
  models_json     TEXT NOT NULL DEFAULT '[]',
  updated_at_ms   INTEGER NOT NULL
);

CREATE TABLE workspaces (
  id                   TEXT PRIMARY KEY,
  name                 TEXT NOT NULL,
  root_path            TEXT NOT NULL,
  root_path_key        TEXT NOT NULL UNIQUE,
  additional_dirs_json TEXT NOT NULL DEFAULT '[]',
  trust_policy         TEXT CHECK (trust_policy IS NULL OR trust_policy IN ('pre-trust', 'agent-asks')),
  default_provider_id  TEXT REFERENCES providers(id) ON DELETE SET NULL,
  workspace_type       TEXT NOT NULL DEFAULT 'standard' CHECK (workspace_type IN ('standard', 'bot_home')),
  bot_id               TEXT,
  temporary            INTEGER NOT NULL DEFAULT 0 CHECK (temporary IN (0, 1)),
  pinned               INTEGER NOT NULL DEFAULT 0 CHECK (pinned IN (0, 1)),
  sort_order           INTEGER NOT NULL DEFAULT 0,
  created_at_ms        INTEGER NOT NULL,
  updated_at_ms        INTEGER NOT NULL,
  removed_at_ms        INTEGER
);

CREATE INDEX idx_workspaces_sort
  ON workspaces(pinned DESC, sort_order ASC, created_at_ms ASC);

CREATE TABLE repo_script_trust (
  workspace_id         TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
  target_key           TEXT NOT NULL,
  latest_hash          TEXT,
  previous_hashes_json TEXT NOT NULL DEFAULT '[]',
  always_trust         INTEGER NOT NULL DEFAULT 0 CHECK (always_trust IN (0, 1)),
  approved_files_json  TEXT NOT NULL DEFAULT '[]',
  approved_at_ms       INTEGER NOT NULL,
  updated_at_ms        INTEGER NOT NULL,
  PRIMARY KEY (workspace_id, target_key)
);

CREATE TABLE mcp_servers (
  id              TEXT PRIMARY KEY,
  name            TEXT NOT NULL,
  scope           TEXT NOT NULL CHECK (scope IN ('global', 'workspace')),
  workspace_id    TEXT REFERENCES workspaces(id) ON DELETE CASCADE,
  transport       TEXT NOT NULL CHECK (transport IN ('stdio', 'http', 'sse')),
  config_json     TEXT NOT NULL,
  enabled         INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
  updated_at_ms   INTEGER NOT NULL,
  CHECK (
    (scope = 'global' AND workspace_id IS NULL) OR
    (scope = 'workspace' AND workspace_id IS NOT NULL)
  )
);

CREATE UNIQUE INDEX idx_mcp_servers_global_name
  ON mcp_servers(name) WHERE scope = 'global';

CREATE UNIQUE INDEX idx_mcp_servers_workspace_name
  ON mcp_servers(workspace_id, name) WHERE scope = 'workspace';

CREATE TABLE mcp_secrets (
  server_id       TEXT NOT NULL REFERENCES mcp_servers(id) ON DELETE CASCADE,
  entry_kind      TEXT NOT NULL CHECK (entry_kind IN ('env', 'header')),
  entry_name      TEXT NOT NULL,
  ciphertext      BLOB NOT NULL,
  updated_at_ms   INTEGER NOT NULL,
  PRIMARY KEY (server_id, entry_kind, entry_name)
);

CREATE TABLE chats (
  chat_id              TEXT PRIMARY KEY,
  workspace_id         TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
  provider_id          TEXT REFERENCES providers(id) ON DELETE SET NULL,
  provider_kind        TEXT NOT NULL CHECK (provider_kind IN ('antigravity', 'claude', 'codex', 'dsh', 'acp')),
  external_chat_id     TEXT NOT NULL,
  cwd                  TEXT NOT NULL,
  title                TEXT NOT NULL DEFAULT '',
  custom_title         TEXT,
  lifecycle            TEXT NOT NULL DEFAULT 'open' CHECK (lifecycle IN ('open', 'closed', 'archived')),
  hibernated           INTEGER NOT NULL DEFAULT 0 CHECK (hibernated IN (0, 1)),
  pinned               INTEGER NOT NULL DEFAULT 0 CHECK (pinned IN (0, 1)),
  chat_kind            TEXT NOT NULL DEFAULT 'main' CHECK (chat_kind IN ('main', 'side')),
  parent_chat_id       TEXT REFERENCES chats(chat_id) ON DELETE SET NULL,
  forked_from_turn     INTEGER,
  forked_from_item_id  TEXT,
  pending_handoff_text TEXT,
  tab_order            INTEGER NOT NULL DEFAULT 0,
  last_mode_id         TEXT,
  last_model_id        TEXT,
  last_thought_level   TEXT,
  usage_used_tokens    INTEGER,
  usage_window_tokens  INTEGER,
  plan_json            TEXT,
  backend_meta_json    TEXT NOT NULL DEFAULT '{}',
  created_at_ms        INTEGER NOT NULL,
  updated_at_ms        INTEGER NOT NULL,
  last_activity_at_ms  INTEGER,
  archived_at_ms       INTEGER
);

CREATE INDEX idx_chats_ws_lifecycle_order
  ON chats(workspace_id, lifecycle, pinned DESC, tab_order ASC, updated_at_ms DESC);

CREATE INDEX idx_chats_external
  ON chats(provider_kind, external_chat_id);

CREATE INDEX idx_chats_parent
  ON chats(parent_chat_id) WHERE parent_chat_id IS NOT NULL;

CREATE INDEX idx_chats_provider
  ON chats(provider_id) WHERE provider_id IS NOT NULL;

CREATE TABLE deleted_chats (
  provider_kind    TEXT NOT NULL CHECK (provider_kind IN ('antigravity', 'claude', 'codex', 'dsh', 'acp')),
  external_chat_id TEXT NOT NULL,
  chat_id          TEXT NOT NULL,
  deleted_at_ms    INTEGER NOT NULL,
  PRIMARY KEY (provider_kind, external_chat_id)
);

CREATE TABLE transcript_items (
  chat_id         TEXT NOT NULL REFERENCES chats(chat_id) ON DELETE CASCADE,
  seq             INTEGER NOT NULL,
  item_id         TEXT NOT NULL,
  turn            INTEGER NOT NULL DEFAULT 0,
  kind            TEXT NOT NULL,
  payload_json    TEXT NOT NULL,
  created_at_ms   INTEGER NOT NULL,
  PRIMARY KEY (chat_id, seq)
);

CREATE UNIQUE INDEX idx_transcript_chat_item
  ON transcript_items(chat_id, item_id);

CREATE INDEX idx_transcript_chat_turn
  ON transcript_items(chat_id, turn, seq);

CREATE INDEX idx_transcript_chat_kind_seq
  ON transcript_items(chat_id, kind, seq DESC);

CREATE TABLE transcript_media_refs (
  chat_id         TEXT NOT NULL REFERENCES chats(chat_id) ON DELETE CASCADE,
  source_kind     TEXT NOT NULL CHECK (source_kind IN ('transcript', 'subagent', 'draft')),
  source_key      TEXT NOT NULL,
  media_kind      TEXT NOT NULL CHECK (media_kind IN ('blob', 'html_render')),
  media_id        TEXT NOT NULL,
  PRIMARY KEY (chat_id, source_kind, source_key, media_kind, media_id)
);

CREATE INDEX idx_media_refs_lookup
  ON transcript_media_refs(media_kind, media_id);

CREATE TABLE chat_drafts (
  chat_id         TEXT PRIMARY KEY REFERENCES chats(chat_id) ON DELETE CASCADE,
  draft_json      TEXT NOT NULL,
  updated_at_ms   INTEGER NOT NULL
);

CREATE TABLE chat_subagents (
  chat_id            TEXT NOT NULL REFERENCES chats(chat_id) ON DELETE CASCADE,
  subagent_id        TEXT NOT NULL,
  parent_subagent_id TEXT,
  turn               INTEGER NOT NULL DEFAULT 0,
  label              TEXT NOT NULL,
  agent_type         TEXT,
  model              TEXT,
  effort             TEXT,
  status             TEXT NOT NULL CHECK (status IN ('pending', 'running', 'idle', 'completed', 'failed', 'stopped', 'unknown')),
  tokens             INTEGER,
  tool_count         INTEGER,
  started_at_ms      INTEGER NOT NULL,
  settled_at_ms      INTEGER,
  last_message       TEXT,
  error              TEXT,
  is_background      INTEGER NOT NULL DEFAULT 0 CHECK (is_background IN (0, 1)),
  can_stop           INTEGER NOT NULL DEFAULT 0 CHECK (can_stop IN (0, 1)),
  has_transcript     INTEGER NOT NULL DEFAULT 1 CHECK (has_transcript IN (0, 1)),
  updated_at_ms      INTEGER NOT NULL,
  PRIMARY KEY (chat_id, subagent_id)
);

CREATE INDEX idx_chat_subagents_order
  ON chat_subagents(chat_id, started_at_ms ASC, subagent_id ASC);

CREATE TABLE subagent_transcript_items (
  chat_id         TEXT NOT NULL,
  subagent_id     TEXT NOT NULL,
  seq             INTEGER NOT NULL,
  item_id         TEXT NOT NULL,
  turn            INTEGER NOT NULL DEFAULT 0,
  kind            TEXT NOT NULL,
  payload_json    TEXT NOT NULL,
  created_at_ms   INTEGER NOT NULL,
  PRIMARY KEY (chat_id, subagent_id, seq),
  FOREIGN KEY (chat_id, subagent_id)
    REFERENCES chat_subagents(chat_id, subagent_id)
    ON DELETE CASCADE
    ON UPDATE CASCADE
);

CREATE UNIQUE INDEX idx_subagent_transcript_item
  ON subagent_transcript_items(chat_id, subagent_id, item_id);

CREATE TABLE chat_background_tasks (
  chat_id       TEXT NOT NULL REFERENCES chats(chat_id) ON DELETE CASCADE,
  task_id       TEXT NOT NULL,
  started_at_ms INTEGER NOT NULL,
  payload_json  TEXT NOT NULL,
  updated_at_ms INTEGER NOT NULL,
  PRIMARY KEY (chat_id, task_id)
);

CREATE INDEX idx_chat_bg_tasks_order
  ON chat_background_tasks(chat_id, started_at_ms ASC, task_id ASC);

CREATE TABLE app_state (
  key             TEXT PRIMARY KEY,
  value_json      TEXT NOT NULL,
  updated_at_ms   INTEGER NOT NULL
);

CREATE TABLE external_chat_cache (
  file_path        TEXT PRIMARY KEY,
  source           TEXT NOT NULL CHECK (source IN ('antigravity', 'claude', 'codex', 'acp')),
  provider_kind    TEXT NOT NULL CHECK (provider_kind IN ('antigravity', 'claude', 'codex', 'dsh', 'acp')),
  external_chat_id TEXT NOT NULL,
  mtime_ms         INTEGER NOT NULL,
  size_bytes       INTEGER NOT NULL,
  cwd              TEXT,
  title            TEXT NOT NULL,
  preview_snippet  TEXT,
  message_count    INTEGER NOT NULL DEFAULT 0,
  created_at_ms    INTEGER NOT NULL,
  updated_at_ms    INTEGER NOT NULL,
  skipped          INTEGER NOT NULL DEFAULT 0 CHECK (skipped IN (0, 1)),
  cached_at_ms     INTEGER NOT NULL
);

CREATE INDEX idx_external_cache_source
  ON external_chat_cache(source, updated_at_ms DESC);

CREATE INDEX idx_external_cache_external
  ON external_chat_cache(provider_kind, external_chat_id);

CREATE TABLE remote_host_config (
  id                      INTEGER PRIMARY KEY CHECK (id = 1),
  config_json             TEXT NOT NULL,
  relay_access_key_enc    BLOB,
  relay_host_token_enc    BLOB,
  device_private_key_enc  BLOB NOT NULL,
  wt_cert_current_key_enc BLOB,
  wt_cert_next_key_enc    BLOB,
  updated_at_ms           INTEGER NOT NULL
);

CREATE TABLE remote_paired_devices (
  device_id        TEXT PRIMARY KEY,
  public_key_b64   TEXT NOT NULL UNIQUE,
  name             TEXT NOT NULL,
  platform         TEXT NOT NULL CHECK (platform IN ('ios', 'ipados', 'macos', 'windows', 'linux', 'web', 'other')),
  app_version      TEXT NOT NULL DEFAULT '',
  paired_at_ms     INTEGER NOT NULL,
  last_seen_at_ms  INTEGER NOT NULL,
  last_hello_ms    INTEGER NOT NULL DEFAULT 0,
  push_endpoint    TEXT,
  push_token       TEXT,
  push_environment TEXT CHECK (push_environment IS NULL OR push_environment IN ('sandbox', 'production')),
  push_key_enc     BLOB,
  push_kinds_json  TEXT NOT NULL DEFAULT '[]'
);

CREATE INDEX idx_remote_devices_last_seen
  ON remote_paired_devices(last_seen_at_ms DESC, paired_at_ms DESC);
"#;

const V12_TO_V13_BOT_TABLES_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS bots (
  id                     TEXT PRIMARY KEY,
  name                   TEXT NOT NULL,
  slug                   TEXT NOT NULL UNIQUE,
  workspace_id           TEXT NOT NULL UNIQUE REFERENCES workspaces(id) ON DELETE CASCADE,
  provider_id            TEXT NOT NULL REFERENCES providers(id) ON DELETE RESTRICT,
  model_override         TEXT,
  thought_level_override TEXT,
  permission_mode        TEXT,
  avatar_emoji           TEXT,
  avatar_color           TEXT,
  home_chat_id           TEXT REFERENCES chats(chat_id) ON DELETE SET NULL,
  first_run              INTEGER NOT NULL DEFAULT 1 CHECK (first_run IN (0, 1)),
  paused                 INTEGER NOT NULL DEFAULT 0 CHECK (paused IN (0, 1)),
  sort_order             INTEGER NOT NULL DEFAULT 0,
  config_json            TEXT NOT NULL DEFAULT '{}',
  created_at_ms          INTEGER NOT NULL,
  updated_at_ms          INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_bots_sort
  ON bots(sort_order ASC, created_at_ms ASC);

CREATE TABLE IF NOT EXISTS bot_items (
  id                TEXT PRIMARY KEY,
  bot_id            TEXT NOT NULL REFERENCES bots(id) ON DELETE CASCADE,
  number            INTEGER NOT NULL,
  origin_chat_id    TEXT REFERENCES chats(chat_id) ON DELETE SET NULL,
  title             TEXT NOT NULL,
  description       TEXT NOT NULL DEFAULT '',
  done_means        TEXT NOT NULL DEFAULT '',
  status            TEXT NOT NULL CHECK (status IN ('planned', 'working', 'waiting', 'needs_you', 'done', 'canceled')),
  wait_note         TEXT,
  question_json     TEXT,
  links_json        TEXT NOT NULL DEFAULT '[]',
  version           INTEGER NOT NULL DEFAULT 1,
  last_activity_ms  INTEGER NOT NULL,
  created_at_ms     INTEGER NOT NULL,
  updated_at_ms     INTEGER NOT NULL,
  UNIQUE (bot_id, number)
);

CREATE INDEX IF NOT EXISTS idx_bot_items_bot_status
  ON bot_items(bot_id, status, updated_at_ms DESC);

CREATE TABLE IF NOT EXISTS bot_item_events (
  id            INTEGER PRIMARY KEY AUTOINCREMENT,
  item_id       TEXT NOT NULL REFERENCES bot_items(id) ON DELETE CASCADE,
  event_type    TEXT NOT NULL,
  actor_type    TEXT NOT NULL CHECK (actor_type IN ('owner', 'bot', 'system')),
  payload_json  TEXT NOT NULL DEFAULT '{}',
  created_at_ms INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_bot_item_events_item
  ON bot_item_events(item_id, id ASC);

CREATE TABLE IF NOT EXISTS bot_automations (
  id                       TEXT PRIMARY KEY,
  bot_id                   TEXT NOT NULL REFERENCES bots(id) ON DELETE CASCADE,
  name                     TEXT NOT NULL,
  prompt                   TEXT NOT NULL,
  schedule_json            TEXT NOT NULL,
  timezone                 TEXT,
  target_mode_json         TEXT NOT NULL,
  precheck_json            TEXT,
  enabled                  INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
  once                     INTEGER NOT NULL DEFAULT 0 CHECK (once IN (0, 1)),
  missed_run_grace_ms      INTEGER NOT NULL DEFAULT 1800000,
  next_run_at_ms           INTEGER,
  last_run_at_ms           INTEGER,
  created_at_ms            INTEGER NOT NULL,
  updated_at_ms            INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_bot_automations_due
  ON bot_automations(enabled, next_run_at_ms ASC);

CREATE INDEX IF NOT EXISTS idx_bot_automations_bot
  ON bot_automations(bot_id, created_at_ms DESC);

CREATE TABLE IF NOT EXISTS bot_automation_runs (
  id                 TEXT PRIMARY KEY,
  automation_id      TEXT NOT NULL REFERENCES bot_automations(id) ON DELETE CASCADE,
  bot_id             TEXT NOT NULL REFERENCES bots(id) ON DELETE CASCADE,
  trigger_type       TEXT NOT NULL CHECK (trigger_type IN ('scheduled', 'manual', 'catch_up')),
  status             TEXT NOT NULL,
  scheduled_for_ms   INTEGER NOT NULL,
  started_at_ms      INTEGER,
  finished_at_ms     INTEGER,
  chat_id            TEXT REFERENCES chats(chat_id) ON DELETE SET NULL,
  precheck_json      TEXT,
  summary_text       TEXT,
  error_text         TEXT,
  created_at_ms      INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_bot_automation_runs_auto
  ON bot_automation_runs(automation_id, created_at_ms DESC);

CREATE INDEX IF NOT EXISTS idx_bot_automation_runs_bot
  ON bot_automation_runs(bot_id, created_at_ms DESC);

CREATE TABLE IF NOT EXISTS bot_memory_history (
  id             INTEGER PRIMARY KEY AUTOINCREMENT,
  bot_id         TEXT NOT NULL REFERENCES bots(id) ON DELETE CASCADE,
  author_type    TEXT NOT NULL CHECK (author_type IN ('owner', 'bot', 'system')),
  author_chat_id TEXT,
  summary        TEXT NOT NULL,
  before_text    TEXT NOT NULL,
  after_text     TEXT NOT NULL,
  created_at_ms  INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_bot_memory_history_bot
  ON bot_memory_history(bot_id, id DESC);
"#;

const V13_TO_V14_RECAP_STATS_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS transcript_item_stats (
  chat_id             TEXT NOT NULL REFERENCES chats(chat_id) ON DELETE CASCADE,
  seq                 INTEGER NOT NULL,
  turn                INTEGER NOT NULL DEFAULT 0,
  kind                TEXT NOT NULL,
  created_at_ms       INTEGER NOT NULL,
  is_fork_inherited   INTEGER NOT NULL DEFAULT 0 CHECK (is_fork_inherited IN (0, 1)),
  char_count          INTEGER NOT NULL DEFAULT 0,
  attachment_count    INTEGER NOT NULL DEFAULT 0,
  file_ref_count      INTEGER NOT NULL DEFAULT 0,
  tool_name           TEXT,
  tool_type           TEXT,
  tool_status         TEXT,
  diff_added_lines    INTEGER NOT NULL DEFAULT 0,
  diff_deleted_lines  INTEGER NOT NULL DEFAULT 0,
  diff_file_count     INTEGER NOT NULL DEFAULT 0,
  turn_outcome        TEXT,
  turn_duration_ms    INTEGER NOT NULL DEFAULT 0,
  subagent_tool_count INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (chat_id, seq)
);

CREATE INDEX IF NOT EXISTS idx_item_stats_created_kind
  ON transcript_item_stats(created_at_ms, kind)
  WHERE is_fork_inherited = 0;

CREATE INDEX IF NOT EXISTS idx_item_stats_chat_created
  ON transcript_item_stats(chat_id, created_at_ms)
  WHERE is_fork_inherited = 0;
"#;

const V7_TO_V8_MIGRATION_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS transcript_search_docs (
  doc_id         INTEGER PRIMARY KEY AUTOINCREMENT,
  chat_id        TEXT NOT NULL REFERENCES chats(chat_id) ON DELETE CASCADE,
  seq            INTEGER NOT NULL,
  item_id        TEXT NOT NULL,
  turn           INTEGER NOT NULL DEFAULT 0,
  kind           TEXT NOT NULL,
  tier           INTEGER NOT NULL DEFAULT 0 CHECK (tier IN (0, 1)),
  search_text    TEXT NOT NULL,
  created_at_ms  INTEGER NOT NULL,
  UNIQUE(chat_id, seq)
);

CREATE INDEX IF NOT EXISTS idx_search_docs_chat_tier_seq
  ON transcript_search_docs(chat_id, tier, seq DESC);

CREATE VIRTUAL TABLE IF NOT EXISTS transcript_search_fts USING fts5(
  search_text,
  content='transcript_search_docs',
  content_rowid='doc_id',
  tokenize='trigram'
);

CREATE TRIGGER IF NOT EXISTS trg_search_docs_ai AFTER INSERT ON transcript_search_docs BEGIN
  INSERT INTO transcript_search_fts(rowid, search_text) VALUES (new.doc_id, new.search_text);
END;

CREATE TRIGGER IF NOT EXISTS trg_search_docs_ad AFTER DELETE ON transcript_search_docs BEGIN
  INSERT INTO transcript_search_fts(transcript_search_fts, rowid, search_text)
    VALUES ('delete', old.doc_id, old.search_text);
END;

CREATE TRIGGER IF NOT EXISTS trg_search_docs_au AFTER UPDATE OF search_text ON transcript_search_docs
WHEN old.search_text != new.search_text BEGIN
  INSERT INTO transcript_search_fts(transcript_search_fts, rowid, search_text)
    VALUES ('delete', old.doc_id, old.search_text);
  INSERT INTO transcript_search_fts(rowid, search_text) VALUES (new.doc_id, new.search_text);
END;
"#;

const V2_TO_V3_MIGRATION_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS terminals (
  id            TEXT PRIMARY KEY,
  workspace_id  TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
  chat_id       TEXT REFERENCES chats(chat_id) ON DELETE CASCADE,
  profile_id    TEXT,
  cwd           TEXT NOT NULL,
  shell         TEXT NOT NULL,
  title         TEXT NOT NULL DEFAULT '',
  custom_title  TEXT,
  hibernated    INTEGER NOT NULL DEFAULT 0 CHECK (hibernated IN (0, 1)),
  drawer_open   INTEGER NOT NULL DEFAULT 0 CHECK (drawer_open IN (0, 1)),
  created_at_ms INTEGER NOT NULL,
  updated_at_ms INTEGER NOT NULL,
  CHECK (chat_id IS NOT NULL OR drawer_open = 0)
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_terminals_chat_drawer
  ON terminals(chat_id) WHERE chat_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_terminals_workspace
  ON terminals(workspace_id, created_at_ms ASC);
"#;

pub fn get_schema_version(conn: &Connection) -> Result<u32, StorageError> {
    let raw: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    Ok(raw.max(0) as u32)
}

fn count_user_tables(conn: &Connection) -> Result<i64, StorageError> {
    conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
        [],
        |row| row.get(0),
    )
    .map_err(StorageError::from)
}

fn has_table(conn: &Connection, name: &str) -> Result<bool, StorageError> {
    let found: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [name],
        |row| row.get(0),
    )?;
    Ok(found > 0)
}

fn has_column(conn: &Connection, table: &str, column: &str) -> Result<bool, StorageError> {
    let mut statement = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let mut rows = statement.query([])?;

    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        if name == column {
            return Ok(true);
        }
    }

    Ok(false)
}

fn ensure_column(
    conn: &Connection,
    table: &str,
    column: &str,
    definition: &str,
) -> Result<(), StorageError> {
    if !has_column(conn, table, column)? {
        conn.execute_batch(&format!(
            "ALTER TABLE {table} ADD COLUMN {column} {definition};"
        ))?;
    }

    Ok(())
}

fn seed_backfill_flag(conn: &Connection, state_key: &str) -> Result<(), StorageError> {
    let existing_items: i64 =
        conn.query_row("SELECT COUNT(*) FROM transcript_items", [], |row| {
            row.get(0)
        })?;
    let backfill_done = if existing_items > 0 { "false" } else { "true" };

    conn.execute(
        "INSERT INTO app_state (key, value_json, updated_at_ms)
         VALUES (?1, ?2, 0)
         ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json",
        params![state_key, backfill_done],
    )?;

    Ok(())
}

struct MigrationStep {
    from_version: u32,
    target_version: u32,
    disable_foreign_keys: bool,
    apply: fn(&Connection) -> Result<(), StorageError>,
}

const MIGRATIONS: &[MigrationStep] = &[
    MigrationStep {
        from_version: 1,
        target_version: 2,
        disable_foreign_keys: true,
        apply: apply_v1_to_v2_migration,
    },
    MigrationStep {
        from_version: 2,
        target_version: 3,
        disable_foreign_keys: false,
        apply: apply_v2_to_v3_migration,
    },
    MigrationStep {
        from_version: 3,
        target_version: 4,
        disable_foreign_keys: false,
        apply: apply_v3_to_v4_migration,
    },
    MigrationStep {
        from_version: 4,
        target_version: 5,
        disable_foreign_keys: false,
        apply: apply_v4_to_v5_migration,
    },
    MigrationStep {
        from_version: 5,
        target_version: 6,
        disable_foreign_keys: true,
        apply: apply_v5_to_v6_migration,
    },
    MigrationStep {
        from_version: 6,
        target_version: 7,
        disable_foreign_keys: false,
        apply: apply_v6_to_v7_migration,
    },
    MigrationStep {
        from_version: 7,
        target_version: 8,
        disable_foreign_keys: false,
        apply: apply_v7_to_v8_migration,
    },
    MigrationStep {
        from_version: 8,
        target_version: 9,
        disable_foreign_keys: false,
        apply: apply_v8_to_v9_migration,
    },
    MigrationStep {
        from_version: 9,
        target_version: 10,
        disable_foreign_keys: false,
        apply: apply_v9_to_v10_migration,
    },
    MigrationStep {
        from_version: 10,
        target_version: 11,
        disable_foreign_keys: false,
        apply: apply_v10_to_v11_migration,
    },
    MigrationStep {
        from_version: 11,
        target_version: 12,
        disable_foreign_keys: false,
        apply: apply_v11_to_v12_migration,
    },
    MigrationStep {
        from_version: 12,
        target_version: 13,
        disable_foreign_keys: false,
        apply: apply_v12_to_v13_migration,
    },
    MigrationStep {
        from_version: 13,
        target_version: 14,
        disable_foreign_keys: false,
        apply: apply_v13_to_v14_migration,
    },
    MigrationStep {
        from_version: 14,
        target_version: 15,
        disable_foreign_keys: true,
        apply: apply_v14_to_v15_migration,
    },
];

pub(crate) fn run_migrations(conn: &Connection) -> Result<(), StorageError> {
    let mut current = get_schema_version(conn)?;

    if current == CURRENT_SCHEMA_VERSION {
        for table in REQUIRED_CORE_TABLES {
            if !has_table(conn, table)? {
                return Err(StorageError::SchemaMismatch(format!(
                    "database reports schema version {current} but is missing table `{table}`"
                )));
            }
        }

        return Ok(());
    }

    if current == 0 {
        let existing_tables = count_user_tables(conn)?;

        if existing_tables > 0 {
            return Err(StorageError::SchemaMismatch(
                "existing database uses an unversioned or legacy schema; recreate the database file for v3"
                    .to_string(),
            ));
        }

        return run_transaction(conn, apply_baseline_schema);
    }

    if current > CURRENT_SCHEMA_VERSION {
        return Err(StorageError::SchemaMismatch(format!(
            "unsupported schema version {current} (expected {CURRENT_SCHEMA_VERSION})"
        )));
    }

    while current < CURRENT_SCHEMA_VERSION {
        let Some(step) = MIGRATIONS.iter().find(|step| step.from_version == current) else {
            return Err(StorageError::SchemaMismatch(format!(
                "unsupported schema version {current} (expected {CURRENT_SCHEMA_VERSION})"
            )));
        };

        run_migration_step(conn, step)?;
        current = step.target_version;
    }

    Ok(())
}

fn run_migration_step(conn: &Connection, step: &MigrationStep) -> Result<(), StorageError> {
    if step.disable_foreign_keys {
        // SQLite ignores PRAGMA foreign_keys changes inside an active transaction, so toggle it
        // strictly outside BEGIN IMMEDIATE and verify integrity via PRAGMA foreign_key_check
        // before COMMIT.
        conn.pragma_update(None, "foreign_keys", "OFF")?;

        let result = run_transaction(conn, |conn| {
            (step.apply)(conn)?;
            verify_foreign_keys(conn)?;
            conn.pragma_update(None, "user_version", i64::from(step.target_version))?;
            Ok(())
        });

        let restore_fk = conn.pragma_update(None, "foreign_keys", "ON");
        result?;
        restore_fk?;

        return Ok(());
    }

    run_transaction(conn, |conn| {
        (step.apply)(conn)?;
        conn.pragma_update(None, "user_version", i64::from(step.target_version))?;
        Ok(())
    })
}

fn verify_foreign_keys(conn: &Connection) -> Result<(), StorageError> {
    let mut stmt = conn.prepare("PRAGMA foreign_key_check")?;
    let mut rows = stmt.query([])?;

    if let Some(row) = rows.next()? {
        let table: String = row.get(0)?;
        let rowid: Option<i64> = row.get(1)?;
        let parent: String = row.get(2)?;
        return Err(StorageError::SchemaMismatch(format!(
            "foreign key violation after migration in table `{table}` (rowid={rowid:?}, parent=`{parent}`)"
        )));
    }

    Ok(())
}

fn run_transaction(
    conn: &Connection,
    step: impl FnOnce(&Connection) -> Result<(), StorageError>,
) -> Result<(), StorageError> {
    conn.execute_batch("BEGIN IMMEDIATE;")?;

    match step(conn) {
        Ok(()) => {
            conn.execute_batch("COMMIT;")?;
            Ok(())
        }
        Err(error) => {
            let _ = conn.execute_batch("ROLLBACK;");
            Err(error)
        }
    }
}

fn apply_baseline_schema(conn: &Connection) -> Result<(), StorageError> {
    conn.execute_batch(V3_BASELINE_SCHEMA_SQL)?;
    conn.execute_batch(V2_TO_V3_MIGRATION_SQL)?;
    conn.execute_batch(V7_TO_V8_MIGRATION_SQL)?;
    conn.execute_batch(V12_TO_V13_BOT_TABLES_SQL)?;
    conn.execute_batch(V13_TO_V14_RECAP_STATS_SQL)?;
    conn.pragma_update(None, "user_version", i64::from(CURRENT_SCHEMA_VERSION))?;

    Ok(())
}

fn apply_v1_to_v2_migration(conn: &Connection) -> Result<(), StorageError> {
    // Rebuild chat_subagents to drop the obsolete group_id column and add tool_count, error,
    // and is_background while preserving any existing subagent rows and child transcripts.
    conn.execute_batch(
        "CREATE TABLE chat_subagents_v2 (
           chat_id            TEXT NOT NULL REFERENCES chats(chat_id) ON DELETE CASCADE,
           subagent_id        TEXT NOT NULL,
           parent_subagent_id TEXT,
           turn               INTEGER NOT NULL DEFAULT 0,
           label              TEXT NOT NULL,
           agent_type         TEXT,
           model              TEXT,
           effort             TEXT,
           status             TEXT NOT NULL CHECK (status IN ('pending', 'running', 'idle', 'completed', 'failed', 'stopped', 'unknown')),
           tokens             INTEGER,
           tool_count         INTEGER,
           started_at_ms      INTEGER NOT NULL,
           settled_at_ms      INTEGER,
           last_message       TEXT,
           error              TEXT,
           is_background      INTEGER NOT NULL DEFAULT 0 CHECK (is_background IN (0, 1)),
           can_stop           INTEGER NOT NULL DEFAULT 0 CHECK (can_stop IN (0, 1)),
           has_transcript     INTEGER NOT NULL DEFAULT 1 CHECK (has_transcript IN (0, 1)),
           updated_at_ms      INTEGER NOT NULL,
           PRIMARY KEY (chat_id, subagent_id)
         );
         INSERT INTO chat_subagents_v2 (
           chat_id, subagent_id, parent_subagent_id, turn, label, agent_type, model, effort,
           status, tokens, started_at_ms, settled_at_ms, last_message, can_stop, has_transcript,
           updated_at_ms
         )
         SELECT
           chat_id, subagent_id, parent_subagent_id, turn, label, agent_type, model, effort,
           status, tokens, started_at_ms, settled_at_ms, last_message, can_stop, has_transcript,
           updated_at_ms
         FROM chat_subagents;
         DROP TABLE chat_subagents;
         ALTER TABLE chat_subagents_v2 RENAME TO chat_subagents;
         CREATE INDEX idx_chat_subagents_order
           ON chat_subagents(chat_id, started_at_ms ASC, subagent_id ASC);",
    )?;

    Ok(())
}

fn apply_v2_to_v3_migration(conn: &Connection) -> Result<(), StorageError> {
    conn.execute_batch(V2_TO_V3_MIGRATION_SQL)?;
    Ok(())
}

fn apply_v3_to_v4_migration(conn: &Connection) -> Result<(), StorageError> {
    ensure_column(conn, "chats", "custom_title", "TEXT")?;

    // Clear the old untitled English sentinel so untitled chats follow localized UI fallback
    // and remain eligible for automatic harness title generation.
    conn.execute("UPDATE chats SET title = '' WHERE title = 'New Chat'", [])?;
    Ok(())
}

fn apply_v4_to_v5_migration(conn: &Connection) -> Result<(), StorageError> {
    if has_column(conn, "remote_host_config", "config_json")? {
        return Ok(());
    }

    ensure_column(
        conn,
        "remote_host_config",
        "lan_announce",
        "INTEGER NOT NULL DEFAULT 1 CHECK (lan_announce IN (0, 1))",
    )
}

fn apply_v5_to_v6_migration(conn: &Connection) -> Result<(), StorageError> {
    if !has_column(conn, "remote_host_config", "config_json")? {
        // Extend remote_host_config with Web Remote settings and persisted WebTransport ECDSA certs.
        let new_columns = [
            ("lan_wss_urls_json", "TEXT NOT NULL DEFAULT '[]'"),
            ("web_app_url", "TEXT"),
            ("wt_cert_current_der", "BLOB"),
            ("wt_cert_current_key_enc", "BLOB"),
            ("wt_cert_current_expires_ms", "INTEGER"),
            ("wt_cert_next_der", "BLOB"),
            ("wt_cert_next_key_enc", "BLOB"),
            ("wt_cert_next_expires_ms", "INTEGER"),
        ];

        for (col, def) in new_columns {
            ensure_column(conn, "remote_host_config", col, def)?;
        }
    }

    // Rebuild remote_paired_devices to expand the platform CHECK constraint with 'web'.
    conn.execute_batch(
        "CREATE TABLE remote_paired_devices_v6 (
           device_id        TEXT PRIMARY KEY,
           public_key_b64   TEXT NOT NULL UNIQUE,
           name             TEXT NOT NULL,
           platform         TEXT NOT NULL CHECK (platform IN ('ios', 'ipados', 'macos', 'windows', 'linux', 'web', 'other')),
           app_version      TEXT NOT NULL DEFAULT '',
           paired_at_ms     INTEGER NOT NULL,
           last_seen_at_ms  INTEGER NOT NULL,
           last_hello_ms    INTEGER NOT NULL DEFAULT 0,
           push_endpoint    TEXT,
           push_token       TEXT,
           push_environment TEXT CHECK (push_environment IS NULL OR push_environment IN ('sandbox', 'production')),
           push_key_enc     BLOB,
           push_kinds_json  TEXT NOT NULL DEFAULT '[]'
         );
         INSERT INTO remote_paired_devices_v6 (
           device_id, public_key_b64, name, platform, app_version,
           paired_at_ms, last_seen_at_ms, last_hello_ms,
           push_endpoint, push_token, push_environment, push_key_enc, push_kinds_json
         )
         SELECT
           device_id, public_key_b64, name, platform, app_version,
           paired_at_ms, last_seen_at_ms, last_hello_ms,
           push_endpoint, push_token, push_environment, push_key_enc, push_kinds_json
         FROM remote_paired_devices;
         DROP TABLE remote_paired_devices;
         ALTER TABLE remote_paired_devices_v6 RENAME TO remote_paired_devices;
         CREATE INDEX idx_remote_devices_last_seen
           ON remote_paired_devices(last_seen_at_ms DESC, paired_at_ms DESC);",
    )?;

    Ok(())
}

fn apply_v6_to_v7_migration(conn: &Connection) -> Result<(), StorageError> {
    ensure_column(
        conn,
        "workspaces",
        "temporary",
        "INTEGER NOT NULL DEFAULT 0 CHECK (temporary IN (0, 1))",
    )
}

fn apply_v7_to_v8_migration(conn: &Connection) -> Result<(), StorageError> {
    conn.execute_batch(V7_TO_V8_MIGRATION_SQL)?;
    seed_backfill_flag(conn, SEARCH_INDEX_BACKFILL_STATE_KEY)
}

fn apply_v8_to_v9_migration(conn: &Connection) -> Result<(), StorageError> {
    ensure_column(
        conn,
        "workspaces",
        "pinned",
        "INTEGER NOT NULL DEFAULT 0 CHECK (pinned IN (0, 1))",
    )?;

    ensure_column(
        conn,
        "chats",
        "pinned",
        "INTEGER NOT NULL DEFAULT 0 CHECK (pinned IN (0, 1))",
    )?;

    conn.execute_batch(
        "DROP INDEX IF EXISTS idx_workspaces_sort;
         CREATE INDEX idx_workspaces_sort
           ON workspaces(pinned DESC, sort_order ASC, created_at_ms ASC);
         DROP INDEX IF EXISTS idx_chats_ws_lifecycle_order;
         CREATE INDEX idx_chats_ws_lifecycle_order
           ON chats(workspace_id, lifecycle, pinned DESC, tab_order ASC, updated_at_ms DESC);",
    )?;

    Ok(())
}

fn apply_v9_to_v10_migration(conn: &Connection) -> Result<(), StorageError> {
    ensure_column(conn, "chats", "last_activity_at_ms", "INTEGER")?;

    // Backfill existing chats that already have transcript items or came from external imports
    // so fresh empty chats remain NULL and omit active timestamps in sidebar tabs.
    conn.execute(
        "UPDATE chats
         SET last_activity_at_ms = COALESCE(
           NULLIF((SELECT MAX(t.created_at_ms) FROM transcript_items t WHERE t.chat_id = chats.chat_id), 0),
           updated_at_ms
         )
         WHERE last_activity_at_ms IS NULL
           AND (
             EXISTS (SELECT 1 FROM transcript_items t WHERE t.chat_id = chats.chat_id)
             OR backend_meta_json LIKE '%\"externalImport\":{%'
           )",
        [],
    )?;

    Ok(())
}

fn apply_v10_to_v11_migration(conn: &Connection) -> Result<(), StorageError> {
    if has_column(conn, "remote_host_config", "config_json")? {
        return Ok(());
    }

    ensure_column(conn, "remote_host_config", "relay_fallback_url", "TEXT")
}

fn apply_v11_to_v12_migration(conn: &Connection) -> Result<(), StorageError> {
    ensure_column(conn, "workspaces", "removed_at_ms", "INTEGER")
}

fn apply_v12_to_v13_migration(conn: &Connection) -> Result<(), StorageError> {
    ensure_column(
        conn,
        "workspaces",
        "workspace_type",
        "TEXT NOT NULL DEFAULT 'standard' CHECK (workspace_type IN ('standard', 'bot_home'))",
    )?;

    ensure_column(conn, "workspaces", "bot_id", "TEXT")?;

    conn.execute_batch(V12_TO_V13_BOT_TABLES_SQL)?;

    Ok(())
}

fn apply_v13_to_v14_migration(conn: &Connection) -> Result<(), StorageError> {
    conn.execute_batch(V13_TO_V14_RECAP_STATS_SQL)?;
    seed_backfill_flag(conn, RECAP_STATS_BACKFILL_STATE_KEY)
}

fn apply_v14_to_v15_migration(conn: &Connection) -> Result<(), StorageError> {
    migrate_background_tasks_to_v15(conn)?;
    migrate_remote_host_config_to_v15(conn)?;
    Ok(())
}

fn migrate_background_tasks_to_v15(conn: &Connection) -> Result<(), StorageError> {
    if has_column(conn, "chat_background_tasks", "payload_json")? {
        return Ok(());
    }

    let mut migrated = Vec::new();

    {
        let mut stmt = conn.prepare(
            "SELECT
               chat_id, task_id, group_id, turn, task_kind, label, command, cwd, status,
               exit_code, progress, summary, error, output_preview, output_file,
               resource_links_json, parent_tool_call_id, parent_subagent_id,
               started_at_ms, settled_at_ms, duration_ms, can_stop, has_output, updated_at_ms
             FROM chat_background_tasks",
        )?;
        let mut rows = stmt.query([])?;

        while let Some(row) = rows.next()? {
            let chat_id: String = row.get(0)?;
            let task_id: String = row.get(1)?;
            let links_json: Option<String> = row.get(15)?;
            let links: Vec<BackgroundTaskResourceLink> = links_json
                .as_deref()
                .and_then(|raw| serde_json::from_str(raw).ok())
                .unwrap_or_default();
            let started_at_ms = row.get::<_, i64>(18)?.max(0) as u64;
            let updated_at_ms: i64 = row.get(23)?;

            let task = BackgroundTask {
                task_id: BackgroundTaskId::from(task_id.clone()),
                group_id: row.get(2)?,
                turn: row.get::<_, i64>(3)?.max(0) as u32,
                task_type: BackgroundTaskType::parse(&row.get::<_, String>(4)?),
                label: row.get(5)?,
                command: row.get(6)?,
                cwd: row.get(7)?,
                status: BackgroundTaskStatus::parse(&row.get::<_, String>(8)?),
                exit_code: row
                    .get::<_, Option<i64>>(9)?
                    .and_then(|v| i32::try_from(v).ok()),
                progress: row.get(10)?,
                summary: row.get(11)?,
                error: row.get(12)?,
                output_preview: row.get(13)?,
                output_file: row.get(14)?,
                resource_links: (!links.is_empty()).then_some(links),
                parent_tool_call_id: row.get::<_, Option<String>>(16)?.map(ToolCallId::from),
                parent_subagent_id: row.get::<_, Option<String>>(17)?.map(SubagentId::from),
                started_at_ms,
                settled_at_ms: row.get::<_, Option<i64>>(19)?.map(|v| v.max(0) as u64),
                duration_ms: row.get::<_, Option<i64>>(20)?.map(|v| v.max(0) as u64),
                can_stop: Some(row.get::<_, i64>(21)? != 0),
                has_output: Some(row.get::<_, i64>(22)? != 0),
                is_daemon: None,
            };

            migrated.push((
                chat_id,
                task_id,
                started_at_ms as i64,
                serde_json::to_string(&task)?,
                updated_at_ms,
            ));
        }
    }

    conn.execute_batch(
        "CREATE TABLE chat_background_tasks_v15 (
           chat_id       TEXT NOT NULL REFERENCES chats(chat_id) ON DELETE CASCADE,
           task_id       TEXT NOT NULL,
           started_at_ms INTEGER NOT NULL,
           payload_json  TEXT NOT NULL,
           updated_at_ms INTEGER NOT NULL,
           PRIMARY KEY (chat_id, task_id)
         );",
    )?;

    {
        let mut insert = conn.prepare(
            "INSERT INTO chat_background_tasks_v15 (
               chat_id, task_id, started_at_ms, payload_json, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;

        for (chat_id, task_id, started_at_ms, payload_json, updated_at_ms) in migrated {
            insert.execute(params![
                chat_id,
                task_id,
                started_at_ms,
                payload_json,
                updated_at_ms
            ])?;
        }
    }

    conn.execute_batch(
        "DROP TABLE chat_background_tasks;
         ALTER TABLE chat_background_tasks_v15 RENAME TO chat_background_tasks;
         CREATE INDEX idx_chat_bg_tasks_order
           ON chat_background_tasks(chat_id, started_at_ms ASC, task_id ASC);",
    )?;

    Ok(())
}

fn migrate_remote_host_config_to_v15(conn: &Connection) -> Result<(), StorageError> {
    if has_column(conn, "remote_host_config", "config_json")? {
        return Ok(());
    }

    type LegacyRemoteRow = (
        String,
        Option<Vec<u8>>,
        Option<Vec<u8>>,
        Vec<u8>,
        Option<Vec<u8>>,
        Option<Vec<u8>>,
        i64,
    );

    let existing: Option<LegacyRemoteRow> = conn
        .prepare(
            "SELECT enabled, device_name, lan_enabled, lan_port, lan_announce,
                    lan_wss_urls_json, web_app_url, relay_url, relay_fallback_url,
                    relay_access_key_enc, relay_host_token_enc,
                    device_private_key_enc, device_public_key_b64,
                    wt_cert_current_der, wt_cert_current_key_enc, wt_cert_current_expires_ms,
                    wt_cert_next_der, wt_cert_next_key_enc, wt_cert_next_expires_ms,
                    updated_at_ms
             FROM remote_host_config
             WHERE id = 1",
        )?
        .query_row([], |row| {
            let lan_wss_json: String = row.get(5)?;
            let lan_wss_urls: Vec<String> = serde_json::from_str(&lan_wss_json).unwrap_or_default();

            let wt_cert_current = match (
                row.get::<_, Option<Vec<u8>>>(13)?,
                row.get::<_, Option<i64>>(15)?,
            ) {
                (Some(cert_der), Some(expires)) => Some(StoredWtCertPayload {
                    cert_der,
                    expires_at_ms: expires.max(0) as u64,
                }),
                _ => None,
            };

            let wt_cert_next = match (
                row.get::<_, Option<Vec<u8>>>(16)?,
                row.get::<_, Option<i64>>(18)?,
            ) {
                (Some(cert_der), Some(expires)) => Some(StoredWtCertPayload {
                    cert_der,
                    expires_at_ms: expires.max(0) as u64,
                }),
                _ => None,
            };

            let payload = RemoteHostConfigPayload {
                enabled: row.get::<_, i64>(0)? == 1,
                device_name: row.get(1)?,
                lan_enabled: row.get::<_, i64>(2)? == 1,
                lan_port: u16::try_from(row.get::<_, i64>(3)?).unwrap_or(47470),
                lan_announce: row.get::<_, i64>(4)? == 1,
                lan_wss_urls,
                web_app_url: row.get(6)?,
                relay_url: row.get(7)?,
                relay_fallback_url: row.get(8)?,
                device_public_key_b64: row.get(12)?,
                wt_cert_current,
                wt_cert_next,
            };
            let config_json = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string());

            Ok((
                config_json,
                row.get(9)?,
                row.get(10)?,
                row.get(11)?,
                row.get(14)?,
                row.get(17)?,
                row.get(19)?,
            ))
        })
        .optional()?;

    conn.execute_batch(
        "CREATE TABLE remote_host_config_v15 (
           id                      INTEGER PRIMARY KEY CHECK (id = 1),
           config_json             TEXT NOT NULL,
           relay_access_key_enc    BLOB,
           relay_host_token_enc    BLOB,
           device_private_key_enc  BLOB NOT NULL,
           wt_cert_current_key_enc BLOB,
           wt_cert_next_key_enc    BLOB,
           updated_at_ms           INTEGER NOT NULL
         );",
    )?;

    if let Some((
        config_json,
        relay_access_key_enc,
        relay_host_token_enc,
        device_private_key_enc,
        wt_cert_current_key_enc,
        wt_cert_next_key_enc,
        updated_at_ms,
    )) = existing
    {
        conn.execute(
            "INSERT INTO remote_host_config_v15 (
               id, config_json, relay_access_key_enc, relay_host_token_enc,
               device_private_key_enc, wt_cert_current_key_enc, wt_cert_next_key_enc,
               updated_at_ms
             ) VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                config_json,
                relay_access_key_enc,
                relay_host_token_enc,
                device_private_key_enc,
                wt_cert_current_key_enc,
                wt_cert_next_key_enc,
                updated_at_ms,
            ],
        )?;
    }

    conn.execute_batch(
        "DROP TABLE remote_host_config;
         ALTER TABLE remote_host_config_v15 RENAME TO remote_host_config;",
    )?;

    Ok(())
}
