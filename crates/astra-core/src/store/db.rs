use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension, params};

use crate::error::{CoreError, CoreResult};
use crate::models::{
    ChannelSettingsRecord, CloudDraftRecord, NexusChannel, NexusMessage, NexusServer, NexusUser,
    OutboxItem, OutboxState, ServerInvite, canonicalize_channel_id,
};
use crate::store::migrations::apply_migrations;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerKeyPinStatus {
    pub key_changed: bool,
    pub verified: bool,
    pub previous_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredReadCursor {
    pub channel_id: String,
    pub last_read_at: i64,
    pub last_read_message_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct StoredChannelRow {
    pub channel: NexusChannel,
    pub sort_order: i64,
    pub last_activity_ms: i64,
    pub unread_count: u32,
    pub unread_mentions: Vec<String>,
    pub settings: Option<ChannelSettingsRecord>,
}

/// Thread-safe ACID SQLite WAL + FTS5 local cache & outbox store (`rusqlite` bundled).
/// Replaces legacy flat JSON snapshots + IndexedDB + localStorage across all platforms.
#[derive(Clone)]
pub struct LocalStore {
    conn: Arc<Mutex<Option<Connection>>>,
}

impl LocalStore {
    pub fn open(path: impl AsRef<Path>) -> CoreResult<Self> {
        if let Some(parent) = path.as_ref().parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = std::fs::create_dir_all(parent);
        }
        let conn = Connection::open(path)?;
        apply_migrations(&conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(Some(conn))),
        })
    }

    pub fn open_in_memory() -> CoreResult<Self> {
        let conn = Connection::open_in_memory()?;
        apply_migrations(&conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(Some(conn))),
        })
    }

    fn with_conn<T>(&self, f: impl FnOnce(&mut Connection) -> CoreResult<T>) -> CoreResult<T> {
        let mut guard = self.conn.lock();
        let conn = guard
            .as_mut()
            .ok_or_else(|| CoreError::Storage("local SQLite store is closed".to_string()))?;
        f(conn)
    }

    /// Flushes WAL (`PRAGMA wal_checkpoint(TRUNCATE)`) and immediately closes the underlying
    /// SQLite connection so updater/installer processes never encounter locked DB/WAL handles.
    pub fn checkpoint_and_close(&self) {
        if let Some(conn) = self.conn.lock().take() {
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
            let _ = conn.close();
        }
    }

    pub fn is_closed(&self) -> bool {
        self.conn.lock().is_none()
    }

    pub fn schema_version(&self) -> CoreResult<u32> {
        self.with_conn(|conn| {
            let v: u32 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
            Ok(v)
        })
    }

    // --- schema_meta ---

    pub fn get_meta(&self, key: &str) -> CoreResult<Option<String>> {
        self.with_conn(|conn| {
            let val = conn
                .query_row(
                    "SELECT value FROM schema_meta WHERE key = ?1",
                    params![key],
                    |r| r.get(0),
                )
                .optional()?;
            Ok(val)
        })
    }

    pub fn set_meta(&self, key: &str, value: &str) -> CoreResult<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO schema_meta(key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![key, value],
            )?;
            Ok(())
        })
    }

    // --- users ---

    pub fn upsert_users(&self, users: &[NexusUser]) -> CoreResult<()> {
        self.with_conn(|conn| {
            let tx = conn.transaction()?;
            {
                let mut stmt = tx.prepare(
                    "INSERT INTO users (
                        id, username, display_name, role, avatar, custom_avatar_url,
                        e2ee_public_key, e2ee_public_keys_json, last_seen, raw_json
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                     ON CONFLICT(id) DO UPDATE SET
                        username = excluded.username,
                        display_name = excluded.display_name,
                        role = excluded.role,
                        avatar = excluded.avatar,
                        custom_avatar_url = excluded.custom_avatar_url,
                        e2ee_public_key = excluded.e2ee_public_key,
                        e2ee_public_keys_json = excluded.e2ee_public_keys_json,
                        last_seen = COALESCE(excluded.last_seen, users.last_seen),
                        raw_json = excluded.raw_json",
                )?;
                for u in users {
                    let keys_json = serde_json::to_string(&u.e2ee_public_keys)?;
                    let raw_json = serde_json::to_string(u)?;
                    stmt.execute(params![
                        u.id,
                        u.username,
                        u.display_name,
                        u.role,
                        u.avatar,
                        u.custom_avatar_url,
                        u.e2ee_public_key,
                        keys_json,
                        u.last_seen,
                        raw_json,
                    ])?;
                }
            }
            tx.commit()?;
            Ok(())
        })
    }

    pub fn list_users(&self) -> CoreResult<Vec<NexusUser>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT raw_json FROM users ORDER BY display_name ASC")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            let mut out = Vec::new();
            for row in rows {
                let raw = row?;
                if let Ok(u) = serde_json::from_str::<NexusUser>(&raw) {
                    out.push(u);
                }
            }
            Ok(out)
        })
    }

    // --- servers_cache & server_invites_cache ---

    pub fn replace_servers(&self, servers: &[NexusServer]) -> CoreResult<()> {
        self.with_conn(|conn| {
            let tx = conn.transaction()?;
            tx.execute("DELETE FROM servers_cache", [])?;
            {
                let mut stmt = tx.prepare(
                    "INSERT INTO servers_cache(id, sort_order, raw_json) VALUES (?1, ?2, ?3)",
                )?;
                for (idx, srv) in servers.iter().enumerate() {
                    if srv.id.trim().is_empty() {
                        continue;
                    }
                    let raw = serde_json::to_string(srv)?;
                    stmt.execute(params![srv.id.trim(), idx as i64, raw])?;
                }
            }
            tx.commit()?;
            Ok(())
        })
    }

    pub fn upsert_server(&self, server: &NexusServer) -> CoreResult<()> {
        if server.id.trim().is_empty() {
            return Ok(());
        }
        self.with_conn(|conn| {
            let next_order: i64 = conn
                .query_row(
                    "SELECT COALESCE((SELECT sort_order FROM servers_cache WHERE id = ?1), COALESCE(MAX(sort_order) + 1, 0)) FROM servers_cache",
                    params![server.id.trim()],
                    |r| r.get(0),
                )
                .unwrap_or(0);
            let raw = serde_json::to_string(server)?;
            conn.execute(
                "INSERT INTO servers_cache(id, sort_order, raw_json) VALUES (?1, ?2, ?3)
                 ON CONFLICT(id) DO UPDATE SET raw_json = excluded.raw_json",
                params![server.id.trim(), next_order, raw],
            )?;
            Ok(())
        })
    }

    pub fn delete_server(&self, server_id: &str) -> CoreResult<()> {
        let clean = server_id.trim();
        if clean.is_empty() {
            return Ok(());
        }
        self.with_conn(|conn| {
            conn.execute("DELETE FROM servers_cache WHERE id = ?1", params![clean])?;
            conn.execute(
                "DELETE FROM server_invites_cache WHERE server_id = ?1",
                params![clean],
            )?;
            Ok(())
        })
    }

    pub fn list_servers(&self) -> CoreResult<Vec<NexusServer>> {
        self.with_conn(|conn| {
            let mut stmt =
                conn.prepare("SELECT raw_json FROM servers_cache ORDER BY sort_order ASC")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            let mut out = Vec::new();
            for row in rows {
                let raw = row?;
                if let Ok(srv) = serde_json::from_str::<NexusServer>(&raw) {
                    out.push(srv);
                }
            }
            Ok(out)
        })
    }

    pub fn replace_server_invites(
        &self,
        server_id: &str,
        invites: &[ServerInvite],
    ) -> CoreResult<()> {
        let clean = server_id.trim();
        if clean.is_empty() {
            return Ok(());
        }
        self.with_conn(|conn| {
            let tx = conn.transaction()?;
            tx.execute(
                "DELETE FROM server_invites_cache WHERE server_id = ?1",
                params![clean],
            )?;
            {
                let mut stmt = tx.prepare(
                    "INSERT INTO server_invites_cache(code, server_id, raw_json) VALUES (?1, ?2, ?3)",
                )?;
                for inv in invites {
                    if inv.code.trim().is_empty() {
                        continue;
                    }
                    let raw = serde_json::to_string(inv)?;
                    stmt.execute(params![inv.code.trim(), clean, raw])?;
                }
            }
            tx.commit()?;
            Ok(())
        })
    }

    pub fn list_server_invites(&self, server_id: &str) -> CoreResult<Vec<ServerInvite>> {
        let clean = server_id.trim();
        if clean.is_empty() {
            return Ok(Vec::new());
        }
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT raw_json FROM server_invites_cache WHERE server_id = ?1 ORDER BY code ASC",
            )?;
            let rows = stmt.query_map(params![clean], |r| r.get::<_, String>(0))?;
            let mut out = Vec::new();
            for row in rows {
                let raw = row?;
                if let Ok(inv) = serde_json::from_str::<ServerInvite>(&raw) {
                    out.push(inv);
                }
            }
            Ok(out)
        })
    }

    // --- channels ---

    pub fn upsert_channels(&self, channels: &[NexusChannel]) -> CoreResult<()> {
        self.with_conn(|conn| {
            let tx = conn.transaction()?;
            {
                let mut stmt = tx.prepare(
                    "INSERT INTO channels (
                        id, name, kind, icon, owner_id, sort_order, raw_json
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                     ON CONFLICT(id) DO UPDATE SET
                        name = excluded.name,
                        kind = excluded.kind,
                        icon = excluded.icon,
                        owner_id = excluded.owner_id,
                        sort_order = excluded.sort_order,
                        raw_json = excluded.raw_json",
                )?;
                for (idx, ch) in channels.iter().enumerate() {
                    let canon_id = canonicalize_channel_id(&ch.id);
                    let mut ch_norm = ch.clone();
                    ch_norm.id = canon_id.clone();
                    let raw_json = serde_json::to_string(&ch_norm)?;
                    stmt.execute(params![
                        canon_id,
                        ch.name,
                        ch.kind,
                        ch.icon,
                        ch.owner_id,
                        idx as i64,
                        raw_json,
                    ])?;
                }
            }
            tx.commit()?;
            Ok(())
        })
    }

    pub fn list_channels(&self) -> CoreResult<Vec<StoredChannelRow>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT sort_order, last_activity_ms, unread_count, unread_mentions_json, settings_json, raw_json
                 FROM channels
                 ORDER BY sort_order ASC, last_activity_ms DESC",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, u32>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, String>(5)?,
                ))
            })?;
            let mut out = Vec::new();
            for row in rows {
                let (sort_order, last_activity_ms, unread_count, mentions_json, settings_json, raw) =
                    row?;
                if let Ok(channel) = serde_json::from_str::<NexusChannel>(&raw) {
                    let unread_mentions = serde_json::from_str(&mentions_json).unwrap_or_default();
                    let settings = settings_json
                        .as_deref()
                        .and_then(|s| serde_json::from_str(s).ok());
                    out.push(StoredChannelRow {
                        channel,
                        sort_order,
                        last_activity_ms,
                        unread_count,
                        unread_mentions,
                        settings,
                    });
                }
            }
            Ok(out)
        })
    }

    pub fn update_channel_activity(
        &self,
        channel_id: &str,
        timestamp_ms: i64,
        unread_count: Option<u32>,
        unread_mentions: Option<&[String]>,
    ) -> CoreResult<()> {
        let canon = canonicalize_channel_id(channel_id);
        self.with_conn(|conn| {
            if let Some(unread) = unread_count {
                let mentions_json = match unread_mentions {
                    Some(m) => serde_json::to_string(m)?,
                    None => "[]".to_string(),
                };
                conn.execute(
                    "UPDATE channels
                     SET last_activity_ms = MAX(last_activity_ms, ?2),
                         unread_count = ?3,
                         unread_mentions_json = ?4
                     WHERE id = ?1",
                    params![canon, timestamp_ms, unread, mentions_json],
                )?;
            } else {
                conn.execute(
                    "UPDATE channels
                     SET last_activity_ms = MAX(last_activity_ms, ?2)
                     WHERE id = ?1",
                    params![canon, timestamp_ms],
                )?;
            }
            Ok(())
        })
    }

    // --- messages + FTS5 (with strict E2EE / View-Once scrubbing) ---

    pub fn upsert_message(&self, msg: &NexusMessage) -> CoreResult<()> {
        self.upsert_messages(std::slice::from_ref(msg))
    }

    pub fn upsert_messages(&self, messages: &[NexusMessage]) -> CoreResult<()> {
        self.with_conn(|conn| {
            let tx = conn.transaction()?;
            for raw_msg in messages {
                let canon_ch = canonicalize_channel_id(&raw_msg.channel_id);

                // Enforce monotonic view_once_consumed: never revert a consumed message back to unconsumed!
                let already_consumed: bool = tx
                    .query_row(
                        "SELECT view_once_consumed FROM messages WHERE id = ?1",
                        params![raw_msg.id],
                        |r| r.get::<_, i64>(0),
                    )
                    .optional()?
                    .unwrap_or(0)
                    != 0;

                let mut prepared = raw_msg.clone();
                prepared.channel_id = canon_ch.clone();
                if already_consumed {
                    prepared = prepared.scrub_consumed_view_once(None);
                }
                // Security invariant: scrub RAM-only decrypted plaintext, E2EE att metadata & View-Once content.
                let clean = prepared.scrub_for_offline_storage();

                // If this real server message replaces an optimistic temp row, remove the temp row first.
                if let Some(ref temp_id) = clean.client_temp_id
                    && temp_id != &clean.id
                {
                    tx.execute(
                        "DELETE FROM messages WHERE id = ?1 OR (client_temp_id = ?1 AND id != ?2)",
                        params![temp_id, clean.id],
                    )?;
                    tx.execute(
                        "DELETE FROM messages_fts WHERE message_id = ?1",
                        params![temp_id],
                    )?;
                }

                let is_e2ee = i32::from(clean.is_e2ee());
                let is_view_once = i32::from(clean.is_view_once());
                let vo_consumed =
                    i32::from(clean.view_once_consumed.unwrap_or(false) || already_consumed);
                let raw_json = serde_json::to_string(&clean)?;
                let indexed_text = clean.edited_text.as_deref().unwrap_or(&clean.text);

                tx.execute(
                    "INSERT INTO messages (
                        id, client_temp_id, channel_id, user_id, timestamp, edited_at,
                        text, view_once, view_once_consumed, expires_at, is_e2ee, raw_json
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                     ON CONFLICT(id) DO UPDATE SET
                        client_temp_id = COALESCE(excluded.client_temp_id, messages.client_temp_id),
                        channel_id = excluded.channel_id,
                        timestamp = excluded.timestamp,
                        edited_at = excluded.edited_at,
                        text = excluded.text,
                        view_once = MAX(messages.view_once, excluded.view_once),
                        view_once_consumed = MAX(messages.view_once_consumed, excluded.view_once_consumed),
                        expires_at = excluded.expires_at,
                        is_e2ee = excluded.is_e2ee,
                        raw_json = excluded.raw_json",
                    params![
                        clean.id,
                        clean.client_temp_id,
                        canon_ch,
                        clean.user_id,
                        clean.timestamp,
                        clean.edited_at,
                        indexed_text,
                        is_view_once,
                        vo_consumed,
                        clean.expires_at,
                        is_e2ee,
                        raw_json,
                    ],
                )?;

                // FTS5 index invariant: NEVER index E2EE, View-Once, or unacked optimistic `tmp_` messages!
                tx.execute(
                    "DELETE FROM messages_fts WHERE message_id = ?1",
                    params![clean.id],
                )?;
                let is_unacked_optimistic =
                    clean.id.starts_with("tmp_") || clean.delivery_state.is_some();
                if is_e2ee == 0
                    && is_view_once == 0
                    && !is_unacked_optimistic
                    && !indexed_text.trim().is_empty()
                {
                    tx.execute(
                        "INSERT INTO messages_fts(message_id, channel_id, text) VALUES (?1, ?2, ?3)",
                        params![clean.id, canon_ch, indexed_text],
                    )?;
                }

                tx.execute(
                    "UPDATE channels SET last_activity_ms = MAX(last_activity_ms, ?2) WHERE id = ?1",
                    params![canon_ch, clean.timestamp],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
    }

    pub fn list_users_raw_json(&self) -> CoreResult<Vec<String>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT raw_json FROM users ORDER BY display_name ASC")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    pub fn list_channels_raw_json(&self) -> CoreResult<Vec<String>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT raw_json FROM channels ORDER BY sort_order ASC, last_activity_ms DESC",
            )?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    pub fn list_messages_raw_json(
        &self,
        channel_id: &str,
        limit: usize,
    ) -> CoreResult<Vec<String>> {
        let canon = canonicalize_channel_id(channel_id);
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT raw_json FROM (
                    SELECT raw_json, timestamp FROM messages
                    WHERE channel_id = ?1
                    ORDER BY timestamp DESC
                    LIMIT ?2
                 ) ORDER BY timestamp ASC",
            )?;
            let rows = stmt.query_map(params![canon, limit as i64], |r| r.get::<_, String>(0))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    pub fn list_messages(&self, channel_id: &str, limit: usize) -> CoreResult<Vec<NexusMessage>> {
        let canon = canonicalize_channel_id(channel_id);
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT raw_json, timestamp FROM (
                    SELECT raw_json, timestamp, rowid FROM messages
                    WHERE channel_id = ?1
                    ORDER BY timestamp DESC, rowid DESC
                    LIMIT ?2
                 ) ORDER BY timestamp ASC, rowid ASC",
            )?;
            let rows = stmt.query_map(params![canon, limit as i64], |r| {
                let raw: String = r.get(0)?;
                let col_ts = match r.get_ref(1)? {
                    rusqlite::types::ValueRef::Integer(i) => Some(i),
                    rusqlite::types::ValueRef::Real(f) if f.is_finite() => Some(f as i64),
                    rusqlite::types::ValueRef::Text(bytes) => std::str::from_utf8(bytes)
                        .ok()
                        .and_then(crate::time::parse_utc_timestamp_str),
                    _ => None,
                };
                Ok((raw, col_ts))
            })?;
            let mut out = Vec::new();
            for row in rows {
                let (raw, col_ts) = row?;
                if let Ok(mut m) = serde_json::from_str::<NexusMessage>(&raw) {
                    if m.timestamp == 0
                        && let Some(ts) = col_ts
                    {
                        m.timestamp = ts;
                    }
                    out.push(m);
                }
            }
            Ok(out)
        })
    }

    pub fn delete_message(&self, message_id: &str) -> CoreResult<()> {
        self.with_conn(|conn| {
            let tx = conn.transaction()?;
            tx.execute("DELETE FROM messages WHERE id = ?1", params![message_id])?;
            tx.execute(
                "DELETE FROM messages_fts WHERE message_id = ?1",
                params![message_id],
            )?;
            tx.commit()?;
            Ok(())
        })
    }

    pub fn clear_channel_messages(&self, channel_id: &str) -> CoreResult<()> {
        let canon = canonicalize_channel_id(channel_id);
        self.with_conn(|conn| {
            let tx = conn.transaction()?;
            tx.execute("DELETE FROM messages WHERE channel_id = ?1", params![canon])?;
            tx.execute(
                "DELETE FROM messages_fts WHERE channel_id = ?1",
                params![canon],
            )?;
            tx.commit()?;
            Ok(())
        })
    }

    pub fn delete_user(&self, user_id: &str) -> CoreResult<()> {
        let clean_id = user_id.trim();
        if clean_id.is_empty() {
            return Ok(());
        }
        self.with_conn(|conn| {
            let tx = conn.transaction()?;
            tx.execute("DELETE FROM users WHERE id = ?1", params![clean_id])?;
            tx.execute(
                "DELETE FROM e2ee_peer_pins WHERE peer_user_id = ?1",
                params![clean_id],
            )?;
            tx.commit()?;
            Ok(())
        })
    }

    /// Monotonically marks a View-Once message consumed and scrubs its stored payload & FTS entry.
    pub fn mark_view_once_consumed(
        &self,
        message_id: &str,
        consumed_by: Option<Vec<String>>,
    ) -> CoreResult<()> {
        self.with_conn(|conn| {
            let tx = conn.transaction()?;
            let existing_raw: Option<String> = tx
                .query_row(
                    "SELECT raw_json FROM messages WHERE id = ?1",
                    params![message_id],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(raw) = existing_raw
                && let Ok(msg) = serde_json::from_str::<NexusMessage>(&raw)
            {
                let scrubbed = msg.scrub_consumed_view_once(consumed_by);
                let next_raw = serde_json::to_string(&scrubbed)?;
                tx.execute(
                    "UPDATE messages
                     SET view_once = 1, view_once_consumed = 1, text = ?2, raw_json = ?3
                     WHERE id = ?1",
                    params![message_id, scrubbed.text, next_raw],
                )?;
            }
            tx.execute(
                "DELETE FROM messages_fts WHERE message_id = ?1",
                params![message_id],
            )?;
            tx.commit()?;
            Ok(())
        })
    }

    /// Full-text search across non-E2EE, non-View-Once messages using SQLite FTS5.
    pub fn search_messages_fts(
        &self,
        query: &str,
        channel_id: Option<&str>,
        limit: usize,
    ) -> CoreResult<Vec<NexusMessage>> {
        let clean_q = sanitize_fts_query(query);
        if clean_q.is_empty() {
            return Ok(Vec::new());
        }
        self.with_conn(|conn| {
            let mut out = Vec::new();
            if let Some(ch) = channel_id {
                let canon = canonicalize_channel_id(ch);
                let mut stmt = conn.prepare(
                    "SELECT m.raw_json
                     FROM messages_fts f
                     JOIN messages m ON m.id = f.message_id
                     WHERE messages_fts MATCH ?1
                       AND f.channel_id = ?2
                       AND m.is_e2ee = 0
                       AND m.view_once = 0
                     ORDER BY m.timestamp DESC
                     LIMIT ?3",
                )?;
                let rows = stmt.query_map(params![clean_q, canon, limit as i64], |r| {
                    r.get::<_, String>(0)
                })?;
                for row in rows {
                    if let Ok(m) = serde_json::from_str::<NexusMessage>(&row?) {
                        out.push(m);
                    }
                }
            } else {
                let mut stmt = conn.prepare(
                    "SELECT m.raw_json
                     FROM messages_fts f
                     JOIN messages m ON m.id = f.message_id
                     WHERE messages_fts MATCH ?1
                       AND m.is_e2ee = 0
                       AND m.view_once = 0
                     ORDER BY m.timestamp DESC
                     LIMIT ?2",
                )?;
                let rows =
                    stmt.query_map(params![clean_q, limit as i64], |r| r.get::<_, String>(0))?;
                for row in rows {
                    if let Ok(m) = serde_json::from_str::<NexusMessage>(&row?) {
                        out.push(m);
                    }
                }
            }
            Ok(out)
        })
    }

    // --- outbox (FIFO persistent queue; E2EE plaintext must be kept in RAM only!) ---

    pub fn enqueue_outbox(&self, item: &OutboxItem) -> CoreResult<()> {
        let canon_ch = canonicalize_channel_id(&item.channel_id);
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO outbox (
                    client_temp_id, channel_id, text, payload_json, state,
                    retry_count, last_error, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT(client_temp_id) DO UPDATE SET
                    text = excluded.text,
                    payload_json = excluded.payload_json,
                    state = excluded.state,
                    retry_count = excluded.retry_count,
                    last_error = excluded.last_error,
                    updated_at = excluded.updated_at",
                params![
                    item.client_temp_id,
                    canon_ch,
                    item.text,
                    item.payload_json,
                    item.state.as_str(),
                    item.retry_count,
                    item.last_error,
                    item.created_at,
                    item.updated_at,
                ],
            )?;
            Ok(())
        })
    }

    pub fn list_outbox_fifo(&self) -> CoreResult<Vec<OutboxItem>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT client_temp_id, channel_id, text, payload_json, state,
                        retry_count, last_error, created_at, updated_at
                 FROM outbox
                 ORDER BY created_at ASC, rowid ASC",
            )?;
            let rows = stmt.query_map([], |r| {
                let state_str: String = r.get(4)?;
                Ok(OutboxItem {
                    client_temp_id: r.get(0)?,
                    channel_id: r.get(1)?,
                    text: r.get(2)?,
                    payload_json: r.get(3)?,
                    state: OutboxState::parse_str(&state_str),
                    retry_count: r.get(5)?,
                    last_error: r.get(6)?,
                    created_at: r.get(7)?,
                    updated_at: r.get(8)?,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    pub fn update_outbox_state(
        &self,
        client_temp_id: &str,
        state: OutboxState,
        retry_count: u32,
        last_error: Option<&str>,
        updated_at: i64,
    ) -> CoreResult<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE outbox
                 SET state = ?2, retry_count = ?3, last_error = ?4, updated_at = ?5
                 WHERE client_temp_id = ?1",
                params![
                    client_temp_id,
                    state.as_str(),
                    retry_count,
                    last_error,
                    updated_at
                ],
            )?;
            Ok(())
        })
    }

    pub fn has_outbox_item(&self, client_temp_id: &str) -> CoreResult<bool> {
        self.with_conn(|conn| {
            let exists: i64 = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM outbox WHERE client_temp_id = ?1)",
                params![client_temp_id],
                |r| r.get(0),
            )?;
            Ok(exists != 0)
        })
    }

    pub fn remove_outbox(&self, client_temp_id: &str) -> CoreResult<()> {
        self.with_conn(|conn| {
            conn.execute(
                "DELETE FROM outbox WHERE client_temp_id = ?1",
                params![client_temp_id],
            )?;
            Ok(())
        })
    }

    // --- read_receipts (monotonic MAX(timestamp)) ---

    pub fn upsert_read_receipt(
        &self,
        channel_id: &str,
        user_id: &str,
        timestamp: i64,
    ) -> CoreResult<()> {
        let canon = canonicalize_channel_id(channel_id);
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO read_receipts(channel_id, user_id, timestamp) VALUES (?1, ?2, ?3)
                 ON CONFLICT(channel_id, user_id) DO UPDATE SET
                    timestamp = MAX(read_receipts.timestamp, excluded.timestamp)",
                params![canon, user_id, timestamp],
            )?;
            Ok(())
        })
    }

    pub fn list_read_receipts(&self, channel_id: &str) -> CoreResult<HashMap<String, i64>> {
        let canon = canonicalize_channel_id(channel_id);
        self.with_conn(|conn| {
            let mut stmt =
                conn.prepare("SELECT user_id, timestamp FROM read_receipts WHERE channel_id = ?1")?;
            let rows = stmt.query_map(params![canon], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })?;
            let mut map = HashMap::new();
            for row in rows {
                let (uid, ts) = row?;
                map.insert(uid, ts);
            }
            Ok(map)
        })
    }

    pub fn list_all_read_receipts(&self) -> CoreResult<HashMap<String, HashMap<String, i64>>> {
        self.with_conn(|conn| {
            let mut stmt =
                conn.prepare("SELECT channel_id, user_id, timestamp FROM read_receipts")?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })?;
            let mut out: HashMap<String, HashMap<String, i64>> = HashMap::new();
            for row in rows {
                let (ch, uid, ts) = row?;
                if uid.trim().is_empty() || ts <= 0 {
                    continue;
                }
                let canon = canonicalize_channel_id(&ch);
                out.entry(canon)
                    .or_default()
                    .entry(uid)
                    .and_modify(|cur| *cur = (*cur).max(ts))
                    .or_insert(ts);
            }
            Ok(out)
        })
    }

    pub fn upsert_account_read_cursor(
        &self,
        account_user_id: &str,
        channel_id: &str,
        last_read_at: i64,
        last_read_message_id: Option<&str>,
    ) -> CoreResult<()> {
        let clean_uid = account_user_id.trim();
        if clean_uid.is_empty() || last_read_at <= 0 {
            return Ok(());
        }
        let canon = canonicalize_channel_id(channel_id);
        let clean_msg_id = last_read_message_id
            .map(str::trim)
            .filter(|s| !s.is_empty());
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO account_read_cursors(account_user_id, channel_id, last_read_at, last_read_message_id)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(account_user_id, channel_id) DO UPDATE SET
                    last_read_at = MAX(account_read_cursors.last_read_at, excluded.last_read_at),
                    last_read_message_id = CASE
                        WHEN excluded.last_read_at > account_read_cursors.last_read_at THEN
                            COALESCE(excluded.last_read_message_id, account_read_cursors.last_read_message_id)
                        WHEN excluded.last_read_at = account_read_cursors.last_read_at AND excluded.last_read_message_id IS NOT NULL THEN
                            excluded.last_read_message_id
                        ELSE account_read_cursors.last_read_message_id
                    END",
                params![clean_uid, canon, last_read_at, clean_msg_id],
            )?;
            Ok(())
        })
    }

    pub fn upsert_account_read_cursors_batch(
        &self,
        account_user_id: &str,
        entries: &[(String, i64, Option<String>)],
    ) -> CoreResult<()> {
        let clean_uid = account_user_id.trim();
        if clean_uid.is_empty() || entries.is_empty() {
            return Ok(());
        }
        self.with_conn(|conn| {
            let tx = conn.transaction()?;
            {
                let mut stmt = tx.prepare(
                    "INSERT INTO account_read_cursors(account_user_id, channel_id, last_read_at, last_read_message_id)
                     VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT(account_user_id, channel_id) DO UPDATE SET
                        last_read_at = MAX(account_read_cursors.last_read_at, excluded.last_read_at),
                        last_read_message_id = CASE
                            WHEN excluded.last_read_at > account_read_cursors.last_read_at THEN
                                COALESCE(excluded.last_read_message_id, account_read_cursors.last_read_message_id)
                            WHEN excluded.last_read_at = account_read_cursors.last_read_at AND excluded.last_read_message_id IS NOT NULL THEN
                                excluded.last_read_message_id
                            ELSE account_read_cursors.last_read_message_id
                        END",
                )?;
                for (ch, ts, msg_id) in entries {
                    if *ts <= 0 {
                        continue;
                    }
                    let canon = canonicalize_channel_id(ch);
                    let clean_msg = msg_id.as_deref().map(str::trim).filter(|s| !s.is_empty());
                    stmt.execute(params![clean_uid, canon, ts, clean_msg])?;
                }
            }
            tx.commit()?;
            Ok(())
        })
    }

    pub fn list_account_read_cursors(
        &self,
        account_user_id: &str,
    ) -> CoreResult<HashMap<String, StoredReadCursor>> {
        let clean_uid = account_user_id.trim();
        if clean_uid.is_empty() {
            return Ok(HashMap::new());
        }
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT channel_id, last_read_at, last_read_message_id
                 FROM account_read_cursors
                 WHERE account_user_id = ?1",
            )?;
            let rows = stmt.query_map(params![clean_uid], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            })?;
            let mut out = HashMap::new();
            for row in rows {
                let (ch, ts, msg_id) = row?;
                if ts <= 0 {
                    continue;
                }
                let canon = canonicalize_channel_id(&ch);
                out.insert(
                    canon.clone(),
                    StoredReadCursor {
                        channel_id: canon,
                        last_read_at: ts,
                        last_read_message_id: msg_id,
                    },
                );
            }
            Ok(out)
        })
    }

    // --- drafts (NEVER persisted for E2EE channels!) ---

    pub fn save_draft(
        &self,
        channel_id: &str,
        draft: &CloudDraftRecord,
        is_e2ee_channel: bool,
    ) -> CoreResult<()> {
        let canon = canonicalize_channel_id(channel_id);
        self.with_conn(|conn| {
            if is_e2ee_channel || draft.text.trim().is_empty() {
                conn.execute("DELETE FROM drafts WHERE channel_id = ?1", params![canon])?;
                return Ok(());
            }
            conn.execute(
                "INSERT INTO drafts(channel_id, text, reply_to_id, updated_at) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(channel_id) DO UPDATE SET
                    text = excluded.text,
                    reply_to_id = excluded.reply_to_id,
                    updated_at = excluded.updated_at",
                params![canon, draft.text, draft.reply_to_id, draft.updated_at],
            )?;
            Ok(())
        })
    }

    pub fn load_draft(&self, channel_id: &str) -> CoreResult<Option<CloudDraftRecord>> {
        let canon = canonicalize_channel_id(channel_id);
        self.with_conn(|conn| {
            let rec = conn
                .query_row(
                    "SELECT text, reply_to_id, updated_at FROM drafts WHERE channel_id = ?1",
                    params![canon],
                    |r| {
                        Ok(CloudDraftRecord {
                            text: r.get(0)?,
                            reply_to_id: r.get(1)?,
                            updated_at: r.get(2)?,
                        })
                    },
                )
                .optional()?;
            Ok(rec)
        })
    }

    // --- e2ee_peer_pins (Safety Number TOFU / change detection) ---

    pub fn inspect_peer_key_pin(
        &self,
        my_user_id: &str,
        peer_user_id: &str,
        current_peer_pub: &str,
        now_ms: i64,
    ) -> CoreResult<PeerKeyPinStatus> {
        let clean_pub = current_peer_pub.trim();
        if my_user_id.is_empty() || peer_user_id.is_empty() || clean_pub.is_empty() {
            return Ok(PeerKeyPinStatus {
                key_changed: false,
                verified: false,
                previous_key: None,
            });
        }
        self.with_conn(|conn| {
            let existing: Option<(String, Option<String>, Option<String>)> = conn
                .query_row(
                    "SELECT last_seen_pub, verified_pub, changed_from_pub
                     FROM e2ee_peer_pins WHERE my_user_id = ?1 AND peer_user_id = ?2",
                    params![my_user_id, peer_user_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;

            match existing {
                None => {
                    conn.execute(
                        "INSERT INTO e2ee_peer_pins(my_user_id, peer_user_id, last_seen_pub, updated_at)
                         VALUES (?1, ?2, ?3, ?4)",
                        params![my_user_id, peer_user_id, clean_pub, now_ms],
                    )?;
                    Ok(PeerKeyPinStatus {
                        key_changed: false,
                        verified: false,
                        previous_key: None,
                    })
                }
                Some((last_seen, verified_pub, changed_from)) if last_seen != clean_pub => {
                    let prev_key = changed_from.unwrap_or(last_seen);
                    let still_verified = verified_pub.as_deref() == Some(clean_pub);
                    let next_verified = if still_verified {
                        Some(clean_pub.to_string())
                    } else {
                        None
                    };
                    conn.execute(
                        "UPDATE e2ee_peer_pins
                         SET last_seen_pub = ?3, verified_pub = ?4, changed_from_pub = ?5, updated_at = ?6
                         WHERE my_user_id = ?1 AND peer_user_id = ?2",
                        params![
                            my_user_id,
                            peer_user_id,
                            clean_pub,
                            next_verified,
                            prev_key,
                            now_ms
                        ],
                    )?;
                    Ok(PeerKeyPinStatus {
                        key_changed: true,
                        verified: still_verified,
                        previous_key: Some(prev_key),
                    })
                }
                Some((_, verified_pub, changed_from)) => Ok(PeerKeyPinStatus {
                    key_changed: changed_from.is_some(),
                    verified: verified_pub.as_deref() == Some(clean_pub),
                    previous_key: changed_from,
                }),
            }
        })
    }

    pub fn mark_peer_key_verified(
        &self,
        my_user_id: &str,
        peer_user_id: &str,
        current_peer_pub: &str,
        now_ms: i64,
    ) -> CoreResult<()> {
        self.trust_peer_key_pin(my_user_id, peer_user_id, current_peer_pub, true, now_ms)
    }

    pub fn trust_peer_key_pin(
        &self,
        my_user_id: &str,
        peer_user_id: &str,
        current_peer_pub: &str,
        verified: bool,
        now_ms: i64,
    ) -> CoreResult<()> {
        let clean_pub = current_peer_pub.trim();
        let verified_pub: Option<&str> = if verified { Some(clean_pub) } else { None };
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO e2ee_peer_pins(my_user_id, peer_user_id, last_seen_pub, verified_pub, changed_from_pub, updated_at)
                 VALUES (?1, ?2, ?3, ?4, NULL, ?5)
                 ON CONFLICT(my_user_id, peer_user_id) DO UPDATE SET
                    last_seen_pub = excluded.last_seen_pub,
                    verified_pub = CASE WHEN ?4 IS NOT NULL THEN ?4 ELSE e2ee_peer_pins.verified_pub END,
                    changed_from_pub = NULL,
                    updated_at = excluded.updated_at",
                params![my_user_id, peer_user_id, clean_pub, verified_pub, now_ms],
            )?;
            Ok(())
        })
    }

    pub fn delete_messages_batch(&self, message_ids: &[String]) -> CoreResult<()> {
        if message_ids.is_empty() {
            return Ok(());
        }
        self.with_conn(|conn| {
            let tx = conn.transaction()?;
            {
                let mut del_msg = tx.prepare("DELETE FROM messages WHERE id = ?1")?;
                let mut del_fts = tx.prepare("DELETE FROM messages_fts WHERE message_id = ?1")?;
                for id in message_ids {
                    del_msg.execute(params![id])?;
                    del_fts.execute(params![id])?;
                }
            }
            tx.commit()?;
            Ok(())
        })
    }

    pub fn clear_channels_batch(&self, channel_ids: &[String]) -> CoreResult<()> {
        if channel_ids.is_empty() {
            return Ok(());
        }
        self.with_conn(|conn| {
            let tx = conn.transaction()?;
            {
                let mut del_msg = tx.prepare("DELETE FROM messages WHERE channel_id = ?1")?;
                let mut del_fts = tx.prepare("DELETE FROM messages_fts WHERE channel_id = ?1")?;
                for ch in channel_ids {
                    let canon = canonicalize_channel_id(ch);
                    del_msg.execute(params![canon])?;
                    del_fts.execute(params![canon])?;
                }
            }
            tx.commit()?;
            Ok(())
        })
    }

    pub fn update_channels_activity_batch(&self, entries: &[(String, i64)]) -> CoreResult<()> {
        if entries.is_empty() {
            return Ok(());
        }
        self.with_conn(|conn| {
            let tx = conn.transaction()?;
            {
                let mut stmt = tx.prepare(
                    "UPDATE channels
                     SET last_activity_ms = MAX(last_activity_ms, ?2)
                     WHERE id = ?1",
                )?;
                for (ch, ts) in entries {
                    let canon = canonicalize_channel_id(ch);
                    stmt.execute(params![canon, ts])?;
                }
            }
            tx.commit()?;
            Ok(())
        })
    }

    pub fn upsert_read_receipts_batch(&self, entries: &[(String, String, i64)]) -> CoreResult<()> {
        if entries.is_empty() {
            return Ok(());
        }
        self.with_conn(|conn| {
            let tx = conn.transaction()?;
            {
                let mut stmt = tx.prepare(
                    "INSERT INTO read_receipts(channel_id, user_id, timestamp) VALUES (?1, ?2, ?3)
                     ON CONFLICT(channel_id, user_id) DO UPDATE SET
                        timestamp = MAX(read_receipts.timestamp, excluded.timestamp)",
                )?;
                for (ch, uid, ts) in entries {
                    let canon = canonicalize_channel_id(ch);
                    stmt.execute(params![canon, uid, ts])?;
                }
            }
            tx.commit()?;
            Ok(())
        })
    }

    /// Logout hygiene: removes user messages, FTS index, outbox, drafts, transient receipts, and session metadata.
    /// Keeps `e2ee_peer_pins` (scoped by `my_user_id`), `account_read_cursors` (scoped by `account_user_id`),
    /// migration marker flags, and global non-account UI/audio preferences (`desktop.appearance.v1`, `desktop.voice_dsp.v1`),
    /// and truncates the WAL file so deleted plaintext messages do not linger on disk.
    pub fn wipe_sensitive_session_data(&self) -> CoreResult<()> {
        self.with_conn(|conn| {
            let tx = conn.transaction()?;
            tx.execute_batch(
                "DELETE FROM messages;
                 DELETE FROM messages_fts;
                 DELETE FROM outbox;
                 DELETE FROM drafts;
                 DELETE FROM read_receipts;
                 DELETE FROM channels;
                 DELETE FROM servers_cache;
                 DELETE FROM server_invites_cache;
                 DELETE FROM users;
                 DELETE FROM schema_meta
                  WHERE key NOT LIKE 'migrated_%_tofu_pins_%'
                    AND key NOT IN ('desktop.appearance.v1', 'desktop.voice_dsp.v1', 'astra.voice_dsp.v1', 'astra.peer_volumes.v1');",
            )?;
            tx.commit()?;
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
            Ok(())
        })
    }
}

fn sanitize_fts_query(raw: &str) -> String {
    let tokens: Vec<String> = raw
        .split_whitespace()
        .filter_map(|word| {
            let clean: String = word
                .chars()
                .filter(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            if clean.is_empty() {
                None
            } else {
                Some(format!("\"{clean}\"*"))
            }
        })
        .collect();
    tokens.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{E2eeEnvelope, NexusAttachment};

    #[test]
    fn wal_migrations_fts5_excludes_e2ee_and_view_once_and_scrubs_on_disk() {
        let store = LocalStore::open_in_memory().expect("open memory db");
        assert_eq!(
            store.schema_version().unwrap(),
            crate::store::CURRENT_SCHEMA_VERSION
        );

        store
            .upsert_channels(&[NexusChannel {
                id: "general".into(),
                name: "Основной".into(),
                kind: "text".into(),
                ..Default::default()
            }])
            .unwrap();

        let plain_msg = NexusMessage {
            id: "m1".into(),
            channel_id: "general".into(),
            user_id: "usr_1".into(),
            display_name: "Alice".into(),
            text: "Astra Rust GPUI migration rocks!".into(),
            timestamp: 1000,
            ..Default::default()
        };

        let e2ee_msg = NexusMessage {
            id: "m2".into(),
            channel_id: "dm:usr_1_usr_2".into(),
            user_id: "usr_1".into(),
            text: "🔒 Зашифрованное сообщение".into(),
            decrypted_text: Some("UltraSecretNuclearCode999".into()),
            timestamp: 2000,
            e2ee: Some(E2eeEnvelope {
                alg: "P256-AES256GCM".into(),
                iv: "aaaa".into(),
                ct: "bbbb".into(),
                sender_pub: None,
                recipient_pub: None,
                envelopes: None,
            }),
            ..Default::default()
        };

        let vo_msg = NexusMessage {
            id: "m3".into(),
            channel_id: "general".into(),
            user_id: "usr_2".into(),
            text: "OneTimeSecretCaption777".into(),
            timestamp: 3000,
            view_once: Some(true),
            attachment: Some(NexusAttachment {
                url: "/uploads/private_vo.jpg".into(),
                view_once: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        };

        store
            .upsert_messages(&[plain_msg, e2ee_msg, vo_msg])
            .unwrap();

        // FTS5 finds normal message
        let hits = store.search_messages_fts("GPUI", None, 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, "m1");

        // FTS5 NEVER indexes E2EE or View-Once text!
        assert!(
            store
                .search_messages_fts("UltraSecretNuclearCode999", None, 10)
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .search_messages_fts("OneTimeSecretCaption777", None, 10)
                .unwrap()
                .is_empty()
        );

        // On-disk row for E2EE has decrypted_text scrubbed
        let dm_rows = store.list_messages("dm:usr_2_usr_1", 10).unwrap();
        assert_eq!(dm_rows.len(), 1);
        assert!(dm_rows[0].decrypted_text.is_none());

        // Monotonic view_once_consumed: once marked consumed, stale upsert CANNOT un-consume it
        store
            .mark_view_once_consumed("m3", Some(vec!["usr_1".into()]))
            .unwrap();
        let stale_unconsumed = NexusMessage {
            id: "m3".into(),
            channel_id: "general".into(),
            user_id: "usr_2".into(),
            text: "Stale unconsumed".into(),
            timestamp: 3000,
            view_once: Some(true),
            view_once_consumed: Some(false),
            ..Default::default()
        };
        store.upsert_message(&stale_unconsumed).unwrap();
        let gen_rows = store.list_messages("general", 10).unwrap();
        let m3 = gen_rows.iter().find(|m| m.id == "m3").unwrap();
        assert_eq!(m3.view_once_consumed, Some(true));
        assert!(m3.e2ee.is_none());
    }

    #[test]
    fn outbox_fifo_draft_e2ee_exclusion_and_monotonic_receipts() {
        let store = LocalStore::open_in_memory().unwrap();

        store
            .enqueue_outbox(&OutboxItem {
                client_temp_id: "tmp_2".into(),
                channel_id: "general".into(),
                text: "second".into(),
                payload_json: "{}".into(),
                state: OutboxState::Queued,
                retry_count: 0,
                last_error: None,
                created_at: 200,
                updated_at: 200,
            })
            .unwrap();
        store
            .enqueue_outbox(&OutboxItem {
                client_temp_id: "tmp_1".into(),
                channel_id: "general".into(),
                text: "first".into(),
                payload_json: "{}".into(),
                state: OutboxState::Queued,
                retry_count: 0,
                last_error: None,
                created_at: 100,
                updated_at: 100,
            })
            .unwrap();

        let fifo = store.list_outbox_fifo().unwrap();
        assert_eq!(fifo.len(), 2);
        assert_eq!(fifo[0].client_temp_id, "tmp_1");
        assert_eq!(fifo[1].client_temp_id, "tmp_2");

        // Monotonic read receipts
        store.upsert_read_receipt("general", "usr_1", 5000).unwrap();
        store.upsert_read_receipt("general", "usr_1", 3000).unwrap();
        let receipts = store.list_read_receipts("general").unwrap();
        assert_eq!(receipts.get("usr_1"), Some(&5000));

        // Drafts refuse to persist for E2EE channels
        let draft = CloudDraftRecord {
            text: "secret draft".into(),
            reply_to_id: None,
            updated_at: 1234,
        };
        store.save_draft("dm:usr_1_usr_2", &draft, true).unwrap();
        assert!(store.load_draft("dm:usr_1_usr_2").unwrap().is_none());
        store.save_draft("general", &draft, false).unwrap();
        assert_eq!(
            store.load_draft("general").unwrap().unwrap().text,
            "secret draft"
        );

        // Peer key TOFU + rotation detection
        let st1 = store
            .inspect_peer_key_pin("me", "peer", "PUB_V1", 100)
            .unwrap();
        assert!(!st1.key_changed);
        let st2 = store
            .inspect_peer_key_pin("me", "peer", "PUB_V2", 200)
            .unwrap();
        assert!(st2.key_changed);
        assert_eq!(st2.previous_key.as_deref(), Some("PUB_V1"));
        store
            .mark_peer_key_verified("me", "peer", "PUB_V2", 300)
            .unwrap();
        let st3 = store
            .inspect_peer_key_pin("me", "peer", "PUB_V2", 400)
            .unwrap();
        assert!(!st3.key_changed);
        assert!(st3.verified);
    }

    #[test]
    fn fts5_search_handles_uppercase_boolean_keywords_safely() {
        let store = LocalStore::open_in_memory().expect("open memory db");
        store
            .upsert_message(&NexusMessage {
                id: "m_kw".into(),
                channel_id: "general".into(),
                user_id: "usr_1".into(),
                text: "HTTP NOT FOUND OR AND NEAR test".into(),
                timestamp: 1000,
                ..Default::default()
            })
            .unwrap();

        for q in ["NOT", "NOT FOUND", "OR", "AND", "HTTP OR", "NEAR"] {
            let hits_global = store
                .search_messages_fts(q, None, 10)
                .unwrap_or_else(|e| panic!("global FTS5 query {q:?} failed: {e}"));
            assert_eq!(hits_global.len(), 1, "global query {q:?} must match");
            assert_eq!(hits_global[0].id, "m_kw");

            let hits_ch = store
                .search_messages_fts(q, Some("general"), 10)
                .unwrap_or_else(|e| panic!("channel FTS5 query {q:?} failed: {e}"));
            assert_eq!(hits_ch.len(), 1, "channel query {q:?} must match");
            assert_eq!(hits_ch[0].id, "m_kw");
        }
    }

    #[test]
    fn account_read_cursors_are_monotonic_account_scoped_and_survive_logout_wipe() {
        let store = LocalStore::open_in_memory().expect("open memory db");

        store
            .upsert_account_read_cursor("usr_a", "dm:usr_bob_usr_a", 5000, Some("msg_5"))
            .unwrap();
        // Stale cursor update must never roll back timestamp or message ID
        store
            .upsert_account_read_cursor("usr_a", "dm:usr_a_usr_bob", 3000, Some("msg_3"))
            .unwrap();
        // Same timestamp fills/updates message ID without regressing
        store
            .upsert_account_read_cursor("usr_a", "general", 2000, None)
            .unwrap();
        store
            .upsert_account_read_cursor("usr_a", "general", 2000, Some("msg_2"))
            .unwrap();
        // Different account cursor stays isolated
        store
            .upsert_account_read_cursor("usr_b", "general", 9000, Some("msg_9"))
            .unwrap();

        let cursors_a = store.list_account_read_cursors("usr_a").unwrap();
        assert_eq!(
            cursors_a.get("dm:usr_bob_usr_a").map(|c| c.last_read_at),
            None
        );
        assert_eq!(
            cursors_a.get("dm:usr_a_usr_bob"),
            Some(&StoredReadCursor {
                channel_id: "dm:usr_a_usr_bob".into(),
                last_read_at: 5000,
                last_read_message_id: Some("msg_5".into()),
            })
        );
        assert_eq!(
            cursors_a.get("general"),
            Some(&StoredReadCursor {
                channel_id: "general".into(),
                last_read_at: 2000,
                last_read_message_id: Some("msg_2".into()),
            })
        );

        let cursors_b = store.list_account_read_cursors("usr_b").unwrap();
        assert_eq!(cursors_b.len(), 1);
        assert_eq!(cursors_b["general"].last_read_at, 9000);

        store.upsert_read_receipt("general", "usr_a", 2000).unwrap();
        assert_eq!(
            store.list_all_read_receipts().unwrap()["general"]["usr_a"],
            2000
        );

        // Full logout wipe clears transient read_receipts & messages, but preserves account_read_cursors!
        store.wipe_sensitive_session_data().unwrap();
        assert!(store.list_all_read_receipts().unwrap().is_empty());

        let after_wipe_a = store.list_account_read_cursors("usr_a").unwrap();
        assert_eq!(after_wipe_a["dm:usr_a_usr_bob"].last_read_at, 5000);
        assert_eq!(after_wipe_a["general"].last_read_at, 2000);
        assert_eq!(
            store.list_account_read_cursors("usr_b").unwrap()["general"].last_read_at,
            9000
        );
    }

    #[test]
    fn wipe_sensitive_session_data_preserves_global_desktop_prefs_and_clears_account_meta() {
        let store = LocalStore::open_in_memory().expect("open memory db");

        store
            .set_meta("desktop.appearance.v1", r#"{"amoledBlack":true}"#)
            .unwrap();
        store
            .set_meta("desktop.voice_dsp.v1", r#"{"pttMode":true}"#)
            .unwrap();
        store
            .set_meta("astra.voice_dsp.v1", r#"{"inputGainPct":135}"#)
            .unwrap();
        store
            .set_meta("astra.peer_volumes.v1", r#"{"u2":150}"#)
            .unwrap();
        store.set_meta("migrated_v1_tofu_pins_u1", "1").unwrap();

        store
            .set_meta("desktop.profile_draft.v1", r#"{"displayName":"Draft"}"#)
            .unwrap();
        store
            .set_meta("desktop.feedback_local.v1", r#"[{"id":"fb1"}]"#)
            .unwrap();
        store
            .set_meta("desktop.custom_banners.v1", r#"{"u1":"b.png"}"#)
            .unwrap();
        store
            .set_meta("desktop.recent_emojis.v1", r#"["😀"]"#)
            .unwrap();
        store
            .set_meta("current_user_json", r#"{"id":"u1"}"#)
            .unwrap();
        store
            .set_meta("active_origin", "https://example.invalid")
            .unwrap();

        store.wipe_sensitive_session_data().unwrap();

        assert_eq!(
            store.get_meta("desktop.appearance.v1").unwrap().as_deref(),
            Some(r#"{"amoledBlack":true}"#)
        );
        assert_eq!(
            store.get_meta("desktop.voice_dsp.v1").unwrap().as_deref(),
            Some(r#"{"pttMode":true}"#)
        );
        assert_eq!(
            store.get_meta("astra.voice_dsp.v1").unwrap().as_deref(),
            Some(r#"{"inputGainPct":135}"#)
        );
        assert_eq!(
            store.get_meta("astra.peer_volumes.v1").unwrap().as_deref(),
            Some(r#"{"u2":150}"#)
        );
        assert_eq!(
            store
                .get_meta("migrated_v1_tofu_pins_u1")
                .unwrap()
                .as_deref(),
            Some("1")
        );

        assert!(
            store
                .get_meta("desktop.profile_draft.v1")
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .get_meta("desktop.feedback_local.v1")
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .get_meta("desktop.custom_banners.v1")
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .get_meta("desktop.recent_emojis.v1")
                .unwrap()
                .is_none()
        );
        assert!(store.get_meta("current_user_json").unwrap().is_none());
        assert!(store.get_meta("active_origin").unwrap().is_none());
    }

    #[test]
    fn checkpoint_and_close_flushes_wal_closes_handle_and_rejects_further_queries() {
        let dir = std::env::temp_dir().join(format!(
            "astra_db_close_test_{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("store.sqlite3");

        {
            let store = LocalStore::open(&db_path).expect("open disk db");
            store.set_meta("shutdown_check", "ok_v1").unwrap();
            assert!(!store.is_closed());
            store.checkpoint_and_close();
            assert!(store.is_closed());
            let err = store.get_meta("shutdown_check").unwrap_err();
            assert!(matches!(err, CoreError::Storage(_)));
        }

        let reopened = LocalStore::open(&db_path).expect("reopen disk db cleanly");
        assert_eq!(
            reopened.get_meta("shutdown_check").unwrap().as_deref(),
            Some("ok_v1")
        );
        reopened.checkpoint_and_close();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_user_removes_target_user_and_peer_pins_only() {
        let store = LocalStore::open_in_memory().expect("open memory db");
        let alice = NexusUser {
            id: "usr_alice".into(),
            username: "alice".into(),
            display_name: "Alice".into(),
            ..Default::default()
        };
        let bob = NexusUser {
            id: "usr_bob".into(),
            username: "bob".into(),
            display_name: "Bob".into(),
            ..Default::default()
        };
        let carol = NexusUser {
            id: "usr_carol".into(),
            username: "carol".into(),
            display_name: "Carol".into(),
            ..Default::default()
        };
        store.upsert_users(&[alice, bob, carol]).unwrap();
        store
            .trust_peer_key_pin("usr_alice", "usr_bob", "BOB_PUB", true, 1000)
            .unwrap();
        store
            .trust_peer_key_pin("usr_alice", "usr_carol", "CAROL_PUB", true, 1000)
            .unwrap();

        store.delete_user("usr_bob").unwrap();

        let remaining_ids: Vec<String> = store
            .list_users()
            .unwrap()
            .into_iter()
            .map(|u| u.id)
            .collect();
        assert!(remaining_ids.contains(&"usr_alice".to_string()));
        assert!(remaining_ids.contains(&"usr_carol".to_string()));
        assert!(!remaining_ids.contains(&"usr_bob".to_string()));

        // Carol's pin stays verified; Bob's old pin is gone so a new account ID/pin won't collide.
        let carol_pin = store
            .inspect_peer_key_pin("usr_alice", "usr_carol", "CAROL_PUB", 2000)
            .unwrap();
        assert!(!carol_pin.key_changed);
        assert!(carol_pin.verified);

        let bob_pin = store
            .inspect_peer_key_pin("usr_alice", "usr_bob", "BOB_NEW_PUB", 2000)
            .unwrap();
        assert!(!bob_pin.key_changed);
        assert!(!bob_pin.verified);
    }
}
