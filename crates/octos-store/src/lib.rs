//! Unified minimal SQLite + JSONL persistence store for `octos`.
//!
//! Stores:
//! - Users, auth sessions, one-time login links, and admin bootstrap token (`auth`)
//! - Chat sessions, messages (SQLite + JSONL mirror), and approval scopes (`session`)
//! - Profiles, LLM routes, and external MCP connector configs (`config`)
//! - Minimal team workspaces, invitations, and per-workspace seat grants (`team`)

pub mod auth;
pub mod config;
pub mod goal;
pub mod session;
pub mod team;

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use base64::Engine as _;
use chrono::{DateTime, Utc};
use eyre::{Result, WrapErr};
use rand::RngCore;
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

pub use auth::{AuthSessionRecord, StoreError};
pub use config::LlmRouteSecret;
pub use goal::{DEFAULT_GOAL_MAX_TURNS, GoalPatch, cron_is_due, validate_cron_expr};
pub use team::{EffectiveGrant, TeamActor, TeamError};

/// Single unified persistence handle backed by SQLite (WAL) + JSONL session transcripts.
pub struct Store {
    conn: Mutex<Connection>,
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

        Ok(Self {
            conn: Mutex::new(conn),
            data_dir,
        })
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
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

    pub(crate) fn lock_conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn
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
            last_summary TEXT,
            last_error TEXT,
            last_run_at_ms INTEGER,
            created_at_ms INTEGER NOT NULL,
            updated_at_ms INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_goals_profile ON goals(profile_id, updated_at_ms DESC);
        CREATE INDEX IF NOT EXISTS idx_goals_status ON goals(status, updated_at_ms ASC);
        ",
    )?;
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
            .fork_session(&sess.session_id, &alice.id, Some(1), Some("Fork"))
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
        };
        let u2 = octos_ui_protocol::TurnUsage {
            input_tokens: 200,
            output_tokens: 30,
            cache_read_tokens: 60,
            cache_write_tokens: 0,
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
}
