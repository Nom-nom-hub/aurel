//! SQLite persistence for AUREL.
//!
//! A single connection guarded by a mutex is enough for the CLI workload and
//! keeps transactions simple. Migrations are versioned, ordered and applied
//! inside a transaction.

use aurel_protocol::{
    AgentState, ChatMessage, PermissionClass, PermissionDecision, Plan, Role, TokenUsage, ToolCall,
    ToolResult,
};
use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;
use uuid::Uuid;

/// Storage-layer errors.
#[derive(Debug, thiserror::Error)]
pub enum StorageError {
    #[error("storage I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("could not encode/decode stored data: {0}")]
    Codec(String),
    #[error("stored data is invalid: {0}")]
    Data(String),
    #[error("storage lock is poisoned")]
    LockPoisoned,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Session {
    pub id: String,
    pub title: String,
    pub project_root: String,
    pub provider: String,
    pub model: String,
    pub created_at: String,
    pub updated_at: String,
    pub status: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct StoredMessage {
    pub id: i64,
    pub session_id: String,
    pub message: ChatMessage,
    pub created_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentStateRecord {
    pub id: i64,
    pub session_id: String,
    pub state: AgentState,
    pub previous_state: Option<AgentState>,
    pub iteration: u32,
    pub created_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolCallRecord {
    pub id: String,
    pub session_id: String,
    pub name: String,
    pub arguments: String,
    pub status: String,
    pub created_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolResultRecord {
    pub id: i64,
    pub session_id: String,
    pub tool_call_id: String,
    pub content: String,
    pub is_error: bool,
    pub truncated: bool,
    pub created_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlanRecord {
    pub id: i64,
    pub session_id: String,
    pub content: String,
    pub status: String,
    pub created_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PermissionDecisionRecord {
    pub id: i64,
    pub session_id: String,
    pub tool_call_id: String,
    pub tool_name: String,
    pub permissions: Vec<PermissionClass>,
    pub decision: PermissionDecision,
    pub source: String,
    pub created_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PermissionGrantRecord {
    pub project_root: String,
    pub permission: PermissionClass,
    pub scope: String,
    pub session_id: String,
    pub created_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileChangeRecord {
    pub id: i64,
    pub session_id: String,
    pub path: String,
    pub change_type: String,
    pub before_hash: Option<String>,
    pub after_hash: Option<String>,
    pub created_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct StoredPlan {
    pub id: i64,
    pub session_id: String,
    pub plan: Plan,
    pub created_at: String,
    pub updated_at: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CheckpointRecord {
    pub id: i64,
    pub session_id: String,
    pub plan_id: i64,
    pub step_index: u32,
    pub note: String,
    pub created_at: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JournalEntry {
    pub id: i64,
    pub session_id: String,
    pub tool_call_id: String,
    pub path: String,
    pub change_type: String,
    pub before_image: Option<Vec<u8>>,
    pub after_image: Option<Vec<u8>>,
    pub before_hash: Option<String>,
    pub after_hash: Option<String>,
    pub rolled_back: bool,
    pub created_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct UsageRecord {
    pub id: i64,
    pub session_id: String,
    pub provider: String,
    pub model: String,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
    pub created_at: String,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct UsageTotals {
    pub calls: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub calls_without_usage: u64,
}

struct Migration {
    version: i64,
    name: &'static str,
    sql: &'static str,
}

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "core runtime tables",
        sql: r#"
CREATE TABLE sessions (
    id TEXT PRIMARY KEY,
    title TEXT NOT NULL DEFAULT '',
    project_root TEXT NOT NULL,
    provider TEXT NOT NULL,
    model TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'active'
);

CREATE TABLE messages (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    role TEXT NOT NULL,
    content TEXT NOT NULL,
    tool_calls_json TEXT NOT NULL DEFAULT '[]',
    tool_call_id TEXT,
    name TEXT,
    created_at TEXT NOT NULL
);

CREATE TABLE agent_states (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    state TEXT NOT NULL,
    previous_state TEXT,
    iteration INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL
);

CREATE TABLE tool_calls (
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    arguments_json TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'requested',
    created_at TEXT NOT NULL
);

CREATE TABLE tool_results (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    tool_call_id TEXT NOT NULL,
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    content TEXT NOT NULL,
    is_error INTEGER NOT NULL DEFAULT 0,
    truncated INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL
);

CREATE TABLE plans (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    content TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'draft',
    created_at TEXT NOT NULL
);

CREATE TABLE permission_decisions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    tool_call_id TEXT NOT NULL,
    tool_name TEXT NOT NULL,
    permissions TEXT NOT NULL,
    decision TEXT NOT NULL,
    source TEXT NOT NULL,
    created_at TEXT NOT NULL
);

CREATE TABLE file_changes (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    path TEXT NOT NULL,
    change_type TEXT NOT NULL,
    before_hash TEXT,
    after_hash TEXT,
    created_at TEXT NOT NULL
);

CREATE TABLE model_usage (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    provider TEXT NOT NULL,
    model TEXT NOT NULL,
    input_tokens INTEGER,
    output_tokens INTEGER,
    total_tokens INTEGER,
    created_at TEXT NOT NULL
);
"#,
    },
    Migration {
        version: 2,
        name: "durable permission grants and query indexes",
        sql: r#"
CREATE TABLE permission_grants (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    project_root TEXT NOT NULL,
    permission TEXT NOT NULL,
    scope TEXT NOT NULL,
    session_id TEXT NOT NULL DEFAULT '',
    created_at TEXT NOT NULL,
    UNIQUE(project_root, permission, scope, session_id)
);

CREATE INDEX idx_sessions_project_updated ON sessions(project_root, updated_at DESC);
CREATE INDEX idx_messages_session ON messages(session_id, id);
CREATE INDEX idx_agent_states_session ON agent_states(session_id, id);
CREATE INDEX idx_tool_calls_session ON tool_calls(session_id, created_at);
CREATE INDEX idx_tool_results_session ON tool_results(session_id, id);
CREATE INDEX idx_model_usage_session ON model_usage(session_id, id);
CREATE INDEX idx_permission_decisions_session ON permission_decisions(session_id, id);
"#,
    },
    Migration {
        version: 3,
        name: "phase 3 plans, checkpoints and patch journal",
        sql: r#"
ALTER TABLE plans ADD COLUMN updated_at TEXT;

CREATE TABLE patch_journal (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    tool_call_id TEXT NOT NULL,
    path TEXT NOT NULL,
    change_type TEXT NOT NULL,
    before_image BLOB,
    after_image BLOB,
    before_hash TEXT,
    after_hash TEXT,
    rolled_back INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL
);

CREATE INDEX idx_patch_journal_session ON patch_journal(session_id, id);

CREATE TABLE checkpoints (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    plan_id INTEGER NOT NULL,
    step_index INTEGER NOT NULL,
    note TEXT NOT NULL DEFAULT '',
    created_at TEXT NOT NULL
);

CREATE INDEX idx_checkpoints_session ON checkpoints(session_id, id);
"#,
    },
];

/// Thread-safe handle to the SQLite store.
pub struct Storage {
    conn: Mutex<Connection>,
}

impl Storage {
    /// Open (or create) the database file and apply pending migrations.
    pub fn open(path: &Path) -> Result<Self, StorageError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let conn = Connection::open(path)?;
        Self::from_connection(conn)
    }

    /// In-memory database, used by tests and ephemeral runs.
    pub fn open_in_memory() -> Result<Self, StorageError> {
        let conn = Connection::open_in_memory()?;
        Self::from_connection(conn)
    }

    fn from_connection(mut conn: Connection) -> Result<Self, StorageError> {
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        // WAL improves durability and concurrency on file databases. In-memory
        // databases report "memory" and keep their default journal mode.
        let _: String = conn.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
        create_migration_table(&conn)?;
        let current = schema_version_on(&conn)?;
        for migration in MIGRATIONS.iter().filter(|m| m.version > current) {
            let tx = conn.transaction()?;
            tx.execute_batch(migration.sql)?;
            tx.execute(
                "INSERT INTO schema_migrations (version, name, applied_at) VALUES (?1, ?2, ?3)",
                params![migration.version, migration.name, now()],
            )?;
            tx.commit()?;
        }
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Connection>, StorageError> {
        self.conn.lock().map_err(|_| StorageError::LockPoisoned)
    }

    /// Highest applied migration version.
    pub fn schema_version(&self) -> Result<i64, StorageError> {
        let conn = self.lock()?;
        schema_version_on(&conn)
    }

    /// Create a session with a generated UUID.
    pub fn create_session(
        &self,
        project_root: &Path,
        provider: &str,
        model: &str,
    ) -> Result<Session, StorageError> {
        let id = Uuid::new_v4().to_string();
        let timestamp = now();
        let root = project_root.to_string_lossy().to_string();
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO sessions (id, title, project_root, provider, model, created_at, updated_at, status)
             VALUES (?1, '', ?2, ?3, ?4, ?5, ?5, 'active')",
            params![id, root, provider, model, timestamp],
        )?;
        Ok(Session {
            id,
            title: String::new(),
            project_root: root,
            provider: provider.to_string(),
            model: model.to_string(),
            created_at: timestamp.clone(),
            updated_at: timestamp,
            status: "active".into(),
        })
    }

    pub fn get_session(&self, id: &str) -> Result<Option<Session>, StorageError> {
        let conn = self.lock()?;
        conn.query_row(
            "SELECT id, title, project_root, provider, model, created_at, updated_at, status
             FROM sessions WHERE id = ?1",
            params![id],
            row_to_session,
        )
        .optional()
        .map_err(StorageError::from)
    }

    /// Most recently updated session, optionally scoped to a project root.
    pub fn latest_session(
        &self,
        project_root: Option<&Path>,
    ) -> Result<Option<Session>, StorageError> {
        let conn = self.lock()?;
        let session = match project_root {
            Some(root) => {
                let root = root.to_string_lossy().to_string();
                conn.query_row(
                    "SELECT id, title, project_root, provider, model, created_at, updated_at, status
                     FROM sessions WHERE project_root = ?1 ORDER BY updated_at DESC, rowid DESC LIMIT 1",
                    params![root],
                    row_to_session,
                )
                .optional()?
            }
            None => conn
                .query_row(
                    "SELECT id, title, project_root, provider, model, created_at, updated_at, status
                     FROM sessions ORDER BY updated_at DESC, rowid DESC LIMIT 1",
                    [],
                    row_to_session,
                )
                .optional()?,
        };
        Ok(session)
    }

    /// Sessions ordered by most recent update first.
    pub fn list_sessions(&self, limit: u32) -> Result<Vec<Session>, StorageError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT id, title, project_root, provider, model, created_at, updated_at, status
             FROM sessions ORDER BY updated_at DESC, rowid DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit], row_to_session)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StorageError::from)
    }

    pub fn update_session_title(&self, id: &str, title: &str) -> Result<(), StorageError> {
        let conn = self.lock()?;
        conn.execute(
            "UPDATE sessions SET title = ?2, updated_at = ?3 WHERE id = ?1",
            params![id, title, now()],
        )?;
        Ok(())
    }

    pub fn update_session_model(
        &self,
        id: &str,
        provider: &str,
        model: &str,
    ) -> Result<(), StorageError> {
        let conn = self.lock()?;
        conn.execute(
            "UPDATE sessions SET provider = ?2, model = ?3, updated_at = ?4 WHERE id = ?1",
            params![id, provider, model, now()],
        )?;
        Ok(())
    }

    pub fn touch_session(&self, id: &str) -> Result<(), StorageError> {
        let conn = self.lock()?;
        conn.execute(
            "UPDATE sessions SET updated_at = ?2 WHERE id = ?1",
            params![id, now()],
        )?;
        Ok(())
    }

    /// Append a message to a session.
    pub fn add_message(
        &self,
        session_id: &str,
        message: &ChatMessage,
    ) -> Result<i64, StorageError> {
        let calls_json = serde_json::to_string(&message.tool_calls)
            .map_err(|e| StorageError::Codec(e.to_string()))?;
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO messages (session_id, role, content, tool_calls_json, tool_call_id, name, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                session_id,
                message.role.as_str(),
                message.content,
                calls_json,
                message.tool_call_id,
                message.name,
                now()
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn list_messages(&self, session_id: &str) -> Result<Vec<StoredMessage>, StorageError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT id, session_id, role, content, tool_calls_json, tool_call_id, name, created_at
             FROM messages WHERE session_id = ?1 ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(params![session_id], |row| {
            let id: i64 = row.get(0)?;
            let session_id: String = row.get(1)?;
            let role_text: String = row.get(2)?;
            let content: String = row.get(3)?;
            let calls_json: String = row.get(4)?;
            let tool_call_id: Option<String> = row.get(5)?;
            let name: Option<String> = row.get(6)?;
            let created_at: String = row.get(7)?;
            Ok((
                id,
                session_id,
                role_text,
                content,
                calls_json,
                tool_call_id,
                name,
                created_at,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, session_id, role_text, content, calls_json, tool_call_id, name, created_at) =
                row?;
            let role = role_from_str(&role_text)
                .ok_or_else(|| StorageError::Data(format!("unknown message role '{role_text}'")))?;
            let tool_calls: Vec<ToolCall> = serde_json::from_str(&calls_json)
                .map_err(|e| StorageError::Data(format!("invalid tool_calls JSON: {e}")))?;
            out.push(StoredMessage {
                id,
                session_id,
                message: ChatMessage {
                    role,
                    content,
                    tool_calls,
                    tool_call_id,
                    name,
                },
                created_at,
            });
        }
        Ok(out)
    }

    pub fn record_agent_state(
        &self,
        session_id: &str,
        state: AgentState,
        previous: Option<AgentState>,
        iteration: u32,
    ) -> Result<i64, StorageError> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO agent_states (session_id, state, previous_state, iteration, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                session_id,
                state.as_str(),
                previous.map(|s| s.as_str()),
                iteration,
                now()
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn list_agent_states(
        &self,
        session_id: &str,
    ) -> Result<Vec<AgentStateRecord>, StorageError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT id, session_id, state, previous_state, iteration, created_at
             FROM agent_states WHERE session_id = ?1 ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(params![session_id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, String>(5)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, session_id, state_text, previous_text, iteration, created_at) = row?;
            let state = state_from_str(&state_text)
                .ok_or_else(|| StorageError::Data(format!("unknown agent state '{state_text}'")))?;
            let previous_state =
                match previous_text {
                    Some(text) => Some(state_from_str(&text).ok_or_else(|| {
                        StorageError::Data(format!("unknown agent state '{text}'"))
                    })?),
                    None => None,
                };
            out.push(AgentStateRecord {
                id,
                session_id,
                state,
                previous_state,
                iteration: iteration.max(0) as u32,
                created_at,
            });
        }
        Ok(out)
    }

    pub fn record_tool_call(&self, session_id: &str, call: &ToolCall) -> Result<(), StorageError> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT OR REPLACE INTO tool_calls (id, session_id, name, arguments_json, status, created_at)
             VALUES (?1, ?2, ?3, ?4, 'requested', ?5)",
            params![call.id, session_id, call.name, call.arguments, now()],
        )?;
        Ok(())
    }

    pub fn update_tool_call_status(&self, id: &str, status: &str) -> Result<(), StorageError> {
        let conn = self.lock()?;
        conn.execute(
            "UPDATE tool_calls SET status = ?2 WHERE id = ?1",
            params![id, status],
        )?;
        Ok(())
    }

    pub fn list_tool_calls(&self, session_id: &str) -> Result<Vec<ToolCallRecord>, StorageError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT id, session_id, name, arguments_json, status, created_at
             FROM tool_calls WHERE session_id = ?1 ORDER BY created_at ASC, rowid ASC",
        )?;
        let rows = stmt.query_map(params![session_id], |row| {
            Ok(ToolCallRecord {
                id: row.get(0)?,
                session_id: row.get(1)?,
                name: row.get(2)?,
                arguments: row.get(3)?,
                status: row.get(4)?,
                created_at: row.get(5)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StorageError::from)
    }

    pub fn record_tool_result(
        &self,
        session_id: &str,
        result: &ToolResult,
    ) -> Result<i64, StorageError> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO tool_results (tool_call_id, session_id, content, is_error, truncated, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                result.tool_call_id,
                session_id,
                result.content,
                result.is_error as i64,
                result.truncated as i64,
                now()
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn list_tool_results(
        &self,
        session_id: &str,
    ) -> Result<Vec<ToolResultRecord>, StorageError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT id, session_id, tool_call_id, content, is_error, truncated, created_at
             FROM tool_results WHERE session_id = ?1 ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(params![session_id], |row| {
            Ok(ToolResultRecord {
                id: row.get(0)?,
                session_id: row.get(1)?,
                tool_call_id: row.get(2)?,
                content: row.get(3)?,
                is_error: row.get::<_, i64>(4)? != 0,
                truncated: row.get::<_, i64>(5)? != 0,
                created_at: row.get(6)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StorageError::from)
    }

    pub fn record_plan(
        &self,
        session_id: &str,
        content: &str,
        status: &str,
    ) -> Result<i64, StorageError> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO plans (session_id, content, status, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![session_id, content, status, now()],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn list_plans(&self, session_id: &str) -> Result<Vec<PlanRecord>, StorageError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT id, session_id, content, status, created_at FROM plans
             WHERE session_id = ?1 ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(params![session_id], |row| {
            Ok(PlanRecord {
                id: row.get(0)?,
                session_id: row.get(1)?,
                content: row.get(2)?,
                status: row.get(3)?,
                created_at: row.get(4)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StorageError::from)
    }

    /// Persist a structured Phase 3 plan as JSON in the existing plans table.
    pub fn save_plan(&self, session_id: &str, plan: &Plan) -> Result<i64, StorageError> {
        let content = serde_json::to_string(plan)
            .map_err(|err| StorageError::Codec(format!("could not encode plan: {err}")))?;
        let timestamp = now();
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO plans (session_id, content, status, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?4)",
            params![session_id, content, plan.status.as_str(), timestamp],
        )?;
        Ok(conn.last_insert_rowid())
    }

    /// Update the JSON content, status and timestamp of a stored plan.
    pub fn update_plan(&self, plan_id: i64, plan: &Plan) -> Result<(), StorageError> {
        let content = serde_json::to_string(plan)
            .map_err(|err| StorageError::Codec(format!("could not encode plan: {err}")))?;
        let conn = self.lock()?;
        let changed = conn.execute(
            "UPDATE plans SET content = ?2, status = ?3, updated_at = ?4 WHERE id = ?1",
            params![plan_id, content, plan.status.as_str(), now()],
        )?;
        if changed == 0 {
            return Err(StorageError::Data(format!("plan {plan_id} was not found")));
        }
        Ok(())
    }

    /// Newest structured plan for a session, if one was saved.
    pub fn latest_plan(&self, session_id: &str) -> Result<Option<StoredPlan>, StorageError> {
        let conn = self.lock()?;
        conn.query_row(
            "SELECT id, session_id, content, created_at, updated_at
             FROM plans WHERE session_id = ?1 ORDER BY id DESC LIMIT 1",
            params![session_id],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            },
        )
        .optional()?
        .map(|(id, session_id, content, created_at, updated_at)| {
            decode_stored_plan(id, session_id, &content, created_at, updated_at)
        })
        .transpose()
    }

    /// All structured plans for a session, oldest first.
    pub fn list_stored_plans(&self, session_id: &str) -> Result<Vec<StoredPlan>, StorageError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT id, session_id, content, created_at, updated_at
             FROM plans WHERE session_id = ?1 ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(params![session_id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, session_id, content, created_at, updated_at) = row?;
            out.push(decode_stored_plan(
                id, session_id, &content, created_at, updated_at,
            )?);
        }
        Ok(out)
    }

    pub fn record_permission_decision(
        &self,
        session_id: &str,
        tool_call_id: &str,
        tool_name: &str,
        permissions: &[PermissionClass],
        decision: PermissionDecision,
        source: &str,
    ) -> Result<i64, StorageError> {
        let joined = permissions
            .iter()
            .map(|p| p.as_str())
            .collect::<Vec<_>>()
            .join(",");
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO permission_decisions
             (session_id, tool_call_id, tool_name, permissions, decision, source, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                session_id,
                tool_call_id,
                tool_name,
                joined,
                decision.as_str(),
                source,
                now()
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn list_permission_decisions(
        &self,
        session_id: &str,
    ) -> Result<Vec<PermissionDecisionRecord>, StorageError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT id, session_id, tool_call_id, tool_name, permissions, decision, source, created_at
             FROM permission_decisions WHERE session_id = ?1 ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(params![session_id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, String>(7)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (
                id,
                session_id,
                tool_call_id,
                tool_name,
                permissions_text,
                decision_text,
                source,
                created_at,
            ) = row?;
            let permissions = permissions_text
                .split(',')
                .filter(|s| !s.is_empty())
                .map(|s| {
                    s.parse::<PermissionClass>()
                        .map_err(|_| StorageError::Data(format!("unknown permission class '{s}'")))
                })
                .collect::<Result<Vec<_>, _>>()?;
            let decision = decision_from_str(&decision_text).ok_or_else(|| {
                StorageError::Data(format!("unknown permission decision '{decision_text}'"))
            })?;
            out.push(PermissionDecisionRecord {
                id,
                session_id,
                tool_call_id,
                tool_name,
                permissions,
                decision,
                source,
                created_at,
            });
        }
        Ok(out)
    }

    /// Persist an "allow for project" grant for a permission class.
    pub fn add_project_grant(
        &self,
        project_root: &Path,
        permission: PermissionClass,
    ) -> Result<(), StorageError> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT OR IGNORE INTO permission_grants (project_root, permission, scope, session_id, created_at)
             VALUES (?1, ?2, 'project', '', ?3)",
            params![project_root.to_string_lossy(), permission.as_str(), now()],
        )?;
        Ok(())
    }

    /// Load all project-scoped grants for a project root.
    pub fn list_project_grants(
        &self,
        project_root: &Path,
    ) -> Result<Vec<PermissionClass>, StorageError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT permission FROM permission_grants
             WHERE project_root = ?1 AND scope = 'project' ORDER BY permission ASC",
        )?;
        let rows = stmt.query_map(params![project_root.to_string_lossy()], |row| {
            row.get::<_, String>(0)
        })?;
        let mut out = Vec::new();
        for row in rows {
            let text = row?;
            out.push(
                text.parse::<PermissionClass>().map_err(|_| {
                    StorageError::Data(format!("unknown stored permission '{text}'"))
                })?,
            );
        }
        Ok(out)
    }

    pub fn list_permission_grants(
        &self,
        project_root: &Path,
    ) -> Result<Vec<PermissionGrantRecord>, StorageError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT project_root, permission, scope, session_id, created_at
             FROM permission_grants WHERE project_root = ?1 ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(params![project_root.to_string_lossy()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (project_root, permission, scope, session_id, created_at) = row?;
            let permission = permission.parse::<PermissionClass>().map_err(|_| {
                StorageError::Data(format!("unknown stored permission '{permission}'"))
            })?;
            out.push(PermissionGrantRecord {
                project_root,
                permission,
                scope,
                session_id,
                created_at,
            });
        }
        Ok(out)
    }

    /// Persist an "allow for session" grant so `--resume` honors it.
    pub fn add_session_grant(
        &self,
        session_id: &str,
        permission: PermissionClass,
    ) -> Result<(), StorageError> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT OR IGNORE INTO permission_grants
             (project_root, permission, scope, session_id, created_at)
             VALUES ('', ?1, 'session', ?2, ?3)",
            params![permission.as_str(), session_id, now()],
        )?;
        Ok(())
    }

    pub fn list_session_grants(
        &self,
        session_id: &str,
    ) -> Result<Vec<PermissionClass>, StorageError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT permission FROM permission_grants
             WHERE scope = 'session' AND session_id = ?1 ORDER BY permission ASC",
        )?;
        let rows = stmt.query_map(params![session_id], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            let text = row?;
            out.push(
                text.parse::<PermissionClass>().map_err(|_| {
                    StorageError::Data(format!("unknown stored permission '{text}'"))
                })?,
            );
        }
        Ok(out)
    }

    pub fn remove_session_grant(
        &self,
        session_id: &str,
        permission: PermissionClass,
    ) -> Result<(), StorageError> {
        let conn = self.lock()?;
        conn.execute(
            "DELETE FROM permission_grants
             WHERE scope = 'session' AND session_id = ?1 AND permission = ?2",
            params![session_id, permission.as_str()],
        )?;
        Ok(())
    }

    pub fn clear_session_grants(&self, session_id: &str) -> Result<(), StorageError> {
        let conn = self.lock()?;
        conn.execute(
            "DELETE FROM permission_grants WHERE scope = 'session' AND session_id = ?1",
            params![session_id],
        )?;
        Ok(())
    }

    /// Remove a persisted project grant.
    pub fn remove_project_grant(
        &self,
        project_root: &Path,
        permission: PermissionClass,
    ) -> Result<(), StorageError> {
        let conn = self.lock()?;
        conn.execute(
            "DELETE FROM permission_grants
             WHERE project_root = ?1 AND scope = 'project' AND permission = ?2",
            params![project_root.to_string_lossy(), permission.as_str()],
        )?;
        Ok(())
    }

    /// Record an audited file change (used by later phases).
    pub fn record_file_change(
        &self,
        session_id: &str,
        path: &str,
        change_type: &str,
        before_hash: Option<&str>,
        after_hash: Option<&str>,
    ) -> Result<i64, StorageError> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO file_changes (session_id, path, change_type, before_hash, after_hash, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![session_id, path, change_type, before_hash, after_hash, now()],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn list_file_changes(
        &self,
        session_id: &str,
    ) -> Result<Vec<FileChangeRecord>, StorageError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT id, session_id, path, change_type, before_hash, after_hash, created_at
             FROM file_changes WHERE session_id = ?1 ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(params![session_id], |row| {
            Ok(FileChangeRecord {
                id: row.get(0)?,
                session_id: row.get(1)?,
                path: row.get(2)?,
                change_type: row.get(3)?,
                before_hash: row.get(4)?,
                after_hash: row.get(5)?,
                created_at: row.get(6)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StorageError::from)
    }

    /// Persist a checkpoint when a plan step completes.
    pub fn record_checkpoint(
        &self,
        session_id: &str,
        plan_id: i64,
        step_index: u32,
        note: &str,
    ) -> Result<i64, StorageError> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO checkpoints (session_id, plan_id, step_index, note, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![session_id, plan_id, step_index as i64, note, now()],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn list_checkpoints(
        &self,
        session_id: &str,
    ) -> Result<Vec<CheckpointRecord>, StorageError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT id, session_id, plan_id, step_index, note, created_at
             FROM checkpoints WHERE session_id = ?1 ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(params![session_id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, session_id, plan_id, step_index, note, created_at) = row?;
            let step_index = u32::try_from(step_index).map_err(|_| {
                StorageError::Data(format!("checkpoint has invalid step index {step_index}"))
            })?;
            out.push(CheckpointRecord {
                id,
                session_id,
                plan_id,
                step_index,
                note,
                created_at,
            });
        }
        Ok(out)
    }

    pub fn latest_checkpoint(
        &self,
        session_id: &str,
    ) -> Result<Option<CheckpointRecord>, StorageError> {
        Ok(self.list_checkpoints(session_id)?.pop())
    }

    /// Record the before/after image of one file mutation in the patch journal.
    #[allow(clippy::too_many_arguments)]
    pub fn record_journal_entry(
        &self,
        session_id: &str,
        tool_call_id: &str,
        path: &str,
        change_type: &str,
        before_image: Option<&[u8]>,
        after_image: Option<&[u8]>,
        before_hash: Option<&str>,
        after_hash: Option<&str>,
    ) -> Result<i64, StorageError> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO patch_journal
             (session_id, tool_call_id, path, change_type, before_image, after_image,
              before_hash, after_hash, rolled_back, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, ?9)",
            params![
                session_id,
                tool_call_id,
                path,
                change_type,
                before_image,
                after_image,
                before_hash,
                after_hash,
                now()
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    /// Journal entries for a session, oldest first. With `unrolled_only`
    /// only entries that have not yet been rolled back are returned.
    pub fn list_journal_entries(
        &self,
        session_id: &str,
        unrolled_only: bool,
    ) -> Result<Vec<JournalEntry>, StorageError> {
        let conn = self.lock()?;
        let sql = if unrolled_only {
            "SELECT id, session_id, tool_call_id, path, change_type, before_image, after_image,
                    before_hash, after_hash, rolled_back, created_at
             FROM patch_journal WHERE session_id = ?1 AND rolled_back = 0 ORDER BY id ASC"
        } else {
            "SELECT id, session_id, tool_call_id, path, change_type, before_image, after_image,
                    before_hash, after_hash, rolled_back, created_at
             FROM patch_journal WHERE session_id = ?1 ORDER BY id ASC"
        };
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map(params![session_id], |row| {
            Ok(JournalEntry {
                id: row.get(0)?,
                session_id: row.get(1)?,
                tool_call_id: row.get(2)?,
                path: row.get(3)?,
                change_type: row.get(4)?,
                before_image: row.get(5)?,
                after_image: row.get(6)?,
                before_hash: row.get(7)?,
                after_hash: row.get(8)?,
                rolled_back: row.get::<_, i64>(9)? != 0,
                created_at: row.get(10)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StorageError::from)
    }

    /// Mark journal entries as rolled back inside one transaction.
    pub fn mark_journal_rolled_back(&self, ids: &[i64]) -> Result<(), StorageError> {
        if ids.is_empty() {
            return Ok(());
        }
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        for id in ids {
            tx.execute(
                "UPDATE patch_journal SET rolled_back = 1 WHERE id = ?1",
                params![id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Record one provider call's reported usage. Missing counts stay NULL.
    pub fn record_model_usage(
        &self,
        session_id: &str,
        provider: &str,
        model: &str,
        usage: &TokenUsage,
    ) -> Result<i64, StorageError> {
        let to_i64 = |v: Option<u64>| v.map(|x| x.min(i64::MAX as u64) as i64);
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO model_usage
             (session_id, provider, model, input_tokens, output_tokens, total_tokens, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                session_id,
                provider,
                model,
                to_i64(usage.input_tokens),
                to_i64(usage.output_tokens),
                to_i64(usage.total_tokens),
                now()
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn list_usage(&self, session_id: &str) -> Result<Vec<UsageRecord>, StorageError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT id, session_id, provider, model, input_tokens, output_tokens, total_tokens, created_at
             FROM model_usage WHERE session_id = ?1 ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(params![session_id], |row| {
            Ok(UsageRecord {
                id: row.get(0)?,
                session_id: row.get(1)?,
                provider: row.get(2)?,
                model: row.get(3)?,
                input_tokens: row.get::<_, Option<i64>>(4)?.map(|v| v.max(0) as u64),
                output_tokens: row.get::<_, Option<i64>>(5)?.map(|v| v.max(0) as u64),
                total_tokens: row.get::<_, Option<i64>>(6)?.map(|v| v.max(0) as u64),
                created_at: row.get(7)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StorageError::from)
    }

    /// Aggregate reported usage for a session. `calls_without_usage` counts
    /// provider calls that returned no token counts, so totals stay honest.
    pub fn usage_totals(&self, session_id: &str) -> Result<UsageTotals, StorageError> {
        let records = self.list_usage(session_id)?;
        let mut totals = UsageTotals::default();
        for record in records {
            totals.calls += 1;
            if record.input_tokens.is_none()
                && record.output_tokens.is_none()
                && record.total_tokens.is_none()
            {
                totals.calls_without_usage += 1;
                continue;
            }
            totals.input_tokens += record.input_tokens.unwrap_or(0);
            totals.output_tokens += record.output_tokens.unwrap_or(0);
            totals.total_tokens += record.total_tokens.unwrap_or_else(|| {
                record.input_tokens.unwrap_or(0) + record.output_tokens.unwrap_or(0)
            });
        }
        Ok(totals)
    }
}

fn create_migration_table(conn: &Connection) -> Result<(), StorageError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
            version INTEGER PRIMARY KEY,
            name TEXT NOT NULL,
            applied_at TEXT NOT NULL
        );",
    )?;
    Ok(())
}

fn schema_version_on(conn: &Connection) -> Result<i64, StorageError> {
    let version: Option<i64> = conn
        .query_row("SELECT MAX(version) FROM schema_migrations", [], |row| {
            row.get(0)
        })
        .optional()?
        .flatten();
    Ok(version.unwrap_or(0))
}

fn row_to_session(row: &rusqlite::Row<'_>) -> rusqlite::Result<Session> {
    Ok(Session {
        id: row.get(0)?,
        title: row.get(1)?,
        project_root: row.get(2)?,
        provider: row.get(3)?,
        model: row.get(4)?,
        created_at: row.get(5)?,
        updated_at: row.get(6)?,
        status: row.get(7)?,
    })
}

fn role_from_str(value: &str) -> Option<Role> {
    match value {
        "system" => Some(Role::System),
        "user" => Some(Role::User),
        "assistant" => Some(Role::Assistant),
        "tool" => Some(Role::Tool),
        _ => None,
    }
}

fn state_from_str(value: &str) -> Option<AgentState> {
    AgentState::ALL
        .into_iter()
        .find(|state| state.as_str() == value)
}

fn decision_from_str(value: &str) -> Option<PermissionDecision> {
    match value {
        "ask" => Some(PermissionDecision::Ask),
        "allow_session" => Some(PermissionDecision::AllowSession),
        "allow_project" => Some(PermissionDecision::AllowProject),
        "deny" => Some(PermissionDecision::Deny),
        _ => None,
    }
}

fn decode_stored_plan(
    id: i64,
    session_id: String,
    content: &str,
    created_at: String,
    updated_at: Option<String>,
) -> Result<StoredPlan, StorageError> {
    let plan: Plan = serde_json::from_str(content).map_err(|err| {
        StorageError::Data(format!("stored plan {id} is not valid plan JSON: {err}"))
    })?;
    Ok(StoredPlan {
        id,
        session_id,
        plan,
        created_at,
        updated_at,
    })
}

fn now() -> String {
    Utc::now().to_rfc3339()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(storage: &Storage) -> Session {
        storage
            .create_session(Path::new("/tmp/acme"), "ollama", "qwen2.5-coder")
            .unwrap()
    }

    #[test]
    fn migrations_apply_to_latest_version_and_are_idempotent() {
        let storage = Storage::open_in_memory().unwrap();
        assert_eq!(storage.schema_version().unwrap(), 3);
        drop(storage);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("aurel.db");
        let storage = Storage::open(&path).unwrap();
        assert_eq!(storage.schema_version().unwrap(), 3);
        drop(storage);
        let reopened = Storage::open(&path).unwrap();
        assert_eq!(reopened.schema_version().unwrap(), 3);
        assert!(reopened.list_sessions(10).unwrap().is_empty());
        let entries = reopened
            .list_journal_entries("missing-session", true)
            .unwrap();
        assert!(entries.is_empty());
    }

    #[test]
    fn session_lifecycle_and_listing() {
        let storage = Storage::open_in_memory().unwrap();
        let first = storage
            .create_session(Path::new("/tmp/a"), "ollama", "m1")
            .unwrap();
        let second = storage
            .create_session(Path::new("/tmp/a"), "openai", "m2")
            .unwrap();
        storage
            .update_session_title(&first.id, "First task")
            .unwrap();
        storage
            .update_session_model(&first.id, "openai", "gpt")
            .unwrap();
        storage.touch_session(&first.id).unwrap();
        let sessions = storage.list_sessions(10).unwrap();
        assert_eq!(sessions.len(), 2);
        assert_eq!(
            storage.get_session(&first.id).unwrap().unwrap().model,
            "gpt"
        );
        assert_eq!(
            storage.get_session(&first.id).unwrap().unwrap().title,
            "First task"
        );
        assert_eq!(storage.latest_session(None).unwrap().unwrap().id, first.id);
        assert_eq!(
            storage
                .latest_session(Some(Path::new("/tmp/a")))
                .unwrap()
                .unwrap()
                .id,
            first.id
        );
        assert!(storage
            .latest_session(Some(Path::new("/tmp/none")))
            .unwrap()
            .is_none());
        assert_ne!(first.id, second.id);
        assert!(storage.get_session("missing").unwrap().is_none());
    }

    #[test]
    fn messages_roundtrip_with_tool_calls() {
        let storage = Storage::open_in_memory().unwrap();
        let s = session(&storage);
        storage
            .add_message(&s.id, &ChatMessage::user("read the readme"))
            .unwrap();
        let call = ToolCall::new("call_1", "read_file", r#"{"path":"README.md"}"#);
        storage
            .add_message(
                &s.id,
                &ChatMessage::assistant_tool_calls("", vec![call.clone()]),
            )
            .unwrap();
        storage
            .add_message(
                &s.id,
                &ChatMessage::tool_result("call_1", "read_file", "hello"),
            )
            .unwrap();
        let messages = storage.list_messages(&s.id).unwrap();
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0].message.role, Role::User);
        assert_eq!(messages[1].message.tool_calls, vec![call]);
        assert_eq!(messages[2].message.tool_call_id.as_deref(), Some("call_1"));
        assert_eq!(messages[2].message.name.as_deref(), Some("read_file"));
    }

    #[test]
    fn agent_states_are_ordered_and_decoded() {
        let storage = Storage::open_in_memory().unwrap();
        let s = session(&storage);
        storage
            .record_agent_state(&s.id, AgentState::Initializing, None, 0)
            .unwrap();
        storage
            .record_agent_state(
                &s.id,
                AgentState::Discovering,
                Some(AgentState::Initializing),
                0,
            )
            .unwrap();
        storage
            .record_agent_state(&s.id, AgentState::Completed, Some(AgentState::Reviewing), 1)
            .unwrap();
        let states = storage.list_agent_states(&s.id).unwrap();
        assert_eq!(states.len(), 3);
        assert_eq!(states[0].state, AgentState::Initializing);
        assert_eq!(states[1].previous_state, Some(AgentState::Initializing));
        assert_eq!(states[2].state, AgentState::Completed);
    }

    #[test]
    fn tool_calls_results_plans_and_file_changes_roundtrip() {
        let storage = Storage::open_in_memory().unwrap();
        let s = session(&storage);
        let call = ToolCall::new("c1", "read_file", r#"{"path":"a.txt"}"#);
        storage.record_tool_call(&s.id, &call).unwrap();
        storage.update_tool_call_status("c1", "completed").unwrap();
        let calls = storage.list_tool_calls(&s.id).unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].status, "completed");

        let result = ToolResult::success("c1", "read_file", "contents");
        storage.record_tool_result(&s.id, &result).unwrap();
        let results = storage.list_tool_results(&s.id).unwrap();
        assert_eq!(results[0].content, "contents");
        assert!(!results[0].is_error);

        storage
            .record_plan(&s.id, "1. Read\n2. Answer", "draft")
            .unwrap();
        let plans = storage.list_plans(&s.id).unwrap();
        assert_eq!(plans[0].status, "draft");

        storage
            .record_file_change(&s.id, "src/lib.rs", "modified", Some("abc"), Some("def"))
            .unwrap();
        let changes = storage.list_file_changes(&s.id).unwrap();
        assert_eq!(changes[0].path, "src/lib.rs");
        assert_eq!(changes[0].after_hash.as_deref(), Some("def"));
    }

    #[test]
    fn permission_decisions_and_project_grants_persist() {
        let storage = Storage::open_in_memory().unwrap();
        let s = session(&storage);
        storage
            .record_permission_decision(
                &s.id,
                "c1",
                "read_file",
                &[PermissionClass::ReadProject],
                PermissionDecision::AllowProject,
                "user",
            )
            .unwrap();
        let decisions = storage.list_permission_decisions(&s.id).unwrap();
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].permissions, vec![PermissionClass::ReadProject]);
        assert_eq!(decisions[0].decision, PermissionDecision::AllowProject);

        let root = Path::new("/tmp/acme");
        storage
            .add_project_grant(root, PermissionClass::ReadProject)
            .unwrap();
        storage
            .add_project_grant(root, PermissionClass::ReadProject)
            .unwrap();
        storage
            .add_project_grant(Path::new("/tmp/other"), PermissionClass::RunCommand)
            .unwrap();
        let grants = storage.list_project_grants(root).unwrap();
        assert_eq!(grants, vec![PermissionClass::ReadProject]);
        assert_eq!(storage.list_permission_grants(root).unwrap().len(), 1);
    }

    #[test]
    fn usage_keeps_missing_counts_honest_and_aggregates() {
        let storage = Storage::open_in_memory().unwrap();
        let s = session(&storage);
        storage
            .record_model_usage(&s.id, "ollama", "m", &TokenUsage::new(Some(10), Some(5)))
            .unwrap();
        storage
            .record_model_usage(&s.id, "ollama", "m", &TokenUsage::default())
            .unwrap();
        let records = storage.list_usage(&s.id).unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[1].input_tokens, None);
        let totals = storage.usage_totals(&s.id).unwrap();
        assert_eq!(totals.calls, 2);
        assert_eq!(totals.calls_without_usage, 1);
        assert_eq!(totals.input_tokens, 10);
        assert_eq!(totals.output_tokens, 5);
        assert_eq!(totals.total_tokens, 15);
    }

    fn sample_plan() -> Plan {
        Plan {
            title: "Add feature".into(),
            summary: "Implement and verify the feature.".into(),
            status: aurel_protocol::PlanStatus::Proposed,
            steps: vec![aurel_protocol::PlanStep {
                title: "Edit file".into(),
                description: String::new(),
                target_files: vec!["src/lib.rs".into()],
                rationale: "Add the implementation.".into(),
                done_check: "cargo test passes".into(),
                status: aurel_protocol::PlanStepStatus::Pending,
            }],
        }
    }

    #[test]
    fn structured_plans_roundtrip_and_update() {
        let storage = Storage::open_in_memory().unwrap();
        let s = session(&storage);
        let mut plan = sample_plan();
        let id = storage.save_plan(&s.id, &plan).unwrap();
        let latest = storage.latest_plan(&s.id).unwrap().unwrap();
        assert_eq!(latest.id, id);
        assert_eq!(latest.plan, plan);
        assert_eq!(latest.updated_at, Some(latest.created_at.clone()));

        plan.status = aurel_protocol::PlanStatus::Approved;
        plan.steps[0].status = aurel_protocol::PlanStepStatus::Done;
        storage.update_plan(id, &plan).unwrap();
        let latest = storage.latest_plan(&s.id).unwrap().unwrap();
        assert_eq!(latest.plan.status, aurel_protocol::PlanStatus::Approved);
        assert_eq!(
            latest.plan.steps[0].status,
            aurel_protocol::PlanStepStatus::Done
        );

        let second = sample_plan();
        let second_id = storage.save_plan(&s.id, &second).unwrap();
        assert_ne!(second_id, id);
        let all = storage.list_stored_plans(&s.id).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].id, id);
        assert_eq!(storage.latest_plan(&s.id).unwrap().unwrap().id, second_id);
        assert!(storage.latest_plan("other").unwrap().is_none());

        let err = storage.update_plan(999_999, &plan).unwrap_err();
        assert!(matches!(err, StorageError::Data(_)));
    }

    #[test]
    fn invalid_stored_plan_json_is_a_data_error() {
        let storage = Storage::open_in_memory().unwrap();
        let s = session(&storage);
        storage
            .record_plan(&s.id, "plain text plan", "draft")
            .unwrap();
        let err = storage.latest_plan(&s.id).unwrap_err();
        assert!(matches!(err, StorageError::Data(_)));
        // The legacy text listing remains readable.
        assert_eq!(
            storage.list_plans(&s.id).unwrap()[0].content,
            "plain text plan"
        );
    }

    #[test]
    fn checkpoints_are_ordered_and_latest_is_newest() {
        let storage = Storage::open_in_memory().unwrap();
        let s = session(&storage);
        let plan_id = storage.save_plan(&s.id, &sample_plan()).unwrap();
        assert!(storage.latest_checkpoint(&s.id).unwrap().is_none());
        let first = storage
            .record_checkpoint(&s.id, plan_id, 1, "step one done")
            .unwrap();
        let second = storage
            .record_checkpoint(&s.id, plan_id, 2, "step two done")
            .unwrap();
        let all = storage.list_checkpoints(&s.id).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].id, first);
        assert_eq!(all[0].step_index, 1);
        assert_eq!(all[1].id, second);
        assert_eq!(all[1].step_index, 2);
        assert_eq!(all[1].note, "step two done");
        assert_eq!(
            storage.latest_checkpoint(&s.id).unwrap().unwrap().id,
            second
        );
    }

    #[test]
    fn patch_journal_stores_images_and_rollback_marks() {
        let storage = Storage::open_in_memory().unwrap();
        let s = session(&storage);
        let first = storage
            .record_journal_entry(
                &s.id,
                "call_1",
                "src/lib.rs",
                "modified",
                Some(b"old bytes"),
                Some(b"new bytes"),
                Some("h-old"),
                Some("h-new"),
            )
            .unwrap();
        let second = storage
            .record_journal_entry(
                &s.id,
                "call_2",
                "src/new.rs",
                "created",
                None,
                Some(b"created"),
                None,
                Some("h-created"),
            )
            .unwrap();
        let third = storage
            .record_journal_entry(
                &s.id,
                "call_3",
                "old.txt",
                "deleted",
                Some(b"bye"),
                None,
                Some("h-bye"),
                None,
            )
            .unwrap();
        let entries = storage.list_journal_entries(&s.id, false).unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].id, first);
        assert_eq!(entries[0].before_image.as_deref(), Some(&b"old bytes"[..]));
        assert_eq!(entries[0].after_image.as_deref(), Some(&b"new bytes"[..]));
        assert_eq!(entries[0].tool_call_id, "call_1");
        assert_eq!(entries[1].before_image, None);
        assert_eq!(entries[2].after_image, None);
        assert!(!entries[0].rolled_back);

        storage.mark_journal_rolled_back(&[]).unwrap();
        storage.mark_journal_rolled_back(&[first, third]).unwrap();
        let open = storage.list_journal_entries(&s.id, true).unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].id, second);
        let all = storage.list_journal_entries(&s.id, false).unwrap();
        assert!(all[0].rolled_back);
        assert!(!all[1].rolled_back);
        assert!(all[2].rolled_back);
    }

    #[test]
    fn session_and_project_grants_can_be_removed() {
        let storage = Storage::open_in_memory().unwrap();
        let s = session(&storage);
        assert!(storage.list_session_grants(&s.id).unwrap().is_empty());
        storage
            .add_session_grant(&s.id, PermissionClass::WriteProject)
            .unwrap();
        storage
            .add_session_grant(&s.id, PermissionClass::WriteProject)
            .unwrap();
        storage
            .add_session_grant(&s.id, PermissionClass::RunCommand)
            .unwrap();
        let grants = storage.list_session_grants(&s.id).unwrap();
        assert_eq!(
            grants,
            vec![PermissionClass::RunCommand, PermissionClass::WriteProject]
        );
        storage
            .remove_session_grant(&s.id, PermissionClass::RunCommand)
            .unwrap();
        assert_eq!(
            storage.list_session_grants(&s.id).unwrap(),
            vec![PermissionClass::WriteProject]
        );
        let other = session(&storage);
        storage.clear_session_grants(&other.id).unwrap();
        assert_eq!(
            storage.list_session_grants(&s.id).unwrap(),
            vec![PermissionClass::WriteProject]
        );
        storage.clear_session_grants(&s.id).unwrap();
        assert!(storage.list_session_grants(&s.id).unwrap().is_empty());

        let root = Path::new("/tmp/grants-project");
        storage
            .add_project_grant(root, PermissionClass::ModifyGit)
            .unwrap();
        storage
            .add_project_grant(Path::new("/tmp/other-project"), PermissionClass::Delete)
            .unwrap();
        storage
            .remove_project_grant(root, PermissionClass::ModifyGit)
            .unwrap();
        assert!(storage.list_project_grants(root).unwrap().is_empty());
        assert_eq!(
            storage
                .list_project_grants(Path::new("/tmp/other-project"))
                .unwrap(),
            vec![PermissionClass::Delete]
        );
    }

    #[test]
    fn file_database_persists_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("aurel.db");
        let (session_id, message_id) = {
            let storage = Storage::open(&path).unwrap();
            let s = session(&storage);
            let msg_id = storage
                .add_message(&s.id, &ChatMessage::user("persist me"))
                .unwrap();
            (s.id, msg_id)
        };
        let storage = Storage::open(&path).unwrap();
        let messages = storage.list_messages(&session_id).unwrap();
        assert_eq!(messages[0].id, message_id);
        assert_eq!(messages[0].message.content, "persist me");
    }
}
