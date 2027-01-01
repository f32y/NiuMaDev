use rusqlite::{Connection, OptionalExtension, params};

use crate::database::{RemoteHostConfigPayload, RowCursor, StoredWtCertPayload};
use crate::error::StorageError;

pub const CURRENT_SCHEMA_VERSION: u32 = 18;

pub const SEARCH_INDEX_BACKFILL_STATE_KEY: &str = "search_index_backfill_v1";
pub const RECAP_STATS_BACKFILL_STATE_KEY: &str = "recap_stats_backfill_v1";

type MigrationFn = fn(&Connection) -> Result<(), StorageError>;

struct TableSchema {
    name: &'static str,
    body_sql: &'static str,
    indexes_sql: &'static str,
}

impl TableSchema {
    fn create(&self, conn: &Connection) -> Result<(), StorageError> {
        conn.execute_batch(&format!(
            "CREATE TABLE {} ({});\n{}",
            self.name, self.body_sql, self.indexes_sql
        ))?;
        Ok(())
    }

    fn create_if_not_exists(&self, conn: &Connection) -> Result<(), StorageError> {
        if !has_table(conn, self.name)? {
            self.create(conn)?;
        }
        Ok(())
    }

    fn rebuild(
        &self,
        conn: &Connection,
        populate: impl FnOnce(&Connection, &str) -> Result<(), StorageError>,
    ) -> Result<(), StorageError> {
        let staging = format!("{}_rebuild", self.name);
        conn.execute_batch(&format!("CREATE TABLE {staging} ({});", self.body_sql))?;
        populate(conn, &staging)?;
        conn.execute_batch(&format!(
            "DROP TABLE {0}; ALTER TABLE {staging} RENAME TO {0};\n{1}",
            self.name, self.indexes_sql
        ))?;

        Ok(())
    }

    fn rebuild_sql_if_missing(
        &self,
        conn: &Connection,
        guard_col: &str,
        insert_select_sql: &str,
    ) -> Result<(), StorageError> {
        if has_column(conn, self.name, guard_col)? {
            return Ok(());
        }

        self.rebuild(conn, |conn, staging| {
            conn.execute_batch(&insert_select_sql.replace("{staging}", staging))?;
            Ok(())
        })
    }
}

struct MigrationStep {
    from_version: u32,
    target_version: u32,
    disable_foreign_keys: bool,
    apply: MigrationFn,
}

const fn step(
    from_version: u32,
    target_version: u32,
    disable_foreign_keys: bool,
    apply: MigrationFn,
) -> MigrationStep {
    MigrationStep {
        from_version,
        target_version,
        disable_foreign_keys,
        apply,
    }
}

struct MigratedRemoteHostRow {
    config_json: String,
    relay_access_key_enc: Option<Vec<u8>>,
    relay_host_token_enc: Option<Vec<u8>>,
    device_private_key_enc: Vec<u8>,
    wt_cert_current_key_enc: Option<Vec<u8>>,
    wt_cert_next_key_enc: Option<Vec<u8>>,
    updated_at_ms: i64,
}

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
    "remote_outbound_peers",
    "bots",
    "bot_items",
    "bot_item_events",
    "bot_automations",
    "bot_automation_runs",
    "bot_memory_history",
];

const EXTERNAL_CHAT_CACHE_SCHEMA: TableSchema = TableSchema {
    name: "external_chat_cache",
    body_sql: "
      file_path        TEXT PRIMARY KEY,
      source           TEXT NOT NULL CHECK (source IN ('antigravity', 'claude', 'codex', 'dsh', 'acp')),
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
      cached_at_ms     INTEGER NOT NULL",
    indexes_sql: "CREATE INDEX idx_external_cache_source
      ON external_chat_cache(source, updated_at_ms DESC);
    CREATE INDEX idx_external_cache_external
      ON external_chat_cache(provider_kind, external_chat_id);",
};

const PROVIDERS_SCHEMA: TableSchema = TableSchema {
    name: "providers",
    body_sql: "
      id            TEXT PRIMARY KEY,
      sort_order    INTEGER NOT NULL DEFAULT 0,
      payload_json  TEXT NOT NULL,
      updated_at_ms INTEGER NOT NULL",
    indexes_sql: "",
};

const WORKSPACES_SCHEMA: TableSchema = TableSchema {
    name: "workspaces",
    body_sql: "
      id                  TEXT PRIMARY KEY,
      root_path           TEXT NOT NULL,
      root_path_key       TEXT NOT NULL UNIQUE,
      default_provider_id TEXT REFERENCES providers(id) ON DELETE SET NULL,
      workspace_type      TEXT NOT NULL DEFAULT 'standard' CHECK (workspace_type IN ('standard', 'bot_home')),
      sort_order          INTEGER NOT NULL DEFAULT 0,
      removed_at_ms       INTEGER,
      payload_json        TEXT NOT NULL,
      updated_at_ms       INTEGER NOT NULL",
    indexes_sql: "CREATE INDEX idx_workspaces_sort
      ON workspaces(sort_order ASC, updated_at_ms ASC);",
};

const TERMINALS_SCHEMA: TableSchema = TableSchema {
    name: "terminals",
    body_sql: "
      id            TEXT PRIMARY KEY,
      workspace_id  TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
      chat_id       TEXT REFERENCES chats(chat_id) ON DELETE CASCADE,
      created_at_ms INTEGER NOT NULL,
      payload_json  TEXT NOT NULL,
      updated_at_ms INTEGER NOT NULL",
    indexes_sql: "CREATE UNIQUE INDEX idx_terminals_chat_drawer
      ON terminals(chat_id) WHERE chat_id IS NOT NULL;
    CREATE INDEX idx_terminals_workspace
      ON terminals(workspace_id, created_at_ms ASC);",
};

const CHAT_SUBAGENTS_SCHEMA: TableSchema = TableSchema {
    name: "chat_subagents",
    body_sql: "
      chat_id       TEXT NOT NULL REFERENCES chats(chat_id) ON DELETE CASCADE,
      subagent_id   TEXT NOT NULL,
      started_at_ms INTEGER NOT NULL,
      payload_json  TEXT NOT NULL,
      updated_at_ms INTEGER NOT NULL,
      PRIMARY KEY (chat_id, subagent_id)",
    indexes_sql: "CREATE INDEX idx_chat_subagents_order
      ON chat_subagents(chat_id, started_at_ms ASC, subagent_id ASC);",
};

const CHAT_BACKGROUND_TASKS_SCHEMA: TableSchema = TableSchema {
    name: "chat_background_tasks",
    body_sql: "
      chat_id       TEXT NOT NULL REFERENCES chats(chat_id) ON DELETE CASCADE,
      task_id       TEXT NOT NULL,
      started_at_ms INTEGER NOT NULL,
      payload_json  TEXT NOT NULL,
      updated_at_ms INTEGER NOT NULL,
      PRIMARY KEY (chat_id, task_id)",
    indexes_sql: "CREATE INDEX idx_chat_bg_tasks_order
      ON chat_background_tasks(chat_id, started_at_ms ASC, task_id ASC);",
};

const REMOTE_HOST_CONFIG_SCHEMA: TableSchema = TableSchema {
    name: "remote_host_config",
    body_sql: "
      id                      INTEGER PRIMARY KEY CHECK (id = 1),
      config_json             TEXT NOT NULL,
      relay_access_key_enc    BLOB,
      relay_host_token_enc    BLOB,
      device_private_key_enc  BLOB NOT NULL,
      wt_cert_current_key_enc BLOB,
      wt_cert_next_key_enc    BLOB,
      updated_at_ms           INTEGER NOT NULL",
    indexes_sql: "",
};

const REMOTE_PAIRED_DEVICES_SCHEMA: TableSchema = TableSchema {
    name: "remote_paired_devices",
    body_sql: "
      device_id       TEXT PRIMARY KEY,
      public_key_b64  TEXT NOT NULL UNIQUE,
      paired_at_ms    INTEGER NOT NULL,
      last_seen_at_ms INTEGER NOT NULL,
      last_hello_ms   INTEGER NOT NULL DEFAULT 0,
      push_key_enc    BLOB,
      payload_json    TEXT NOT NULL",
    indexes_sql: "CREATE INDEX idx_remote_devices_last_seen
      ON remote_paired_devices(last_seen_at_ms DESC, paired_at_ms DESC);",
};

const REMOTE_OUTBOUND_PEERS_SCHEMA: TableSchema = TableSchema {
    name: "remote_outbound_peers",
    body_sql: "
      host_id              TEXT PRIMARY KEY,
      host_public_key_b64  TEXT NOT NULL UNIQUE,
      paired_at_ms         INTEGER NOT NULL,
      last_connected_at_ms INTEGER NOT NULL,
      last_sent_hello_ms   INTEGER NOT NULL DEFAULT 0,
      relay_access_key_enc BLOB,
      payload_json         TEXT NOT NULL",
    indexes_sql: "CREATE INDEX idx_remote_outbound_peers_last_connected
      ON remote_outbound_peers(last_connected_at_ms DESC, paired_at_ms DESC);",
};

const BOTS_SCHEMA: TableSchema = TableSchema {
    name: "bots",
    body_sql: "
      id            TEXT PRIMARY KEY,
      slug          TEXT NOT NULL UNIQUE,
      workspace_id  TEXT NOT NULL UNIQUE REFERENCES workspaces(id) ON DELETE CASCADE,
      provider_id   TEXT NOT NULL REFERENCES providers(id) ON DELETE RESTRICT,
      home_chat_id  TEXT REFERENCES chats(chat_id) ON DELETE SET NULL,
      payload_json  TEXT NOT NULL,
      updated_at_ms INTEGER NOT NULL",
    indexes_sql: "",
};

const BOT_AUTOMATIONS_SCHEMA: TableSchema = TableSchema {
    name: "bot_automations",
    body_sql: "
      id             TEXT PRIMARY KEY,
      bot_id         TEXT NOT NULL REFERENCES bots(id) ON DELETE CASCADE,
      enabled        INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
      next_run_at_ms INTEGER,
      created_at_ms  INTEGER NOT NULL,
      payload_json   TEXT NOT NULL,
      updated_at_ms  INTEGER NOT NULL",
    indexes_sql: "CREATE INDEX idx_bot_automations_due
      ON bot_automations(enabled, next_run_at_ms ASC);
    CREATE INDEX idx_bot_automations_bot
      ON bot_automations(bot_id, created_at_ms DESC);",
};

const BOT_AUTOMATION_RUNS_SCHEMA: TableSchema = TableSchema {
    name: "bot_automation_runs",
    body_sql: "
      id            TEXT PRIMARY KEY,
      automation_id TEXT NOT NULL REFERENCES bot_automations(id) ON DELETE CASCADE,
      bot_id        TEXT NOT NULL REFERENCES bots(id) ON DELETE CASCADE,
      status        TEXT NOT NULL,
      chat_id       TEXT REFERENCES chats(chat_id) ON DELETE SET NULL,
      created_at_ms INTEGER NOT NULL,
      payload_json  TEXT NOT NULL",
    indexes_sql: "CREATE INDEX idx_bot_automation_runs_auto
      ON bot_automation_runs(automation_id, created_at_ms DESC);
    CREATE INDEX idx_bot_automation_runs_bot
      ON bot_automation_runs(bot_id, created_at_ms DESC);",
};

const V3_BASELINE_SCHEMA_SQL: &str = r#"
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

CREATE TABLE app_state (
  key             TEXT PRIMARY KEY,
  value_json      TEXT NOT NULL,
  updated_at_ms   INTEGER NOT NULL
);

CREATE TABLE external_chat_cache (
  file_path        TEXT PRIMARY KEY,
  source           TEXT NOT NULL CHECK (source IN ('antigravity', 'claude', 'codex', 'dsh', 'acp')),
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
"#;

const V12_TO_V13_BOT_TABLES_SQL: &str = r#"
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

const MIGRATIONS: &[MigrationStep] = &[
    step(1, 2, true, migrate_chat_subagents_to_v16),
    step(2, 3, false, |c| TERMINALS_SCHEMA.create_if_not_exists(c)),
    step(3, 4, false, apply_v3_to_v4_migration),
    step(4, 5, false, |c| {
        ensure_legacy_columns(
            c,
            "remote_host_config",
            "config_json",
            &[(
                "lan_announce",
                "INTEGER NOT NULL DEFAULT 1 CHECK (lan_announce IN (0, 1))",
            )],
        )
    }),
    step(5, 6, true, apply_v5_to_v6_migration),
    step(6, 7, false, |c| {
        ensure_legacy_columns(
            c,
            "workspaces",
            "payload_json",
            &[(
                "temporary",
                "INTEGER NOT NULL DEFAULT 0 CHECK (temporary IN (0, 1))",
            )],
        )
    }),
    step(7, 8, false, |c| {
        c.execute_batch(V7_TO_V8_MIGRATION_SQL)?;
        seed_backfill_flag(c, SEARCH_INDEX_BACKFILL_STATE_KEY)
    }),
    step(8, 9, false, apply_v8_to_v9_migration),
    step(9, 10, false, apply_v9_to_v10_migration),
    step(10, 11, false, |c| {
        ensure_legacy_columns(
            c,
            "remote_host_config",
            "config_json",
            &[("relay_fallback_url", "TEXT")],
        )
    }),
    step(11, 12, false, |c| {
        ensure_column(c, "workspaces", "removed_at_ms", "INTEGER")
    }),
    step(12, 13, false, apply_v12_to_v13_migration),
    step(13, 14, false, |c| {
        c.execute_batch(V13_TO_V14_RECAP_STATS_SQL)?;
        seed_backfill_flag(c, RECAP_STATS_BACKFILL_STATE_KEY)
    }),
    step(14, 15, true, apply_v14_to_v15_migration),
    step(15, 16, true, apply_v15_to_v16_migration),
    step(16, 17, false, apply_v16_to_v17_migration),
    step(17, 18, false, apply_v17_to_v18_migration),
];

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
        if row.get::<_, String>(1)? == column {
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

fn ensure_legacy_columns(
    conn: &Connection,
    table: &str,
    json_column: &str,
    columns: &[(&str, &str)],
) -> Result<(), StorageError> {
    if has_column(conn, table, json_column)? {
        return Ok(());
    }

    for (column, definition) in columns {
        ensure_column(conn, table, column, definition)?;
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
        if count_user_tables(conn)? > 0 {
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
    }

    let result = run_transaction(conn, |conn| {
        (step.apply)(conn)?;

        if step.disable_foreign_keys {
            verify_foreign_keys(conn)?;
        }

        conn.pragma_update(None, "user_version", i64::from(step.target_version))?;
        Ok(())
    });

    if step.disable_foreign_keys {
        let restore_fk = conn.pragma_update(None, "foreign_keys", "ON");
        result?;
        restore_fk?;
        return Ok(());
    }

    result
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
    for schema in [&PROVIDERS_SCHEMA, &WORKSPACES_SCHEMA] {
        schema.create(conn)?;
    }

    for sql in [
        V3_BASELINE_SCHEMA_SQL,
        V7_TO_V8_MIGRATION_SQL,
        V13_TO_V14_RECAP_STATS_SQL,
    ] {
        conn.execute_batch(sql)?;
    }

    for schema in [
        &TERMINALS_SCHEMA,
        &CHAT_SUBAGENTS_SCHEMA,
        &CHAT_BACKGROUND_TASKS_SCHEMA,
        &REMOTE_HOST_CONFIG_SCHEMA,
        &REMOTE_PAIRED_DEVICES_SCHEMA,
        &REMOTE_OUTBOUND_PEERS_SCHEMA,
        &BOTS_SCHEMA,
        &BOT_AUTOMATIONS_SCHEMA,
        &BOT_AUTOMATION_RUNS_SCHEMA,
    ] {
        schema.create(conn)?;
    }

    conn.execute_batch(V12_TO_V13_BOT_TABLES_SQL)?;
    conn.pragma_update(None, "user_version", i64::from(CURRENT_SCHEMA_VERSION))?;

    Ok(())
}

fn apply_v3_to_v4_migration(conn: &Connection) -> Result<(), StorageError> {
    ensure_column(conn, "chats", "custom_title", "TEXT")?;

    // Clear the old untitled English sentinel so untitled chats follow localized UI fallback
    // and remain eligible for automatic harness title generation.
    conn.execute("UPDATE chats SET title = '' WHERE title = 'New Chat'", [])?;
    Ok(())
}

fn apply_v5_to_v6_migration(conn: &Connection) -> Result<(), StorageError> {
    // Extend legacy remote_host_config with Web Remote settings and WebTransport ECDSA certs.
    ensure_legacy_columns(
        conn,
        "remote_host_config",
        "config_json",
        &[
            ("lan_wss_urls_json", "TEXT NOT NULL DEFAULT '[]'"),
            ("web_app_url", "TEXT"),
            ("wt_cert_current_der", "BLOB"),
            ("wt_cert_current_key_enc", "BLOB"),
            ("wt_cert_current_expires_ms", "INTEGER"),
            ("wt_cert_next_der", "BLOB"),
            ("wt_cert_next_key_enc", "BLOB"),
            ("wt_cert_next_expires_ms", "INTEGER"),
        ],
    )?;

    migrate_remote_paired_devices_to_v16(conn)
}

fn apply_v8_to_v9_migration(conn: &Connection) -> Result<(), StorageError> {
    let pinned_def = "INTEGER NOT NULL DEFAULT 0 CHECK (pinned IN (0, 1))";
    ensure_column(conn, "chats", "pinned", pinned_def)?;

    conn.execute_batch(
        "DROP INDEX IF EXISTS idx_chats_ws_lifecycle_order;
         CREATE INDEX idx_chats_ws_lifecycle_order
           ON chats(workspace_id, lifecycle, pinned DESC, tab_order ASC, updated_at_ms DESC);",
    )?;

    if !has_column(conn, "workspaces", "payload_json")? {
        ensure_column(conn, "workspaces", "pinned", pinned_def)?;
        conn.execute_batch(
            "DROP INDEX IF EXISTS idx_workspaces_sort;
             CREATE INDEX idx_workspaces_sort
               ON workspaces(pinned DESC, sort_order ASC, created_at_ms ASC);",
        )?;
    }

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

fn apply_v12_to_v13_migration(conn: &Connection) -> Result<(), StorageError> {
    ensure_column(
        conn,
        "workspaces",
        "workspace_type",
        "TEXT NOT NULL DEFAULT 'standard' CHECK (workspace_type IN ('standard', 'bot_home'))",
    )?;

    ensure_legacy_columns(conn, "workspaces", "payload_json", &[("bot_id", "TEXT")])?;

    for schema in [
        &BOTS_SCHEMA,
        &BOT_AUTOMATIONS_SCHEMA,
        &BOT_AUTOMATION_RUNS_SCHEMA,
    ] {
        schema.create_if_not_exists(conn)?;
    }

    conn.execute_batch(V12_TO_V13_BOT_TABLES_SQL)?;

    Ok(())
}

fn apply_v14_to_v15_migration(conn: &Connection) -> Result<(), StorageError> {
    CHAT_BACKGROUND_TASKS_SCHEMA.rebuild_sql_if_missing(
        conn,
        "payload_json",
        "INSERT INTO {staging} (chat_id, task_id, started_at_ms, payload_json, updated_at_ms)
         SELECT chat_id, task_id, MAX(started_at_ms, 0), json_object(
           'taskId', task_id, 'groupId', group_id, 'turn', MAX(turn, 0),
           'taskType', CASE lower(task_kind)
             WHEN 'command' THEN 'command' WHEN 'workflow' THEN 'workflow'
             WHEN 'monitor' THEN 'monitor' ELSE 'unknown' END,
           'label', label, 'command', command, 'cwd', cwd,
           'status', CASE lower(status)
             WHEN 'pending' THEN 'pending' WHEN 'running' THEN 'running'
             WHEN 'stopping' THEN 'stopping' WHEN 'completed' THEN 'completed'
             WHEN 'failed' THEN 'failed' WHEN 'stopped' THEN 'stopped' ELSE 'unknown' END,
           'startedAtMs', MAX(started_at_ms, 0),
           'settledAtMs', iif(settled_at_ms IS NOT NULL, MAX(settled_at_ms, 0), NULL),
           'durationMs', iif(duration_ms IS NOT NULL, MAX(duration_ms, 0), NULL),
           'exitCode', exit_code, 'progress', progress, 'summary', summary, 'error', error,
           'outputPreview', output_preview, 'outputFile', output_file,
           'resourceLinks', iif(resource_links_json IS NOT NULL AND json_valid(resource_links_json)
             AND json_array_length(resource_links_json) > 0, json(resource_links_json), NULL),
           'parentToolCallId', NULLIF(parent_tool_call_id, ''),
           'parentSubagentId', NULLIF(parent_subagent_id, ''),
           'canStop', iif(can_stop != 0, json('true'), json('false')),
           'hasOutput', iif(has_output != 0, json('true'), json('false'))
         ), updated_at_ms
         FROM chat_background_tasks;",
    )?;

    migrate_remote_host_config_to_v15(conn)
}

fn decode_legacy_wt_cert(
    cert_der: Option<Vec<u8>>,
    expires: Option<i64>,
) -> Option<StoredWtCertPayload> {
    Some(StoredWtCertPayload {
        cert_der: cert_der?,
        expires_at_ms: expires?.max(0) as u64,
    })
}

fn migrate_remote_host_config_to_v15(conn: &Connection) -> Result<(), StorageError> {
    if has_column(conn, "remote_host_config", "config_json")? {
        return Ok(());
    }

    let existing: Option<MigratedRemoteHostRow> = conn
        .prepare(
            "SELECT enabled, device_name, lan_enabled, lan_port, lan_announce,
                    lan_wss_urls_json, web_app_url, relay_url, relay_fallback_url,
                    relay_access_key_enc, relay_host_token_enc,
                    device_private_key_enc, device_public_key_b64,
                    wt_cert_current_der, wt_cert_current_key_enc, wt_cert_current_expires_ms,
                    wt_cert_next_der, wt_cert_next_key_enc, wt_cert_next_expires_ms,
                    updated_at_ms
             FROM remote_host_config WHERE id = 1",
        )?
        .query_row([], |row| {
            let mut c = RowCursor::new(row);
            let (enabled, device_name, lan_enabled) =
                (c.bool_eq_one()?, c.text()?, c.bool_eq_one()?);
            let lan_port = u16::try_from(c.next::<i64>()?).unwrap_or(47470);
            let lan_announce = c.bool_eq_one()?;
            let lan_wss_urls = c.string_array("remote_host_config.lan_wss_urls_json")?;

            let (web_app_url, relay_url, relay_fallback_url) =
                (c.opt_text()?, c.opt_text()?, c.opt_text()?);
            let (relay_access_key_enc, relay_host_token_enc, device_private_key_enc) =
                (c.next()?, c.next()?, c.next()?);
            let device_public_key_b64 = c.text()?;
            let (cur_der, wt_cert_current_key_enc, cur_exp) = (c.next()?, c.next()?, c.next()?);
            let (next_der, wt_cert_next_key_enc, next_exp) = (c.next()?, c.next()?, c.next()?);
            let updated_at_ms = c.next()?;

            let payload = RemoteHostConfigPayload {
                enabled,
                device_name,
                lan_enabled,
                lan_port,
                lan_announce,
                lan_wss_urls,
                web_app_url,
                relay_url,
                relay_fallback_url,
                device_public_key_b64,
                wt_cert_current: decode_legacy_wt_cert(cur_der, cur_exp),
                wt_cert_next: decode_legacy_wt_cert(next_der, next_exp),
            };

            Ok(MigratedRemoteHostRow {
                config_json: serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string()),
                relay_access_key_enc,
                relay_host_token_enc,
                device_private_key_enc,
                wt_cert_current_key_enc,
                wt_cert_next_key_enc,
                updated_at_ms,
            })
        })
        .optional()?;

    REMOTE_HOST_CONFIG_SCHEMA.rebuild(conn, |conn, staging| {
        if let Some(row) = existing {
            conn.execute(
                &format!(
                    "INSERT INTO {staging} (
                       id, config_json, relay_access_key_enc, relay_host_token_enc,
                       device_private_key_enc, wt_cert_current_key_enc, wt_cert_next_key_enc,
                       updated_at_ms
                     ) VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7)"
                ),
                params![
                    row.config_json,
                    row.relay_access_key_enc,
                    row.relay_host_token_enc,
                    row.device_private_key_enc,
                    row.wt_cert_current_key_enc,
                    row.wt_cert_next_key_enc,
                    row.updated_at_ms,
                ],
            )?;
        }

        Ok(())
    })
}

fn migrate_chat_subagents_to_v16(conn: &Connection) -> Result<(), StorageError> {
    if has_column(conn, "chat_subagents", "payload_json")? {
        return Ok(());
    }

    let (tool_expr, err_expr, bg_expr) = if has_column(conn, "chat_subagents", "tool_count")? {
        ("tool_count", "error", "is_background")
    } else {
        ("NULL", "NULL", "0")
    };

    let sql = format!(
        "INSERT INTO {{staging}} (chat_id, subagent_id, started_at_ms, payload_json, updated_at_ms)
         SELECT chat_id, subagent_id, started_at_ms, json_object(
           'subagentId', subagent_id, 'parentSubagentId', NULLIF(parent_subagent_id, ''),
           'turn', MAX(turn, 0), 'label', label, 'agentType', NULLIF(agent_type, ''),
           'model', NULLIF(model, ''), 'effort', NULLIF(effort, ''),
           'status', CASE lower(status)
             WHEN 'pending' THEN 'pending' WHEN 'running' THEN 'running'
             WHEN 'idle' THEN 'idle' WHEN 'completed' THEN 'completed'
             WHEN 'failed' THEN 'failed' WHEN 'stopped' THEN 'stopped' ELSE 'unknown' END,
           'startedAtMs', MAX(started_at_ms, 0),
           'settledAtMs', iif(settled_at_ms IS NOT NULL, MAX(settled_at_ms, 0), NULL),
           'tokens', iif(tokens IS NOT NULL, MAX(tokens, 0), NULL),
           'toolCount', iif({tool_expr} IS NOT NULL, MAX({tool_expr}, 0), NULL),
           'lastMessage', last_message, 'error', {err_expr},
           'isBackground', iif({bg_expr} != 0, json('true'), json('false')),
           'canStop', iif(can_stop != 0, json('true'), json('false')),
           'hasTranscript', iif(has_transcript != 0, json('true'), json('false'))
         ), updated_at_ms
         FROM chat_subagents;"
    );

    CHAT_SUBAGENTS_SCHEMA.rebuild_sql_if_missing(conn, "payload_json", &sql)
}

fn migrate_remote_paired_devices_to_v16(conn: &Connection) -> Result<(), StorageError> {
    REMOTE_PAIRED_DEVICES_SCHEMA.rebuild_sql_if_missing(
        conn,
        "payload_json",
        "INSERT INTO {staging} (
           device_id, public_key_b64, paired_at_ms, last_seen_at_ms,
           last_hello_ms, push_key_enc, payload_json
         )
         SELECT device_id, public_key_b64, paired_at_ms, last_seen_at_ms,
           last_hello_ms, push_key_enc, json_object(
             'deviceId', device_id, 'publicKeyB64', public_key_b64, 'name', name,
             'platform', CASE platform
               WHEN 'ios' THEN 'ios' WHEN 'ipados' THEN 'ipados' WHEN 'macos' THEN 'macos'
               WHEN 'windows' THEN 'windows' WHEN 'linux' THEN 'linux' WHEN 'web' THEN 'web'
               ELSE 'other' END,
             'appVersion', app_version, 'pairedAtMs', MAX(paired_at_ms, 0),
             'lastSeenAtMs', MAX(last_seen_at_ms, 0), 'lastHelloMs', MAX(last_hello_ms, 0),
             'pushEndpoint', push_endpoint, 'pushToken', push_token,
             'pushEnvironment', CASE push_environment
               WHEN 'sandbox' THEN 'sandbox' WHEN 'production' THEN 'production' END,
             'pushTypes', iif(json_valid(push_kinds_json), json(push_kinds_json), json('[]'))
           )
         FROM remote_paired_devices;",
    )
}

fn apply_v15_to_v16_migration(conn: &Connection) -> Result<(), StorageError> {
    PROVIDERS_SCHEMA.rebuild_sql_if_missing(
        conn,
        "payload_json",
        "INSERT INTO {staging} (id, sort_order, payload_json, updated_at_ms)
         SELECT id, sort_order, json_object(
           'id', id, 'name', name, 'icon', icon, 'accentColor', accent_color,
           'enabled', iif(enabled = 1, json('true'), json('false')),
           'isBuiltin', iif(is_builtin = 1, json('true'), json('false')),
           'driver', kind,
           'config', iif(json_valid(options_json), json(options_json), json('{}')),
           'env', iif(json_valid(env_json), json(env_json), json('[]')),
           'models', iif(models_json IS NOT NULL AND json_valid(models_json), json(models_json), NULL),
           'promptCacheTtl', iif(cache_ttl_json IS NOT NULL AND json_valid(cache_ttl_json), json(cache_ttl_json), NULL),
           'sortOrder', MAX(sort_order, 0)
         ), updated_at_ms
         FROM providers;",
    )?;

    WORKSPACES_SCHEMA.rebuild_sql_if_missing(
        conn,
        "payload_json",
        "INSERT INTO {staging} (
           id, root_path, root_path_key, default_provider_id, workspace_type,
           sort_order, removed_at_ms, payload_json, updated_at_ms
         )
         SELECT id, root_path, root_path_key, NULLIF(default_provider_id, ''), workspace_type,
           sort_order, removed_at_ms, json_object(
             'id', id, 'name', name, 'rootPath', root_path,
             'additionalDirs', iif(json_valid(additional_dirs_json), json(additional_dirs_json), json('[]')),
             'trustPolicy', trust_policy, 'defaultProviderId', NULLIF(default_provider_id, ''),
             'workspaceType', workspace_type, 'botId', NULLIF(bot_id, ''),
             'temporary', iif(temporary != 0, json('true'), json('false')),
             'pinned', iif(pinned != 0, json('true'), json('false')),
             'createdAtMs', MAX(created_at_ms, 0), 'updatedAtMs', MAX(updated_at_ms, 0)
           ), updated_at_ms
         FROM workspaces;",
    )?;

    TERMINALS_SCHEMA.rebuild_sql_if_missing(
        conn,
        "payload_json",
        "INSERT INTO {staging} (id, workspace_id, chat_id, created_at_ms, payload_json, updated_at_ms)
         SELECT id, workspace_id, NULLIF(chat_id, ''), created_at_ms, json_object(
           'id', id, 'workspaceId', workspace_id,
           'placement', iif(chat_id IS NOT NULL AND chat_id != '',
             json_object('kind', 'chatDrawer', 'chat_id', chat_id,
               'open', iif(drawer_open = 1, json('true'), json('false'))),
             json_object('kind', 'workspaceTab')),
           'profileId', NULLIF(profile_id, ''), 'cwd', cwd, 'shell', shell,
           'title', title, 'customTitle', custom_title,
           'hibernated', iif(hibernated = 1, json('true'), json('false')),
           'createdAtMs', MAX(created_at_ms, 0), 'updatedAtMs', MAX(updated_at_ms, 0)
         ), updated_at_ms
         FROM terminals;",
    )?;

    migrate_chat_subagents_to_v16(conn)?;
    migrate_remote_paired_devices_to_v16(conn)?;

    BOTS_SCHEMA.rebuild_sql_if_missing(
        conn,
        "payload_json",
        "INSERT INTO {staging} (
           id, slug, workspace_id, provider_id, home_chat_id, payload_json, updated_at_ms
         )
         SELECT id, slug, workspace_id, provider_id, NULLIF(home_chat_id, ''), json_object(
           'id', id, 'name', name, 'slug', slug,
           'workspaceId', workspace_id, 'providerId', provider_id,
           'modelOverride', NULLIF(model_override, ''),
           'thoughtLevelOverride', NULLIF(thought_level_override, ''),
           'permissionMode', NULLIF(permission_mode, ''),
           'avatarEmoji', NULLIF(avatar_emoji, ''), 'avatarColor', NULLIF(avatar_color, ''),
           'homeChatId', NULLIF(home_chat_id, ''),
           'firstRun', iif(first_run != 0, json('true'), json('false')),
           'paused', iif(paused != 0, json('true'), json('false')),
           'sortOrder', sort_order,
           'config', iif(json_valid(config_json), json(config_json), json('{}')),
           'createdAtMs', MAX(created_at_ms, 0), 'updatedAtMs', MAX(updated_at_ms, 0)
         ), updated_at_ms
         FROM bots;",
    )?;

    BOT_AUTOMATIONS_SCHEMA.rebuild_sql_if_missing(
        conn,
        "payload_json",
        "INSERT INTO {staging} (
           id, bot_id, enabled, next_run_at_ms, created_at_ms, payload_json, updated_at_ms
         )
         SELECT id, bot_id, enabled, next_run_at_ms, created_at_ms, json_object(
           'id', id, 'botId', bot_id, 'name', name, 'prompt', prompt,
           'schedule', iif(json_valid(schedule_json), json(schedule_json),
             json('{\"type\":\"cron\",\"expression\":\"\"}')),
           'timezone', NULLIF(timezone, ''),
           'targetMode', iif(json_valid(target_mode_json), json(target_mode_json),
             json('{\"type\":\"newChat\"}')),
           'precheck', iif(precheck_json IS NOT NULL AND json_valid(precheck_json), json(precheck_json), NULL),
           'enabled', iif(enabled != 0, json('true'), json('false')),
           'once', iif(once != 0, json('true'), json('false')),
           'missedRunGraceMs', MAX(missed_run_grace_ms, 0),
           'nextRunAtMs', iif(next_run_at_ms IS NOT NULL, MAX(next_run_at_ms, 0), NULL),
           'lastRunAtMs', iif(last_run_at_ms IS NOT NULL, MAX(last_run_at_ms, 0), NULL),
           'createdAtMs', MAX(created_at_ms, 0), 'updatedAtMs', MAX(updated_at_ms, 0)
         ), updated_at_ms
         FROM bot_automations;",
    )?;

    BOT_AUTOMATION_RUNS_SCHEMA.rebuild_sql_if_missing(
        conn,
        "payload_json",
        "INSERT INTO {staging} (
           id, automation_id, bot_id, status, chat_id, created_at_ms, payload_json
         )
         SELECT id, automation_id, bot_id, status, NULLIF(chat_id, ''), created_at_ms, json_object(
           'id', id, 'automationId', automation_id, 'botId', bot_id,
           'triggerType', CASE trigger_type
             WHEN 'manual' THEN 'manual' WHEN 'catch_up' THEN 'catch_up' ELSE 'scheduled' END,
           'status', CASE status
             WHEN 'prechecking' THEN 'prechecking' WHEN 'skipped_precheck' THEN 'skipped_precheck'
             WHEN 'running' THEN 'running' WHEN 'succeeded' THEN 'succeeded'
             WHEN 'failed' THEN 'failed' WHEN 'cancelled' THEN 'cancelled'
             WHEN 'skipped_unavailable' THEN 'skipped_unavailable' ELSE 'pending' END,
           'scheduledForMs', MAX(scheduled_for_ms, 0),
           'startedAtMs', iif(started_at_ms IS NOT NULL, MAX(started_at_ms, 0), NULL),
           'finishedAtMs', iif(finished_at_ms IS NOT NULL, MAX(finished_at_ms, 0), NULL),
           'chatId', NULLIF(chat_id, ''),
           'precheck', iif(precheck_json IS NOT NULL AND json_valid(precheck_json), json(precheck_json), NULL),
           'summaryText', summary_text, 'errorText', error_text,
           'createdAtMs', MAX(created_at_ms, 0)
         )
         FROM bot_automation_runs;",
    )
}

fn apply_v16_to_v17_migration(conn: &Connection) -> Result<(), StorageError> {
    if !has_table(conn, "external_chat_cache")? {
        return EXTERNAL_CHAT_CACHE_SCHEMA.create(conn);
    }

    EXTERNAL_CHAT_CACHE_SCHEMA.rebuild(conn, |conn, staging| {
        conn.execute_batch(&format!(
            "INSERT INTO {staging} (
               file_path, source, provider_kind, external_chat_id, mtime_ms, size_bytes,
               cwd, title, preview_snippet, message_count, created_at_ms, updated_at_ms,
               skipped, cached_at_ms
             )
             SELECT
               file_path, source, provider_kind, external_chat_id, mtime_ms, size_bytes,
               cwd, title, preview_snippet, message_count, created_at_ms, updated_at_ms,
               skipped, cached_at_ms
             FROM external_chat_cache;"
        ))?;

        Ok(())
    })
}

fn apply_v17_to_v18_migration(conn: &Connection) -> Result<(), StorageError> {
    REMOTE_OUTBOUND_PEERS_SCHEMA.create_if_not_exists(conn)
}
