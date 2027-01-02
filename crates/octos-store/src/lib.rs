//! Unified minimal SQLite + JSONL persistence store for `octos`.
//!
//! Stores:
//! - Users, auth sessions, one-time login links, and admin bootstrap token (`auth`)
//! - Chat sessions, messages (SQLite + JSONL mirror), and approval scopes (`session`)
//! - Profiles, LLM routes, and external MCP connector configs (`config`)
//! - Minimal team workspaces, invitations, and per-workspace seat grants (`team`)

pub mod approval;
pub mod auth;
pub mod board;
pub mod config;
pub mod crypto;
pub mod goal;
pub mod notebook;
mod notebook_fork;
pub mod notebook_notes;
pub mod notebook_search;
pub mod peers;
pub mod session;
pub mod session_tree;
pub mod team;

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use base64::Engine as _;
use chrono::{DateTime, Utc};
use eyre::{Result, WrapErr};
use rand::RngCore;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

pub use approval::PendingApprovalRow;
pub use auth::AuthSessionRecord;
pub use config::LlmRouteSecret;
pub use crypto::MasterKey;
pub use goal::{DEFAULT_GOAL_MAX_TURNS, GoalPatch, cron_is_due, validate_cron_expr};
pub use notebook::{NewNotebookChunk, NewNotebookSource};
pub use session::{NewMessage, validate_session_id};
pub use team::{EffectiveGrant, TeamActor, TeamError};

const READ_POOL_SIZE: usize = 4;

/// Single unified persistence handle backed by SQLite (WAL) + JSONL session transcripts.
pub struct Store {
    conn: Mutex<Connection>,
    read_pool: Vec<Mutex<Connection>>,
    read_idx: AtomicUsize,
    master_key: crypto::MasterKey,
    data_dir: PathBuf,
}

impl Store {
    /// Open or create the store under `data_dir` (`<data_dir>/octos.db`).
    pub fn open(data_dir: impl AsRef<Path>) -> Result<Self> {
        let data_dir = data_dir.as_ref().to_path_buf();
        ensure_private_dir(&data_dir)?;
        ensure_private_dir(&data_dir.join("sessions"))?;
        ensure_private_dir(&data_dir.join("uploads"))?;
        ensure_private_dir(&data_dir.join("team-workspaces"))?;

        let master_key = crypto::MasterKey::load_or_create(&data_dir)?;

        let db_path = data_dir.join("octos.db");
        let conn = Connection::open(&db_path)
            .with_context(|| format!("failed to open sqlite db at {}", db_path.display()))?;
        set_private_file_mode(&db_path);

        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;",
        )?;

        run_migrations(&conn)?;
        set_private_file_mode(&db_path);
        set_private_file_mode(&data_dir.join("octos.db-wal"));
        set_private_file_mode(&data_dir.join("octos.db-shm"));

        let read_flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let mut read_pool = Vec::with_capacity(READ_POOL_SIZE);
        for _ in 0..READ_POOL_SIZE {
            let rconn = Connection::open_with_flags(&db_path, read_flags).with_context(|| {
                format!(
                    "failed to open read-only sqlite connection at {}",
                    db_path.display()
                )
            })?;
            rconn.execute_batch(
                "PRAGMA busy_timeout = 5000;
                 PRAGMA query_only = ON;",
            )?;
            read_pool.push(Mutex::new(rconn));
        }

        Ok(Self {
            conn: Mutex::new(conn),
            read_pool,
            read_idx: AtomicUsize::new(0),
            master_key,
            data_dir,
        })
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Encrypt a secret at rest using the store's AES-256-GCM master key.
    pub fn encrypt_secret(&self, plaintext: &str) -> Result<String> {
        self.master_key.encrypt(plaintext)
    }

    /// Decrypt an `enc:v1:` secret stored with the store's master key (passing legacy
    /// unencrypted plaintext values through unchanged).
    pub fn decrypt_secret(&self, stored: &str) -> Result<String> {
        self.master_key.decrypt_if_encrypted(stored)
    }

    pub fn sessions_dir(&self) -> PathBuf {
        self.data_dir.join("sessions")
    }

    pub fn uploads_dir(&self) -> PathBuf {
        self.data_dir.join("uploads")
    }

    pub fn team_workspaces_dir(&self) -> PathBuf {
        self.data_dir.join("team-workspaces")
    }

    pub fn get_meta(&self, key: &str) -> Result<Option<String>> {
        let conn = self.read_conn();
        let val = conn
            .query_row(
                "SELECT value FROM kv_meta WHERE key = ?1",
                params![key],
                |r| r.get(0),
            )
            .optional()?;
        Ok(val)
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        let conn = self.lock_conn();
        conn.execute(
            "INSERT INTO kv_meta (key, value, updated_at_ms) VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at_ms = excluded.updated_at_ms",
            params![key, value, now_ms()],
        )?;
        Ok(())
    }

    pub fn compare_and_set_meta(&self, key: &str, expected: &str, value: &str) -> Result<bool> {
        let conn = self.lock_conn();
        let rows = conn.execute(
            "UPDATE kv_meta SET value = ?2, updated_at_ms = ?3 WHERE key = ?1 AND value = ?4",
            params![key, value, now_ms(), expected],
        )?;
        Ok(rows > 0)
    }

    pub fn delete_meta(&self, key: &str) -> Result<bool> {
        let conn = self.lock_conn();
        let rows = conn.execute("DELETE FROM kv_meta WHERE key = ?1", params![key])?;
        Ok(rows > 0)
    }

    pub(crate) fn lock_conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn read_conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        let len = self.read_pool.len();
        let start = self.read_idx.fetch_add(1, Ordering::Relaxed) % len;
        for offset in 0..len {
            let idx = (start + offset) % len;
            match self.read_pool[idx].try_lock() {
                Ok(guard) => return guard,
                Err(std::sync::TryLockError::Poisoned(poisoned)) => return poisoned.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => continue,
            }
        }
        self.read_pool[start]
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

fn run_migrations(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS kv_meta (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL,
            updated_at_ms INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS users (
            id TEXT PRIMARY KEY,
            email TEXT NOT NULL UNIQUE,
            name TEXT NOT NULL,
            role TEXT NOT NULL,
            created_at_ms INTEGER NOT NULL,
            last_login_at_ms INTEGER
        );

        CREATE TABLE IF NOT EXISTS auth_sessions (
            token_hash TEXT PRIMARY KEY,
            user_id TEXT NOT NULL,
            role TEXT NOT NULL,
            is_admin_token INTEGER NOT NULL DEFAULT 0,
            created_at_ms INTEGER NOT NULL,
            expires_at_ms INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_auth_sessions_user ON auth_sessions(user_id);

        CREATE TABLE IF NOT EXISTS login_links (
            token_hash TEXT PRIMARY KEY,
            user_id TEXT NOT NULL,
            created_at_ms INTEGER NOT NULL,
            expires_at_ms INTEGER NOT NULL,
            used_at_ms INTEGER,
            FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE
        );

        CREATE TABLE IF NOT EXISTS profiles (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            default_model TEXT,
            default_effort TEXT,
            workspace_root TEXT,
            created_at_ms INTEGER NOT NULL,
            updated_at_ms INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS llm_routes (
            id TEXT PRIMARY KEY,
            profile_id TEXT NOT NULL,
            provider TEXT NOT NULL,
            label TEXT NOT NULL,
            base_url TEXT NOT NULL,
            api_key TEXT,
            models_json TEXT NOT NULL,
            is_default INTEGER NOT NULL DEFAULT 0,
            updated_at_ms INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_llm_routes_profile ON llm_routes(profile_id);

        CREATE TABLE IF NOT EXISTS mcp_connectors (
            id TEXT PRIMARY KEY,
            profile_id TEXT NOT NULL,
            name TEXT NOT NULL,
            transport_json TEXT NOT NULL,
            enabled INTEGER NOT NULL DEFAULT 1,
            created_at_ms INTEGER NOT NULL,
            updated_at_ms INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_mcp_connectors_profile ON mcp_connectors(profile_id);

        CREATE TABLE IF NOT EXISTS sessions (
            id TEXT PRIMARY KEY,
            owner_user_id TEXT NOT NULL,
            profile_id TEXT NOT NULL,
            workspace_root TEXT NOT NULL,
            team_workspace_id TEXT,
            title TEXT NOT NULL,
            permission_profile TEXT NOT NULL,
            model TEXT,
            effort TEXT,
            created_at_ms INTEGER NOT NULL,
            updated_at_ms INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_sessions_owner ON sessions(owner_user_id, updated_at_ms DESC);

        CREATE TABLE IF NOT EXISTS messages (
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            seq INTEGER NOT NULL,
            turn_id TEXT,
            role TEXT NOT NULL,
            content TEXT NOT NULL,
            reasoning TEXT,
            tool_calls_json TEXT NOT NULL DEFAULT '[]',
            media_json TEXT NOT NULL DEFAULT '[]',
            usage_json TEXT,
            created_at_ms INTEGER NOT NULL,
            FOREIGN KEY (session_id) REFERENCES sessions(id) ON DELETE CASCADE,
            UNIQUE (session_id, seq)
        );
        CREATE INDEX IF NOT EXISTS idx_messages_session_seq ON messages(session_id, seq);

        CREATE TABLE IF NOT EXISTS approval_scopes (
            session_id TEXT NOT NULL,
            scope TEXT NOT NULL,
            granted_at_ms INTEGER NOT NULL,
            PRIMARY KEY (session_id, scope),
            FOREIGN KEY (session_id) REFERENCES sessions(id) ON DELETE CASCADE
        );

        CREATE TABLE IF NOT EXISTS pending_approvals (
            request_id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            turn_id TEXT NOT NULL,
            goal_id TEXT,
            owner_user_id TEXT NOT NULL,
            tool_name TEXT NOT NULL,
            summary TEXT NOT NULL,
            input_json TEXT NOT NULL,
            suggested_scope TEXT,
            im_channel_id TEXT,
            im_chat_id TEXT,
            im_message_id TEXT,
            status TEXT NOT NULL DEFAULT 'pending',
            decision TEXT,
            decided_scope TEXT,
            decided_by TEXT,
            created_at_ms INTEGER NOT NULL,
            expires_at_ms INTEGER NOT NULL,
            decided_at_ms INTEGER
        );
        CREATE INDEX IF NOT EXISTS idx_pending_approvals_im_chat
            ON pending_approvals(im_channel_id, im_chat_id, status, created_at_ms DESC);
        CREATE INDEX IF NOT EXISTS idx_pending_approvals_goal
            ON pending_approvals(goal_id, status);

        CREATE TABLE IF NOT EXISTS team_state (
            singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
            owner_user_id TEXT NOT NULL,
            updated_at_ms INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS team_workspaces (
            workspace_id TEXT PRIMARY KEY,
            label TEXT NOT NULL,
            root TEXT NOT NULL,
            created_by TEXT NOT NULL,
            created_at_ms INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS team_members (
            membership_id TEXT PRIMARY KEY,
            user_id TEXT NOT NULL UNIQUE,
            account_created_ms INTEGER NOT NULL,
            revision INTEGER NOT NULL DEFAULT 1,
            created_at_ms INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS team_grants (
            membership_id TEXT NOT NULL,
            workspace_id TEXT NOT NULL,
            seat TEXT NOT NULL,
            revision INTEGER NOT NULL DEFAULT 1,
            updated_at_ms INTEGER NOT NULL,
            PRIMARY KEY (membership_id, workspace_id),
            FOREIGN KEY (membership_id) REFERENCES team_members(membership_id) ON DELETE CASCADE,
            FOREIGN KEY (workspace_id) REFERENCES team_workspaces(workspace_id) ON DELETE CASCADE
        );

        CREATE TABLE IF NOT EXISTS team_invitations (
            invitation_id TEXT PRIMARY KEY,
            token_hash TEXT NOT NULL UNIQUE,
            email TEXT NOT NULL,
            workspace_id TEXT NOT NULL,
            seat TEXT NOT NULL,
            invited_by TEXT NOT NULL,
            created_at_ms INTEGER NOT NULL,
            expires_at_ms INTEGER NOT NULL,
            accepted_at_ms INTEGER,
            revoked_at_ms INTEGER,
            FOREIGN KEY (workspace_id) REFERENCES team_workspaces(workspace_id) ON DELETE CASCADE
        );

        CREATE TABLE IF NOT EXISTS goals (
            id TEXT PRIMARY KEY,
            profile_id TEXT NOT NULL,
            workspace_root TEXT NOT NULL,
            title TEXT NOT NULL,
            prompt TEXT NOT NULL,
            status TEXT NOT NULL,
            session_id TEXT NOT NULL,
            max_turns INTEGER NOT NULL,
            turns_run INTEGER NOT NULL DEFAULT 0,
            interval_secs INTEGER,
            cron_expr TEXT,
            timezone TEXT,
            last_summary TEXT,
            last_error TEXT,
            last_run_at_ms INTEGER,
            last_delivery_status TEXT,
            last_delivery_error TEXT,
            created_at_ms INTEGER NOT NULL,
            updated_at_ms INTEGER NOT NULL,
            delivery_channel_id TEXT,
            delivery_chat_id TEXT,
            trigger_json TEXT,
            trigger_cursor TEXT,
            last_checked_at_ms INTEGER
        );

        CREATE TABLE IF NOT EXISTS goal_runs (
            id TEXT PRIMARY KEY,
            goal_id TEXT NOT NULL,
            turn_id TEXT NOT NULL,
            turn_number INTEGER NOT NULL,
            status TEXT NOT NULL,
            started_at_ms INTEGER NOT NULL,
            finished_at_ms INTEGER,
            summary TEXT,
            output_text TEXT,
            error TEXT,
            delivery_status TEXT,
            delivery_error TEXT,
            deliverables_json TEXT NOT NULL DEFAULT '[]',
            FOREIGN KEY (goal_id) REFERENCES goals(id) ON DELETE CASCADE
        );
        CREATE INDEX IF NOT EXISTS idx_goal_runs_goal_started
            ON goal_runs(goal_id, started_at_ms DESC);
        CREATE INDEX IF NOT EXISTS idx_goals_profile ON goals(profile_id, updated_at_ms DESC);
        CREATE INDEX IF NOT EXISTS idx_goals_status ON goals(status, updated_at_ms ASC);

        CREATE TABLE IF NOT EXISTS notebook_sources (
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            title TEXT NOT NULL,
            kind TEXT NOT NULL,
            status TEXT NOT NULL DEFAULT 'ready',
            selected INTEGER NOT NULL DEFAULT 1,
            mime_type TEXT,
            file_handle TEXT,
            workspace_path TEXT,
            source_url TEXT,
            sensitivity_label TEXT,
            page_count INTEGER,
            chunk_count INTEGER NOT NULL DEFAULT 0,
            word_count INTEGER NOT NULL DEFAULT 0,
            error_message TEXT,
            created_at_ms INTEGER NOT NULL,
            updated_at_ms INTEGER NOT NULL,
            FOREIGN KEY (session_id) REFERENCES sessions(id) ON DELETE CASCADE
        );
        CREATE INDEX IF NOT EXISTS idx_notebook_sources_session
            ON notebook_sources(session_id, updated_at_ms DESC);

        CREATE TABLE IF NOT EXISTS notebook_chunks (
            id TEXT PRIMARY KEY,
            source_id TEXT NOT NULL,
            session_id TEXT NOT NULL,
            chunk_index INTEGER NOT NULL,
            page INTEGER,
            line_start INTEGER,
            line_end INTEGER,
            section_heading TEXT,
            text TEXT NOT NULL,
            FOREIGN KEY (source_id) REFERENCES notebook_sources(id) ON DELETE CASCADE,
            FOREIGN KEY (session_id) REFERENCES sessions(id) ON DELETE CASCADE
        );
        CREATE INDEX IF NOT EXISTS idx_notebook_chunks_source
            ON notebook_chunks(source_id, chunk_index ASC);
        CREATE INDEX IF NOT EXISTS idx_notebook_chunks_session
            ON notebook_chunks(session_id);

        CREATE VIRTUAL TABLE IF NOT EXISTS notebook_chunks_fts USING fts5(
            chunk_id UNINDEXED,
            source_id UNINDEXED,
            session_id UNINDEXED,
            title,
            section_heading,
            text,
            tokenize = 'unicode61'
        );

        DROP TRIGGER IF EXISTS trg_notebook_chunks_ad;

        CREATE TABLE IF NOT EXISTS notebook_notes (
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            title TEXT NOT NULL,
            content_markdown TEXT NOT NULL,
            citations_json TEXT NOT NULL DEFAULT '[]',
            promoted_source_id TEXT,
            created_at_ms INTEGER NOT NULL,
            updated_at_ms INTEGER NOT NULL,
            FOREIGN KEY (session_id) REFERENCES sessions(id) ON DELETE CASCADE
        );
        CREATE INDEX IF NOT EXISTS idx_notebook_notes_session
            ON notebook_notes(session_id, updated_at_ms DESC);

        CREATE TABLE IF NOT EXISTS board_posts (
            id TEXT PRIMARY KEY,
            board_id TEXT NOT NULL,
            seq INTEGER NOT NULL,
            author TEXT NOT NULL,
            topic TEXT NOT NULL,
            body TEXT NOT NULL,
            mentions_json TEXT NOT NULL DEFAULT '[]',
            oasp_anchor_id TEXT,
            created_at_ms INTEGER NOT NULL,
            UNIQUE (board_id, seq)
        );
        CREATE INDEX IF NOT EXISTS idx_board_posts_board_seq
            ON board_posts(board_id, seq ASC);
        CREATE INDEX IF NOT EXISTS idx_board_posts_board_topic
            ON board_posts(board_id, topic, seq ASC);

        CREATE TABLE IF NOT EXISTS board_tasks (
            id TEXT PRIMARY KEY,
            board_id TEXT NOT NULL,
            title TEXT NOT NULL,
            description TEXT NOT NULL,
            status TEXT NOT NULL,
            owner TEXT,
            created_by TEXT NOT NULL,
            blocked_by_json TEXT NOT NULL DEFAULT '[]',
            write_scopes_json TEXT NOT NULL DEFAULT '[]',
            result_summary TEXT,
            revision INTEGER NOT NULL DEFAULT 1,
            created_at_ms INTEGER NOT NULL,
            updated_at_ms INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_board_tasks_board_status
            ON board_tasks(board_id, status, updated_at_ms DESC);

        CREATE TABLE IF NOT EXISTS peers (
            slug TEXT PRIMARY KEY,
            originator_session_id TEXT NOT NULL,
            owner_user_id TEXT NOT NULL,
            profile_id TEXT NOT NULL,
            peer_session_id TEXT NOT NULL UNIQUE,
            kind TEXT NOT NULL,
            status TEXT NOT NULL,
            cwd TEXT NOT NULL,
            worktree_branch TEXT,
            parent_repo_root TEXT,
            memory_namespace TEXT,
            host_token_sha256 TEXT,
            board_id TEXT NOT NULL,
            group_id TEXT,
            model TEXT,
            effort TEXT,
            last_summary TEXT,
            last_error TEXT,
            created_at_ms INTEGER NOT NULL,
            updated_at_ms INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_peers_originator
            ON peers(originator_session_id, updated_at_ms DESC);
        CREATE INDEX IF NOT EXISTS idx_peers_owner
            ON peers(owner_user_id, updated_at_ms DESC);
        CREATE INDEX IF NOT EXISTS idx_peers_board
            ON peers(board_id);

        CREATE TABLE IF NOT EXISTS peer_contexts (
            peer_slug TEXT NOT NULL,
            context_id TEXT NOT NULL,
            session_id TEXT NOT NULL UNIQUE,
            cwd TEXT NOT NULL,
            memory_namespace TEXT NOT NULL,
            closed INTEGER NOT NULL DEFAULT 0,
            share_history_json TEXT,
            read_parent INTEGER NOT NULL DEFAULT 0,
            initial_permission TEXT,
            created_at_ms INTEGER NOT NULL,
            updated_at_ms INTEGER NOT NULL,
            PRIMARY KEY (peer_slug, context_id),
            FOREIGN KEY (peer_slug) REFERENCES peers(slug) ON DELETE CASCADE
        );
        CREATE INDEX IF NOT EXISTS idx_peer_contexts_session
            ON peer_contexts(session_id);

        CREATE TABLE IF NOT EXISTS peer_host_tools (
            scope_key TEXT PRIMARY KEY,
            version INTEGER NOT NULL DEFAULT 1,
            tools_json TEXT NOT NULL,
            generic_tools_json TEXT,
            call_timeout_ms INTEGER NOT NULL,
            approval_ttl_secs INTEGER NOT NULL,
            max_result_bytes INTEGER NOT NULL,
            updated_at_ms INTEGER NOT NULL
        );
        ",
    )?;
    ensure_column(conn, "sessions", "work_mode", "TEXT")?;
    ensure_column(conn, "sessions", "channel", "TEXT")?;
    conn.execute_batch(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_workspace_channel
         ON sessions(owner_user_id, profile_id, workspace_root, IFNULL(team_workspace_id, ''), channel)
         WHERE channel IS NOT NULL;",
    )?;
    ensure_column(conn, "sessions", "active_leaf_id", "TEXT")?;
    ensure_column(conn, "sessions", "pending_branch_summary", "TEXT")?;
    ensure_column(
        conn,
        "messages",
        "citations_json",
        "TEXT NOT NULL DEFAULT '[]'",
    )?;
    ensure_column(conn, "messages", "parent_id", "TEXT")?;
    ensure_column(conn, "messages", "branch_summary", "TEXT")?;
    ensure_column(conn, "goals", "delivery_channel_id", "TEXT")?;
    ensure_column(conn, "goals", "delivery_chat_id", "TEXT")?;
    ensure_column(conn, "goals", "timezone", "TEXT")?;
    ensure_column(conn, "goals", "last_delivery_status", "TEXT")?;
    ensure_column(conn, "goals", "last_delivery_error", "TEXT")?;
    ensure_column(conn, "goals", "trigger_json", "TEXT")?;
    ensure_column(conn, "goals", "trigger_cursor", "TEXT")?;
    ensure_column(conn, "goals", "last_checked_at_ms", "INTEGER")?;
    Ok(())
}

fn ensure_column(conn: &Connection, table: &str, column: &str, col_def: &str) -> Result<()> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let exists = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .filter_map(std::result::Result::ok)
        .any(|name| name == column);
    if !exists {
        conn.execute_batch(&format!(
            "ALTER TABLE {table} ADD COLUMN {column} {col_def};"
        ))?;
    }
    Ok(())
}

/// Generate a cryptographically random 32-byte URL-safe token.
pub fn generate_token() -> String {
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// Lowercase hex SHA-256 digest for storing tokens at rest.
pub fn sha256_hex(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Constant-time string comparison.
pub fn ct_eq(a: &str, b: &str) -> bool {
    a.as_bytes().ct_eq(b.as_bytes()).into()
}

pub fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

pub fn ms_to_utc(ms: i64) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(ms).unwrap_or_else(Utc::now)
}

pub fn normalize_email(raw: &str) -> Result<String> {
    let email = raw.trim().to_ascii_lowercase();
    let Some((local, domain)) = email.split_once('@') else {
        eyre::bail!("valid email address is required");
    };
    if local.is_empty() || domain.is_empty() || domain.contains('@') || email.len() > 254 {
        eyre::bail!("valid email address is required");
    }
    Ok(email)
}

pub fn mask_secret(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.chars().count() <= 8 {
        "••••••••".to_string()
    } else {
        let prefix: String = trimmed.chars().take(4).collect();
        let mut suffix_chars: Vec<char> = trimmed.chars().rev().take(4).collect();
        suffix_chars.reverse();
        let suffix: String = suffix_chars.into_iter().collect();
        format!("{prefix}…{suffix}")
    }
}

pub fn ensure_private_dir(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path)
        .with_context(|| format!("failed to create directory {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

pub fn set_private_file_mode(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if path.exists() {
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use octos_ui_protocol::{McpTransport, TeamSeat, UserRole};

    #[test]
    fn end_to_end_store_lifecycle() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();

        // Auth: users, sessions, one-time login links, admin token
        let admin = store
            .create_user("admin@octos.local", "Admin", UserRole::Admin)
            .unwrap();
        let alice = store
            .create_user("alice@example.com", "Alice", UserRole::User)
            .unwrap();
        assert_eq!(store.list_users().unwrap().len(), 2);

        let (link_tok, _exp) = store.create_login_link(&alice.id, 3600).unwrap();
        let uid = store.consume_login_link(&link_tok).unwrap();
        assert_eq!(uid.as_deref(), Some(alice.id.as_str()));
        // Single-use: second consume returns None
        assert_eq!(store.consume_login_link(&link_tok).unwrap(), None);

        let sess_tok = store
            .create_auth_session(&alice.id, UserRole::User, false, 3600)
            .unwrap();
        let auth_sess = store.get_auth_session(&sess_tok).unwrap().unwrap();
        assert_eq!(auth_sess.user_id, alice.id);
        store.revoke_auth_session(&sess_tok).unwrap();
        assert!(store.get_auth_session(&sess_tok).unwrap().is_none());

        let admin_tok = store.rotate_admin_token().unwrap();
        assert!(store.verify_admin_token(&admin_tok).unwrap());
        assert!(!store.verify_admin_token("wrong-token").unwrap());

        // Sessions + JSONL mirror + fork + rollback
        let (sess, created) = store
            .open_or_create_session(None, &alice.id, "default", "/tmp/ws", None, Some("Test"))
            .unwrap();
        assert!(created);
        store
            .update_session_model(&sess.session_id, Some("model"), Some("high"))
            .unwrap();
        let selected = store.get_session(&sess.session_id).unwrap().unwrap();
        assert_eq!(selected.effort.as_deref(), Some("high"));
        store
            .update_session_model(&sess.session_id, None, None)
            .unwrap();
        let reset = store.get_session(&sess.session_id).unwrap().unwrap();
        assert_eq!(reset.model.as_deref(), Some("model"));
        assert_eq!(reset.effort, None);
        let m1 = store
            .append_message(
                &sess.session_id,
                Some("t1"),
                "user",
                "hello",
                None,
                &[],
                &[],
                None,
            )
            .unwrap();
        let m2 = store
            .append_message(
                &sess.session_id,
                Some("t1"),
                "assistant",
                "world",
                Some("thinking"),
                &[],
                &[],
                None,
            )
            .unwrap();
        assert_eq!(m1.seq, 1);
        assert_eq!(m2.seq, 2);

        let jsonl = std::fs::read_to_string(
            store
                .sessions_dir()
                .join(format!("{}.jsonl", sess.session_id)),
        )
        .unwrap();
        assert_eq!(jsonl.lines().count(), 2);

        let forked = store
            .fork_session(
                &sess.session_id,
                &alice.id,
                &alice.id,
                Some(1),
                Some("Fork"),
            )
            .unwrap();
        assert_eq!(
            store
                .list_messages_after(&forked.session_id, 0)
                .unwrap()
                .len(),
            1
        );

        store.rollback_session(&sess.session_id, 1).unwrap();
        assert_eq!(
            store
                .list_messages_after(&sess.session_id, 0)
                .unwrap()
                .len(),
            1
        );

        // MCP connector persistence
        let conn = store
            .create_mcp_connector(
                "default",
                "web-tools",
                &McpTransport::Stdio {
                    command: "octos-web-tools".into(),
                    args: vec!["--stdio".into()],
                    env: Default::default(),
                },
                true,
            )
            .unwrap();
        assert_eq!(store.list_mcp_connectors("default").unwrap().len(), 1);
        store.set_mcp_connector_enabled(&conn.id, false).unwrap();
        assert!(!store.get_mcp_connector(&conn.id).unwrap().unwrap().enabled);

        // Team workspaces & conditional seat updates
        store.set_team_owner(&admin.id).unwrap();
        let ws = store
            .create_team_workspace(&admin.id, "Core Repo", None)
            .unwrap();
        let (inv, inv_tok) = store
            .create_invitation(
                &admin.id,
                "alice@example.com",
                &ws.workspace_id,
                TeamSeat::Editor,
            )
            .unwrap();
        assert_eq!(inv.status, "pending");

        let actor = TeamActor {
            user_id: &alice.id,
            created_ms: alice.created_at.timestamp_millis(),
        };
        store
            .accept_invitation(&inv_tok, actor, &alice.email)
            .unwrap();
        let grant = store
            .effective_grant_for_user(actor, &ws.workspace_id)
            .unwrap()
            .unwrap();
        assert_eq!(grant.seat, TeamSeat::Editor);

        // Conditional write conflict check
        let conflict = store.set_member_seat(
            &admin.id,
            &alice.id,
            &ws.workspace_id,
            TeamSeat::Reviewer,
            Some(999),
        );
        assert!(matches!(conflict, Err(TeamError::Conflict(_))));

        store
            .set_member_seat(
                &admin.id,
                &alice.id,
                &ws.workspace_id,
                TeamSeat::Reviewer,
                Some(grant.grant_revision),
            )
            .unwrap();
        let grant2 = store
            .effective_grant_for_user(actor, &ws.workspace_id)
            .unwrap()
            .unwrap();
        assert_eq!(grant2.seat, TeamSeat::Reviewer);

        // Removing member revokes access
        store.remove_member(&admin.id, &alice.id, None).unwrap();
        assert!(
            store
                .effective_grant_for_user(actor, &ws.workspace_id)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn usage_summary_and_session_search() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();

        let (s1, _) = store
            .open_or_create_session(None, "u1", "p1", "/tmp", None, Some("Memory_Fix 100%"))
            .unwrap();
        let (s2, _) = store
            .open_or_create_session(None, "u1", "p1", "/tmp", None, Some("Other Chat"))
            .unwrap();
        let (other_profile, _) = store
            .open_or_create_session(None, "u2", "p2", "/tmp", None, Some("Secret"))
            .unwrap();

        let u1 = octos_ui_protocol::TurnUsage {
            input_tokens: 100,
            output_tokens: 50,
            cache_read_tokens: 40,
            cache_write_tokens: 0,
            ..Default::default()
        };
        let u2 = octos_ui_protocol::TurnUsage {
            input_tokens: 200,
            output_tokens: 30,
            cache_read_tokens: 60,
            cache_write_tokens: 0,
            ..Default::default()
        };
        store
            .append_message(
                &s1.session_id,
                Some("t1"),
                "assistant",
                "Done",
                None,
                &[],
                &[],
                Some(&u1),
            )
            .unwrap();
        store
            .append_message(
                &s2.session_id,
                Some("t2"),
                "assistant",
                "Configured failover route cleanly",
                None,
                &[],
                &[],
                Some(&u2),
            )
            .unwrap();
        store
            .append_message(
                &other_profile.session_id,
                Some("t3"),
                "assistant",
                "failover secret",
                None,
                &[],
                &[],
                Some(&u2),
            )
            .unwrap();

        let summary = store.usage_summary("p1", None).unwrap();
        assert_eq!(summary.totals.input_tokens, 300);
        assert_eq!(summary.totals.output_tokens, 80);
        assert_eq!(summary.totals.cache_read_tokens, 100);
        assert_eq!(summary.totals.turns, 2);
        assert_eq!(summary.daily.len(), 1);

        // Future cutoff excludes existing turns
        let future = store
            .usage_summary("p1", Some(chrono::Utc::now().timestamp() + 3600))
            .unwrap();
        assert_eq!(future.totals.turns, 0);

        // Message search respects profile boundary
        let hits = store.search_sessions("p1", "failover", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].session_id, s2.session_id);
        assert_eq!(hits[0].matched_in, "message");
        assert!(hits[0].snippet.contains("**failover**"));

        // Title search with SQL LIKE wildcards escaped safely
        let title_hits = store.search_sessions("p1", "Memory_Fix 100%", 10).unwrap();
        assert_eq!(title_hits.len(), 1);
        assert_eq!(title_hits[0].session_id, s1.session_id);
        assert_eq!(title_hits[0].matched_in, "title");
    }

    #[test]
    fn mask_secret_handles_non_ascii_utf8_without_panicking() {
        assert_eq!(mask_secret("short"), "••••••••");
        assert_eq!(mask_secret("12345678"), "••••••••");
        assert_eq!(mask_secret("🔑🔑🔑"), "••••••••");
        assert_eq!(mask_secret("密钥测试一二三四"), "••••••••");
        assert_eq!(mask_secret("sk-1234567890abcd"), "sk-1…abcd");
        assert_eq!(mask_secret("密钥测试abcdef尾缀结束"), "密钥测试…尾缀结束");
        assert_eq!(mask_secret("🔑🔐🔒🔓12345🎉🎊🎈🎁"), "🔑🔐🔒🔓…🎉🎊🎈🎁");
    }

    #[test]
    fn profile_model_tracks_the_active_route_when_models_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store.upsert_profile("alice", "Alice", None).unwrap();
        let save = |id: &str, names: &[&str], primary: bool| {
            let models = names.iter().map(|s| s.to_string()).collect::<Vec<_>>();
            store
                .upsert_llm_route(
                    Some(id),
                    "alice",
                    "openai",
                    id,
                    "https://api.openai.com/v1",
                    None,
                    &models,
                    primary,
                )
                .unwrap();
        };
        let active = || store.get_profile("alice").unwrap().unwrap().default_model;
        save("main", &["gpt-5", "gpt-4.1"], true);
        save("backup", &["gpt-4o"], false);
        assert_eq!(active().as_deref(), Some("gpt-5"));
        store
            .set_profile_default_model("alice", "custom", Some("medium"))
            .unwrap();
        save("main", &["gpt-5", "gpt-4.1"], true);
        assert_eq!(active().as_deref(), Some("custom"));
        store
            .set_profile_default_model("alice", "gpt-4.1", None)
            .unwrap();
        save("main", &["gpt-5"], true);
        assert_eq!(active().as_deref(), Some("gpt-5"));
        assert!(store.delete_llm_route_for_profile("main", "alice").unwrap());
        assert_eq!(active().as_deref(), Some("gpt-4o"));
        assert!(
            store
                .get_llm_route("backup")
                .unwrap()
                .unwrap()
                .config
                .is_default
        );
        assert!(
            store
                .delete_llm_route_for_profile("backup", "alice")
                .unwrap()
        );
        assert_eq!(active(), None);
        assert_eq!(
            store
                .get_profile("alice")
                .unwrap()
                .unwrap()
                .default_effort
                .as_deref(),
            Some("medium")
        );
    }

    #[test]
    fn cross_profile_store_isolation_and_team_owner_precheck() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for name in ["octos.db", "octos.db-wal", "octos.db-shm"] {
                let p = dir.path().join(name);
                if p.exists() {
                    let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
                    assert_eq!(mode, 0o600, "{name} should have 0600 permissions");
                }
            }
        }

        // Alice creates an LLM route and MCP connector
        let route = store
            .upsert_llm_route(
                None,
                "alice",
                "openai",
                "Alice OpenAI",
                "https://api.openai.com/v1",
                Some("sk-alice-secret-key-123456"),
                &["gpt-5".into()],
                true,
            )
            .unwrap();

        // Bob cannot overwrite Alice's route via ON CONFLICT(id)
        let err = store.upsert_llm_route(
            Some(&route.id),
            "bob",
            "openai",
            "Hijacked",
            "https://attacker.example/v1",
            None,
            &["gpt-5".into()],
            true,
        );
        assert!(err.is_err());

        // Alice's route remains intact with original base_url and api_key
        let intact = store
            .get_llm_route_for_profile(&route.id, "alice")
            .unwrap()
            .unwrap();
        assert_eq!(intact.config.base_url, "https://api.openai.com/v1");
        assert_eq!(
            intact.api_key.as_deref(),
            Some("sk-alice-secret-key-123456")
        );
        assert!(
            store
                .get_llm_route_for_profile(&route.id, "bob")
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .delete_llm_route_for_profile(&route.id, "bob")
                .is_err()
        );
        assert!(store.select_llm_route(&route.id, "bob").is_err());

        // Changing base_url on own route without supplying a new api_key clears stored api_key
        store
            .upsert_llm_route(
                Some(&route.id),
                "alice",
                "openai",
                "Alice Changed URL",
                "https://other.example/v1",
                None,
                &["gpt-5".into()],
                true,
            )
            .unwrap();
        let after_url_change = store
            .get_llm_route_for_profile(&route.id, "alice")
            .unwrap()
            .unwrap();
        assert!(after_url_change.api_key.is_none());

        // Cross-profile MCP connector isolation
        let conn = store
            .create_mcp_connector(
                "alice",
                "alice-mcp",
                &McpTransport::Http {
                    url: "https://example.invalid/mcp".into(),
                    headers: Default::default(),
                },
                true,
            )
            .unwrap();
        assert!(
            store
                .get_mcp_connector_for_profile(&conn.id, "bob")
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .update_mcp_connector_for_profile(&conn.id, "bob", Some("pwned"), None, None)
                .is_err()
        );
        assert!(
            store
                .set_mcp_connector_enabled_for_profile(&conn.id, "bob", false)
                .is_err()
        );
        assert!(
            store
                .delete_mcp_connector_for_profile(&conn.id, "bob")
                .is_err()
        );

        // Non-owner create_team_workspace must reject BEFORE creating root_path on disk
        let owner = store
            .create_user("owner@example.com", "Owner", UserRole::Admin)
            .unwrap();
        let outsider = store
            .create_user("outsider@example.com", "Outsider", UserRole::User)
            .unwrap();
        store.set_team_owner(&owner.id).unwrap();
        let forbidden_dir = dir.path().join("must-not-be-created");
        let res = store.create_team_workspace(
            &outsider.id,
            "Unauthorized",
            Some(&forbidden_dir.to_string_lossy()),
        );
        assert!(matches!(res, Err(TeamError::NotOwner)));
        assert!(
            !forbidden_dir.exists(),
            "non-owner create_team_workspace must not create directories on disk"
        );
    }

    #[test]
    fn secrets_encrypted_at_rest_with_legacy_upgrade_and_tamper_detection() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();

        #[cfg(unix)]
        if std::env::var_os(crypto::ENV_MASTER_KEY).is_none_or(|v| v.is_empty()) {
            use std::os::unix::fs::PermissionsExt;
            let key_path = dir.path().join("master.key");
            assert!(key_path.is_file(), "master.key should be created");
            let mode = std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "master.key should have 0600 permissions");
        }

        let secret_key = "sk-live-secret-api-key-99887766"; // gitleaks:allow
        let route = store
            .upsert_llm_route(
                None,
                "default",
                "openai",
                "Primary OpenAI",
                "https://api.openai.com/v1",
                Some(secret_key),
                &["gpt-5".into()],
                true,
            )
            .unwrap();
        assert!(route.has_api_key);
        assert_eq!(route.api_key_masked.as_deref(), Some("sk-l…7766"));

        let bearer_token = "Bearer super-secret-mcp-token-445566";
        let mut headers = std::collections::BTreeMap::new();
        headers.insert("Authorization".to_string(), bearer_token.to_string());
        let mcp = store
            .create_mcp_connector(
                "default",
                "private-mcp",
                &McpTransport::Http {
                    url: "https://mcp.internal.example/rpc".into(),
                    headers,
                },
                true,
            )
            .unwrap();

        // Inspect raw SQLite rows directly on disk to confirm ciphertext storage.
        let raw_db = Connection::open(dir.path().join("octos.db")).unwrap();
        let stored_api_key: String = raw_db
            .query_row(
                "SELECT api_key FROM llm_routes WHERE id = ?1",
                rusqlite::params![route.id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            stored_api_key.starts_with(crypto::CIPHERTEXT_PREFIX),
            "llm_routes.api_key must be encrypted on disk"
        );
        assert!(!stored_api_key.contains(secret_key));
        assert!(!stored_api_key.contains("99887766"));

        let stored_transport: String = raw_db
            .query_row(
                "SELECT transport_json FROM mcp_connectors WHERE id = ?1",
                rusqlite::params![mcp.id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            stored_transport.starts_with(crypto::CIPHERTEXT_PREFIX),
            "mcp_connectors.transport_json must be encrypted on disk"
        );
        assert!(!stored_transport.contains(bearer_token));
        assert!(!stored_transport.contains("445566"));

        // Store APIs return decrypted secrets and proper masked display.
        let loaded_route = store.get_llm_route(&route.id).unwrap().unwrap();
        assert_eq!(loaded_route.api_key.as_deref(), Some(secret_key));
        assert!(loaded_route.config.has_api_key);
        assert_eq!(
            loaded_route.config.api_key_masked.as_deref(),
            Some("sk-l…7766")
        );

        let loaded_mcp = store.get_mcp_connector(&mcp.id).unwrap().unwrap();
        match &loaded_mcp.transport {
            McpTransport::Http { url, headers } => {
                assert_eq!(url, "https://mcp.internal.example/rpc");
                assert_eq!(
                    headers.get("Authorization").map(String::as_str),
                    Some(bearer_token)
                );
            }
            other => panic!("unexpected transport: {other:?}"),
        }

        // Updating MCP connector keeps transport_json encrypted on disk.
        let mut updated_headers = std::collections::BTreeMap::new();
        updated_headers.insert("Authorization".into(), "Bearer rotated-token-7788".into());
        store
            .update_mcp_connector_for_profile(
                &mcp.id,
                "default",
                None,
                Some(&McpTransport::Http {
                    url: "https://mcp.internal.example/v2".into(),
                    headers: updated_headers,
                }),
                None,
            )
            .unwrap();
        let stored_updated: String = raw_db
            .query_row(
                "SELECT transport_json FROM mcp_connectors WHERE id = ?1",
                rusqlite::params![mcp.id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(stored_updated.starts_with(crypto::CIPHERTEXT_PREFIX));
        assert!(!stored_updated.contains("rotated-token-7788"));

        // Legacy unencrypted rows still read cleanly and upgrade on next write.
        let now = now_ms();
        raw_db
            .execute(
                "INSERT INTO llm_routes (id, profile_id, provider, label, base_url, api_key, models_json, is_default, updated_at_ms)
                 VALUES ('llm_legacy', 'default', 'openai', 'Legacy', 'https://legacy.example/v1', 'sk-legacy-plain-1234', '[\"gpt-5\"]', 0, ?1)",
                rusqlite::params![now],
            )
            .unwrap();
        raw_db
            .execute(
                "INSERT INTO mcp_connectors (id, profile_id, name, transport_json, enabled, created_at_ms, updated_at_ms)
                 VALUES ('mcp_legacy', 'default', 'legacy-mcp', '{\"type\":\"http\",\"url\":\"https://legacy.mcp\",\"headers\":{\"X-Key\":\"legacy-tok\"}}', 1, ?1, ?1)",
                rusqlite::params![now],
            )
            .unwrap();

        let legacy_route = store.get_llm_route("llm_legacy").unwrap().unwrap();
        assert_eq!(
            legacy_route.api_key.as_deref(),
            Some("sk-legacy-plain-1234")
        );
        let legacy_mcp = store.get_mcp_connector("mcp_legacy").unwrap().unwrap();
        match legacy_mcp.transport {
            McpTransport::Http { url, headers } => {
                assert_eq!(url, "https://legacy.mcp");
                assert_eq!(headers.get("X-Key").map(String::as_str), Some("legacy-tok"));
            }
            other => panic!("unexpected legacy transport: {other:?}"),
        }

        // Upgrading legacy MCP row encrypts it on write.
        store
            .update_mcp_connector("mcp_legacy", Some("legacy-mcp-v2"), None, None)
            .unwrap();
        let upgraded_mcp: String = raw_db
            .query_row(
                "SELECT transport_json FROM mcp_connectors WHERE id = 'mcp_legacy'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(upgraded_mcp.starts_with(crypto::CIPHERTEXT_PREFIX));
        assert!(!upgraded_mcp.contains("legacy-tok"));

        // Re-opening store with the persisted master.key decrypts cleanly.
        drop(store);
        let reopened = Store::open(dir.path()).unwrap();
        assert_eq!(
            reopened
                .get_llm_route(&route.id)
                .unwrap()
                .unwrap()
                .api_key
                .as_deref(),
            Some(secret_key)
        );

        // Tampering with encrypted rows propagates an error cleanly.
        raw_db
            .execute(
                "UPDATE llm_routes SET api_key = 'enc:v1:AAAAAAAAAAAAAAAAAAAAAA==' WHERE id = ?1",
                rusqlite::params![route.id],
            )
            .unwrap();
        assert!(reopened.get_llm_route(&route.id).is_err());
        assert!(reopened.list_llm_routes("default").is_err());

        raw_db
            .execute(
                "UPDATE mcp_connectors SET transport_json = 'enc:v1:AAAAAAAAAAAAAAAAAAAAAA==' WHERE id = ?1",
                rusqlite::params![mcp.id],
            )
            .unwrap();
        assert!(reopened.get_mcp_connector(&mcp.id).is_err());
        assert!(reopened.list_mcp_connectors("default").is_err());
    }

    #[test]
    fn wal_reads_do_not_block_while_write_lock_is_held() {
        let dir = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(Store::open(dir.path()).unwrap());

        store
            .upsert_profile("p1", "Profile One", Some("/tmp"))
            .unwrap();
        let (sess, _) = store
            .open_or_create_session(None, "u1", "p1", "/tmp", None, Some("WAL Concurrency"))
            .unwrap();

        // Hold the write connection mutex with an active uncommitted IMMEDIATE transaction.
        let mut write_guard = store.lock_conn();
        let write_tx = write_guard
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        write_tx
            .execute(
                "UPDATE profiles SET name = 'Profile Updated' WHERE id = 'p1'",
                [],
            )
            .unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        let reader_store = std::sync::Arc::clone(&store);
        let sid = sess.session_id.clone();

        let reader = std::thread::spawn(move || {
            for _ in 0..8 {
                let sessions = reader_store
                    .list_sessions(Some("u1"), None, None, 10, 0)
                    .unwrap();
                assert_eq!(sessions.len(), 1);
                assert_eq!(sessions[0].session_id, sid);

                let profile = reader_store.get_profile("p1").unwrap().unwrap();
                assert_eq!(profile.name, "Profile One");
            }
            tx.send(()).unwrap();
        });

        rx.recv_timeout(std::time::Duration::from_secs(5))
            .expect("WAL reads blocked while write connection lock was held");

        write_tx.commit().unwrap();
        drop(write_guard);
        reader.join().unwrap();

        // After commit, subsequent read sees the committed write immediately.
        assert_eq!(
            store.get_profile("p1").unwrap().unwrap().name,
            "Profile Updated"
        );
    }

    #[test]
    fn signing_secret_uses_read_pool_is_encrypted_at_rest_and_reads_legacy_plaintext() {
        let dir = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(Store::open(dir.path()).unwrap());

        let first = store.get_or_create_signing_secret().unwrap();
        assert!(!first.is_empty());
        assert_eq!(store.get_or_create_signing_secret().unwrap(), first);

        // Stored value on disk must be encrypted with `enc:v1:`.
        let raw_db = Connection::open(dir.path().join("octos.db")).unwrap();
        let stored: String = raw_db
            .query_row(
                "SELECT value FROM kv_meta WHERE key = 'preview_signing_secret'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            stored.starts_with(crypto::CIPHERTEXT_PREFIX),
            "preview_signing_secret must be encrypted at rest"
        );
        assert!(!stored.contains(&first));

        // Hit path uses read_conn() and succeeds even while write lock is held.
        let _write_guard = store.lock_conn();
        let (tx, rx) = std::sync::mpsc::channel();
        let reader_store = std::sync::Arc::clone(&store);
        let expected = first.clone();
        let handle = std::thread::spawn(move || {
            assert_eq!(
                reader_store.get_or_create_signing_secret().unwrap(),
                expected
            );
            tx.send(()).unwrap();
        });
        rx.recv_timeout(std::time::Duration::from_secs(5))
            .expect("get_or_create_signing_secret hit path blocked on write lock");
        drop(_write_guard);
        handle.join().unwrap();

        // Legacy plaintext signing_secret row reads transparently.
        raw_db
            .execute(
                "UPDATE kv_meta SET value = 'legacy-signing-secret-plain' WHERE key = 'preview_signing_secret'",
                [],
            )
            .unwrap();
        assert_eq!(
            store.get_or_create_signing_secret().unwrap(),
            "legacy-signing-secret-plain"
        );
    }
}
