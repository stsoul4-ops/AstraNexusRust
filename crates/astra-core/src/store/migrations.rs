use rusqlite::Connection;

use crate::error::CoreResult;

pub const CURRENT_SCHEMA_VERSION: u32 = 3;

const MIGRATION_V1_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS schema_meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS users (
    id                    TEXT PRIMARY KEY,
    username              TEXT NOT NULL,
    display_name          TEXT NOT NULL,
    role                  TEXT NOT NULL,
    avatar                TEXT,
    custom_avatar_url     TEXT,
    e2ee_public_key       TEXT,
    e2ee_public_keys_json TEXT,
    last_seen             INTEGER,
    raw_json              TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS channels (
    id                   TEXT PRIMARY KEY,
    name                 TEXT NOT NULL,
    kind                 TEXT NOT NULL,
    icon                 TEXT,
    owner_id             TEXT,
    sort_order           INTEGER NOT NULL DEFAULT 0,
    last_activity_ms     INTEGER NOT NULL DEFAULT 0,
    unread_count         INTEGER NOT NULL DEFAULT 0,
    unread_mentions_json TEXT NOT NULL DEFAULT '[]',
    settings_json        TEXT,
    raw_json             TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_channels_activity
    ON channels(kind, last_activity_ms DESC);

CREATE TABLE IF NOT EXISTS messages (
    id                 TEXT PRIMARY KEY,
    client_temp_id     TEXT,
    channel_id         TEXT NOT NULL,
    user_id            TEXT NOT NULL,
    timestamp          INTEGER NOT NULL,
    edited_at          INTEGER,
    text               TEXT NOT NULL,
    view_once          INTEGER NOT NULL DEFAULT 0,
    view_once_consumed INTEGER NOT NULL DEFAULT 0,
    expires_at         INTEGER,
    is_e2ee            INTEGER NOT NULL DEFAULT 0,
    raw_json           TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_messages_channel_ts
    ON messages(channel_id, timestamp DESC);

CREATE INDEX IF NOT EXISTS idx_messages_temp_id
    ON messages(client_temp_id);

CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
    message_id UNINDEXED,
    channel_id UNINDEXED,
    text,
    tokenize = 'unicode61'
);

CREATE TABLE IF NOT EXISTS outbox (
    client_temp_id TEXT PRIMARY KEY,
    channel_id     TEXT NOT NULL,
    text           TEXT NOT NULL,
    payload_json   TEXT NOT NULL,
    state          TEXT NOT NULL,
    retry_count    INTEGER NOT NULL DEFAULT 0,
    last_error     TEXT,
    created_at     INTEGER NOT NULL,
    updated_at     INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_outbox_created
    ON outbox(created_at ASC);

CREATE TABLE IF NOT EXISTS read_receipts (
    channel_id TEXT NOT NULL,
    user_id    TEXT NOT NULL,
    timestamp  INTEGER NOT NULL,
    PRIMARY KEY (channel_id, user_id)
);

CREATE TABLE IF NOT EXISTS drafts (
    channel_id  TEXT PRIMARY KEY,
    text        TEXT NOT NULL,
    reply_to_id TEXT,
    updated_at  INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS e2ee_peer_pins (
    my_user_id       TEXT NOT NULL,
    peer_user_id     TEXT NOT NULL,
    last_seen_pub    TEXT NOT NULL,
    verified_pub     TEXT,
    changed_from_pub TEXT,
    updated_at       INTEGER NOT NULL,
    PRIMARY KEY (my_user_id, peer_user_id)
);
"#;

const MIGRATION_V2_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS account_read_cursors (
    account_user_id      TEXT NOT NULL,
    channel_id           TEXT NOT NULL,
    last_read_at         INTEGER NOT NULL DEFAULT 0,
    last_read_message_id TEXT,
    PRIMARY KEY (account_user_id, channel_id)
);
"#;

const MIGRATION_V3_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS servers_cache (
    id         TEXT PRIMARY KEY,
    sort_order INTEGER NOT NULL DEFAULT 0,
    raw_json   TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS server_invites_cache (
    code      TEXT PRIMARY KEY,
    server_id TEXT NOT NULL,
    raw_json  TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_server_invites_cache_srv
    ON server_invites_cache(server_id);
"#;

/// Applies WAL pragmas and idempotent versioned schema migrations (`PRAGMA user_version`).
pub fn apply_migrations(conn: &Connection) -> CoreResult<()> {
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;
         PRAGMA secure_delete = ON;
         PRAGMA busy_timeout = 5000;",
    )?;

    let current: u32 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if current < 1 {
        conn.execute_batch(MIGRATION_V1_SQL)?;
    }
    if current < 2 {
        conn.execute_batch(MIGRATION_V2_SQL)?;
    }
    if current < 3 {
        conn.execute_batch(MIGRATION_V3_SQL)?;
    }
    if current < CURRENT_SCHEMA_VERSION {
        conn.pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION)?;
    }
    Ok(())
}
