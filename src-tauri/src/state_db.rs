//! Crash-safe SQLite WAL persistence for TailDrop transfer reliability.
//!
//! Stores durable transfer state under `<app_data_dir>/state.db` using
//! `rusqlite` (bundled SQLite) in WAL mode (`PRAGMA journal_mode = WAL`,
//! `PRAGMA synchronous = NORMAL`, `PRAGMA foreign_keys = ON`,
//! `PRAGMA busy_timeout = 5000`).
//!
//! Tables managed by versioned migrations (`schema_version`):
//! - `transfer_jobs`: Browser copy and Taildrop send jobs with retry & progress state.
//! - `transfer_items`: Per-file resumable checkpoints and integrity hashes (`ON DELETE CASCADE`).
//! - `receipts` + `kv_meta`: Durable `TransferReceipt` rows plus `highest_pruned_seq`/`next_seq`.
//! - `pending_inbox_acks`: Crash-safe Taildrop inbox `DELETE` acknowledgements.
//! - `staging_leases`: Local and remote staging directory leases for safe resume and GC.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection, OptionalExtension, Row, Transaction};
use serde::{Deserialize, Serialize};

/// Default database filename placed under `app_data_dir`.
#[allow(dead_code)]
pub const STATE_DB_FILENAME: &str = "state.db";

/// Current SQLite schema migration version implemented by this binary.
pub const CURRENT_SCHEMA_VERSION: i64 = 1;

/// Canonical `transfer_jobs.kind` values.
#[allow(dead_code)]
pub const JOB_KIND_BROWSER_COPY: &str = "browser_copy";
#[allow(dead_code)]
pub const JOB_KIND_TAILDROP_SEND: &str = "taildrop_send";

/// Canonical `transfer_jobs.status` values.
#[allow(dead_code)]
pub const JOB_STATUS_QUEUED: &str = "queued";
#[allow(dead_code)]
pub const JOB_STATUS_RUNNING: &str = "running";
#[allow(dead_code)]
pub const JOB_STATUS_WAITING_RETRY: &str = "waiting_retry";
#[allow(dead_code)]
pub const JOB_STATUS_PAUSED: &str = "paused";
#[allow(dead_code)]
pub const JOB_STATUS_DONE: &str = "done";
#[allow(dead_code)]
pub const JOB_STATUS_FAILED: &str = "failed";
#[allow(dead_code)]
pub const JOB_STATUS_CANCELLED: &str = "cancelled";

/// Canonical `transfer_items.status` values.
#[allow(dead_code)]
pub const ITEM_STATUS_PENDING: &str = "pending";
#[allow(dead_code)]
pub const ITEM_STATUS_IN_PROGRESS: &str = "in_progress";
#[allow(dead_code)]
pub const ITEM_STATUS_STAGED: &str = "staged";
#[allow(dead_code)]
pub const ITEM_STATUS_COMMITTED: &str = "committed";
#[allow(dead_code)]
pub const ITEM_STATUS_FAILED: &str = "failed";
#[allow(dead_code)]
pub const ITEM_STATUS_SKIPPED: &str = "skipped";

/// Canonical `kv_meta` keys used by the receipt store.
#[allow(dead_code)]
pub const KV_HIGHEST_PRUNED_SEQ: &str = "highest_pruned_seq";
#[allow(dead_code)]
pub const KV_NEXT_SEQ: &str = "next_seq";

/// Canonical `verified` column values.
#[allow(dead_code)]
pub const VERIFIED_END_TO_END: &str = "end_to_end";
#[allow(dead_code)]
pub const VERIFIED_TRANSPORT_ONLY: &str = "transport_only";

/// Errors returned by [`StateDb`] operations.
#[derive(Debug)]
pub enum StateDbError {
    Sql(rusqlite::Error),
    Io(std::io::Error),
    UnsupportedSchemaVersion { found: i64, supported: i64 },
    InvalidValue { field: &'static str, detail: String },
}

impl fmt::Display for StateDbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sql(e) => write!(f, "state_db sqlite error: {e}"),
            Self::Io(e) => write!(f, "state_db I/O error: {e}"),
            Self::UnsupportedSchemaVersion { found, supported } => write!(
                f,
                "state_db schema version {found} is newer than supported version {supported}"
            ),
            Self::InvalidValue { field, detail } => {
                write!(f, "state_db invalid value for {field}: {detail}")
            }
        }
    }
}

impl std::error::Error for StateDbError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Sql(e) => Some(e),
            Self::Io(e) => Some(e),
            Self::UnsupportedSchemaVersion { .. } | Self::InvalidValue { .. } => None,
        }
    }
}

impl From<rusqlite::Error> for StateDbError {
    fn from(value: rusqlite::Error) -> Self {
        Self::Sql(value)
    }
}

impl From<std::io::Error> for StateDbError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

/// Durable row in `transfer_jobs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferJobRow {
    pub id: String,
    /// `"browser_copy"` or `"taildrop_send"`.
    pub kind: String,
    pub request_json: String,
    pub status: String,
    pub attempt: u32,
    pub max_attempts: u32,
    pub next_retry_at_ms: Option<i64>,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub resumed_bytes: u64,
    pub stage_tag: Option<String>,
    pub destination_changed: bool,
    pub verified: Option<String>,
    pub error: Option<String>,
    pub error_kind: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// Durable row in `transfer_items`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferItemRow {
    pub job_id: String,
    pub rel_path: String,
    pub item_kind: String,
    pub size: u64,
    pub mtime: i64,
    pub bytes_committed: u64,
    pub prefix_hash: Option<String>,
    pub final_sha256: Option<String>,
    pub status: String,
    pub error: Option<String>,
    pub error_kind: Option<String>,
    pub updated_at_ms: i64,
}

/// Durable row in `receipts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReceiptRow {
    pub seq: u64,
    /// Optional receipt ID (e.g. `recv-<ts>-<hex>` from `TransferReceipt`).
    pub id: Option<String>,
    pub name: String,
    /// Optional collision-resolved basename (`TransferReceipt.saved_name`).
    pub saved_name: Option<String>,
    pub saved_path: String,
    pub size: u64,
    /// Optional sender peer display name (`TransferReceipt.peer_name`).
    pub peer_name: Option<String>,
    /// Optional direction (`"received"` by default).
    pub direction: Option<String>,
    pub status: String,
    pub error: Option<String>,
    /// Optional serialized `Recovery` JSON.
    pub recovery: Option<String>,
    pub receive_id: Option<String>,
    pub landing_id: Option<String>,
    pub verified: Option<String>,
    pub timestamp_ms: i64,
}

/// Persisted cursor metadata stored in `kv_meta` for the receipt store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReceiptCursors {
    pub next_seq: u64,
    pub highest_pruned_seq: u64,
}

/// Durable row in `pending_inbox_acks`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingInboxAckRow {
    pub safe_name: String,
    pub arrival_id: String,
    pub saved_path: String,
    pub size: u64,
    pub receive_id: Option<String>,
    pub created_at_ms: i64,
}

/// Durable row in `staging_leases`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagingLeaseRow {
    pub lease_id: String,
    pub kind: String,
    pub host_key: String,
    pub user_name: String,
    pub dir_path: String,
    pub stage_name: String,
    pub job_id: Option<String>,
    pub created_at_ms: i64,
    pub expires_at_ms: i64,
}

/// Current UTC wall-clock timestamp in milliseconds.
#[allow(dead_code)]
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// Resolve the default state database path under `app_data_dir`.
#[allow(dead_code)]
pub fn default_state_db_path(app_data_dir: &Path) -> PathBuf {
    app_data_dir.join(STATE_DB_FILENAME)
}

fn to_sql_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn from_sql_u64(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

fn from_sql_u32(value: i64) -> u32 {
    u32::try_from(value).unwrap_or(0)
}

static GLOBAL_STATE_DB: OnceLock<Arc<StateDb>> = OnceLock::new();

/// Initialize the process-global [`StateDb`] at `path` (idempotent if already initialized).
#[allow(dead_code)]
pub fn init_global_state_db(path: impl AsRef<Path>) -> Result<Arc<StateDb>, StateDbError> {
    if let Some(existing) = GLOBAL_STATE_DB.get() {
        return Ok(Arc::clone(existing));
    }
    let db = Arc::new(StateDb::open_at(path)?);
    match GLOBAL_STATE_DB.set(Arc::clone(&db)) {
        Ok(()) => Ok(db),
        Err(_) => {
            Ok(Arc::clone(GLOBAL_STATE_DB.get().expect(
                "GLOBAL_STATE_DB must be populated after set race",
            )))
        }
    }
}

/// Access the initialized process-global [`StateDb`], if [`init_global_state_db`] has run.
#[allow(dead_code)]
pub fn global_state_db() -> Option<Arc<StateDb>> {
    GLOBAL_STATE_DB.get().cloned()
}

/// Thread-safe handle to TailDrop's crash-safe SQLite WAL state database.
pub struct StateDb {
    conn: Mutex<Connection>,
    path: Option<PathBuf>,
}

impl fmt::Debug for StateDb {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StateDb")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

/// Active SQLite transaction wrapper exposing atomic CRUD across all tables.
#[allow(dead_code)]
pub struct StateDbTx<'conn> {
    tx: Transaction<'conn>,
}

impl StateDb {
    /// Open or create a WAL-backed database at `path`, creating parent directories
    /// and running versioned schema migrations.
    pub fn open_at(path: impl AsRef<Path>) -> Result<Self, StateDbError> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let mut conn = Connection::open(&path)?;
        configure_connection(&conn)?;
        run_migrations(&mut conn)?;
        tighten_unix_db_permissions(&path);
        Ok(Self {
            conn: Mutex::new(conn),
            path: Some(path),
        })
    }

    /// Open or create `<app_data_dir>/state.db`.
    #[allow(dead_code)]
    pub fn open_in_app_data_dir(app_data_dir: impl AsRef<Path>) -> Result<Self, StateDbError> {
        Self::open_at(default_state_db_path(app_data_dir.as_ref()))
    }

    /// Open an isolated in-memory database (intended for unit and integration tests).
    #[allow(dead_code)]
    pub fn open_in_memory() -> Result<Self, StateDbError> {
        let mut conn = Connection::open_in_memory()?;
        configure_connection(&conn)?;
        run_migrations(&mut conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
            path: None,
        })
    }

    /// Filesystem path of this database, or `None` when opened in memory.
    #[allow(dead_code)]
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Query the active SQLite `journal_mode` (e.g. `"wal"` for file-backed DBs).
    #[allow(dead_code)]
    pub fn journal_mode(&self) -> Result<String, StateDbError> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let mode: String = conn.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
        Ok(mode)
    }

    /// Query the highest applied migration version recorded in `schema_version`.
    #[allow(dead_code)]
    pub fn schema_version(&self) -> Result<i64, StateDbError> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let version: i64 = conn.query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_version",
            [],
            |row| row.get(0),
        )?;
        Ok(version)
    }

    /// Run a passive WAL checkpoint (useful during clean shutdown or maintenance).
    #[allow(dead_code)]
    pub fn checkpoint_wal(&self) -> Result<(), StateDbError> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);")?;
        Ok(())
    }

    /// Execute `f` inside a single atomic SQLite transaction.
    /// Commits on `Ok`, rolls back automatically on `Err` or panic.
    #[allow(dead_code)]
    pub fn transaction<T, F>(&self, f: F) -> Result<T, StateDbError>
    where
        F: FnOnce(&StateDbTx<'_>) -> Result<T, StateDbError>,
    {
        let mut conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let tx = conn.transaction()?;
        let wrapper = StateDbTx { tx };
        let result = f(&wrapper)?;
        wrapper.tx.commit()?;
        Ok(result)
    }

    // -----------------------------------------------------------------------
    // transfer_jobs
    // -----------------------------------------------------------------------

    #[allow(dead_code)]
    pub fn upsert_job(&self, job: &TransferJobRow) -> Result<(), StateDbError> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        upsert_job_conn(&conn, job)
    }

    #[allow(dead_code)]
    pub fn get_job(&self, id: &str) -> Result<Option<TransferJobRow>, StateDbError> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        get_job_conn(&conn, id)
    }

    #[allow(dead_code)]
    pub fn list_jobs(
        &self,
        kind: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Vec<TransferJobRow>, StateDbError> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        list_jobs_conn(&conn, kind, limit)
    }

    /// Startup recovery helper: load all non-terminal jobs (`queued`, `running`,
    /// `waiting_retry`, `paused`) ordered oldest-first by `created_at_ms`.
    #[allow(dead_code)]
    pub fn load_resumable_jobs(&self) -> Result<Vec<TransferJobRow>, StateDbError> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        load_resumable_jobs_conn(&conn)
    }

    #[allow(dead_code)]
    pub fn update_job_progress(
        &self,
        id: &str,
        bytes_done: u64,
        bytes_total: u64,
        resumed_bytes: u64,
        updated_at_ms: i64,
    ) -> Result<bool, StateDbError> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        update_job_progress_conn(
            &conn,
            id,
            bytes_done,
            bytes_total,
            resumed_bytes,
            updated_at_ms,
        )
    }

    #[allow(dead_code, clippy::too_many_arguments)]
    pub fn update_job_status(
        &self,
        id: &str,
        status: &str,
        attempt: u32,
        next_retry_at_ms: Option<i64>,
        error: Option<&str>,
        error_kind: Option<&str>,
        updated_at_ms: i64,
    ) -> Result<bool, StateDbError> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        update_job_status_conn(
            &conn,
            id,
            status,
            attempt,
            next_retry_at_ms,
            error,
            error_kind,
            updated_at_ms,
        )
    }

    #[allow(dead_code)]
    pub fn mark_job_stage(
        &self,
        id: &str,
        stage_tag: Option<&str>,
        destination_changed: bool,
        updated_at_ms: i64,
    ) -> Result<bool, StateDbError> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        mark_job_stage_conn(&conn, id, stage_tag, destination_changed, updated_at_ms)
    }

    #[allow(dead_code)]
    pub fn mark_job_verified(
        &self,
        id: &str,
        verified: Option<&str>,
        updated_at_ms: i64,
    ) -> Result<bool, StateDbError> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        mark_job_verified_conn(&conn, id, verified, updated_at_ms)
    }

    #[allow(dead_code)]
    pub fn delete_job(&self, id: &str) -> Result<bool, StateDbError> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        delete_job_conn(&conn, id)
    }

    /// Delete oldest terminal (`done`, `failed`, `cancelled`) jobs beyond `keep_newest`.
    #[allow(dead_code)]
    pub fn prune_terminal_jobs(
        &self,
        kind: Option<&str>,
        keep_newest: usize,
    ) -> Result<usize, StateDbError> {
        self.transaction(|tx| tx.prune_terminal_jobs(kind, keep_newest))
    }

    // -----------------------------------------------------------------------
    // transfer_items
    // -----------------------------------------------------------------------

    #[allow(dead_code)]
    pub fn upsert_item_checkpoint(&self, item: &TransferItemRow) -> Result<(), StateDbError> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        upsert_item_checkpoint_conn(&conn, item)
    }

    #[allow(dead_code)]
    pub fn upsert_item_checkpoints(&self, items: &[TransferItemRow]) -> Result<(), StateDbError> {
        self.transaction(|tx| tx.upsert_item_checkpoints(items))
    }

    #[allow(dead_code)]
    pub fn get_item(
        &self,
        job_id: &str,
        rel_path: &str,
    ) -> Result<Option<TransferItemRow>, StateDbError> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        get_item_conn(&conn, job_id, rel_path)
    }

    #[allow(dead_code)]
    pub fn load_job_items(&self, job_id: &str) -> Result<Vec<TransferItemRow>, StateDbError> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        load_job_items_conn(&conn, job_id)
    }

    /// Load items for `job_id` that have not reached `committed` or `skipped`.
    #[allow(dead_code)]
    pub fn load_incomplete_job_items(
        &self,
        job_id: &str,
    ) -> Result<Vec<TransferItemRow>, StateDbError> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        load_incomplete_job_items_conn(&conn, job_id)
    }

    #[allow(dead_code)]
    pub fn delete_job_items(&self, job_id: &str) -> Result<usize, StateDbError> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        delete_job_items_conn(&conn, job_id)
    }

    // -----------------------------------------------------------------------
    // receipts + kv_meta
    // -----------------------------------------------------------------------

    #[allow(dead_code)]
    pub fn upsert_receipt(&self, receipt: &ReceiptRow) -> Result<(), StateDbError> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        upsert_receipt_conn(&conn, receipt)
    }

    #[allow(dead_code)]
    pub fn get_receipt(&self, seq: u64) -> Result<Option<ReceiptRow>, StateDbError> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        get_receipt_conn(&conn, seq)
    }

    #[allow(dead_code)]
    pub fn load_all_receipts(&self) -> Result<Vec<ReceiptRow>, StateDbError> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        load_all_receipts_conn(&conn)
    }

    #[allow(dead_code)]
    pub fn load_receipts_since(
        &self,
        since_seq: u64,
        limit: usize,
    ) -> Result<Vec<ReceiptRow>, StateDbError> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        load_receipts_since_conn(&conn, since_seq, limit)
    }

    #[allow(dead_code)]
    pub fn delete_receipt(&self, seq: u64) -> Result<bool, StateDbError> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        delete_receipt_conn(&conn, seq)
    }

    /// Prune receipts older than `cutoff_timestamp_ms` and cap total rows at
    /// `max_retained`, atomically updating `highest_pruned_seq` in `kv_meta`.
    #[allow(dead_code)]
    pub fn prune_receipts(
        &self,
        cutoff_timestamp_ms: i64,
        max_retained: usize,
    ) -> Result<u64, StateDbError> {
        self.transaction(|tx| tx.prune_receipts(cutoff_timestamp_ms, max_retained))
    }

    #[allow(dead_code)]
    pub fn kv_get(&self, key: &str) -> Result<Option<String>, StateDbError> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        kv_get_conn(&conn, key)
    }

    #[allow(dead_code)]
    pub fn kv_set(&self, key: &str, value: &str) -> Result<(), StateDbError> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        kv_set_conn(&conn, key, value)
    }

    #[allow(dead_code)]
    pub fn kv_delete(&self, key: &str) -> Result<bool, StateDbError> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        kv_delete_conn(&conn, key)
    }

    #[allow(dead_code)]
    pub fn kv_get_u64(&self, key: &str) -> Result<Option<u64>, StateDbError> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        kv_get_u64_conn(&conn, key)
    }

    #[allow(dead_code)]
    pub fn kv_set_u64(&self, key: &str, value: u64) -> Result<(), StateDbError> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        kv_set_u64_conn(&conn, key, value)
    }

    #[allow(dead_code)]
    pub fn get_receipt_cursors(&self) -> Result<ReceiptCursors, StateDbError> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        get_receipt_cursors_conn(&conn)
    }

    #[allow(dead_code)]
    pub fn set_receipt_cursors(
        &self,
        next_seq: u64,
        highest_pruned_seq: u64,
    ) -> Result<(), StateDbError> {
        self.transaction(|tx| tx.set_receipt_cursors(next_seq, highest_pruned_seq))
    }

    // -----------------------------------------------------------------------
    // pending_inbox_acks
    // -----------------------------------------------------------------------

    #[allow(dead_code)]
    pub fn upsert_pending_ack(&self, ack: &PendingInboxAckRow) -> Result<(), StateDbError> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        upsert_pending_ack_conn(&conn, ack)
    }

    #[allow(dead_code)]
    pub fn delete_pending_ack(
        &self,
        safe_name: &str,
        arrival_id: &str,
    ) -> Result<bool, StateDbError> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        delete_pending_ack_conn(&conn, safe_name, arrival_id)
    }

    #[allow(dead_code)]
    pub fn load_pending_acks(&self) -> Result<Vec<PendingInboxAckRow>, StateDbError> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        load_pending_acks_conn(&conn)
    }

    // -----------------------------------------------------------------------
    // staging_leases
    // -----------------------------------------------------------------------

    #[allow(dead_code)]
    pub fn upsert_staging_lease(&self, lease: &StagingLeaseRow) -> Result<(), StateDbError> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        upsert_staging_lease_conn(&conn, lease)
    }

    #[allow(dead_code)]
    pub fn get_staging_lease(
        &self,
        lease_id: &str,
    ) -> Result<Option<StagingLeaseRow>, StateDbError> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        get_staging_lease_conn(&conn, lease_id)
    }

    #[allow(dead_code)]
    pub fn load_staging_leases(&self) -> Result<Vec<StagingLeaseRow>, StateDbError> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        load_staging_leases_conn(&conn)
    }

    #[allow(dead_code)]
    pub fn load_staging_leases_for_job(
        &self,
        job_id: &str,
    ) -> Result<Vec<StagingLeaseRow>, StateDbError> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        load_staging_leases_for_job_conn(&conn, job_id)
    }

    #[allow(dead_code)]
    pub fn list_expired_staging_leases(
        &self,
        now_ms: i64,
    ) -> Result<Vec<StagingLeaseRow>, StateDbError> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        list_expired_staging_leases_conn(&conn, now_ms)
    }

    #[allow(dead_code)]
    pub fn extend_staging_lease(
        &self,
        lease_id: &str,
        new_expires_at_ms: i64,
    ) -> Result<bool, StateDbError> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        extend_staging_lease_conn(&conn, lease_id, new_expires_at_ms)
    }

    #[allow(dead_code)]
    pub fn delete_staging_lease(&self, lease_id: &str) -> Result<bool, StateDbError> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        delete_staging_lease_conn(&conn, lease_id)
    }
}

#[allow(dead_code)]
impl StateDbTx<'_> {
    pub fn upsert_job(&self, job: &TransferJobRow) -> Result<(), StateDbError> {
        upsert_job_conn(&self.tx, job)
    }

    pub fn get_job(&self, id: &str) -> Result<Option<TransferJobRow>, StateDbError> {
        get_job_conn(&self.tx, id)
    }

    pub fn list_jobs(
        &self,
        kind: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Vec<TransferJobRow>, StateDbError> {
        list_jobs_conn(&self.tx, kind, limit)
    }

    pub fn load_resumable_jobs(&self) -> Result<Vec<TransferJobRow>, StateDbError> {
        load_resumable_jobs_conn(&self.tx)
    }

    pub fn update_job_progress(
        &self,
        id: &str,
        bytes_done: u64,
        bytes_total: u64,
        resumed_bytes: u64,
        updated_at_ms: i64,
    ) -> Result<bool, StateDbError> {
        update_job_progress_conn(
            &self.tx,
            id,
            bytes_done,
            bytes_total,
            resumed_bytes,
            updated_at_ms,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_job_status(
        &self,
        id: &str,
        status: &str,
        attempt: u32,
        next_retry_at_ms: Option<i64>,
        error: Option<&str>,
        error_kind: Option<&str>,
        updated_at_ms: i64,
    ) -> Result<bool, StateDbError> {
        update_job_status_conn(
            &self.tx,
            id,
            status,
            attempt,
            next_retry_at_ms,
            error,
            error_kind,
            updated_at_ms,
        )
    }

    pub fn mark_job_stage(
        &self,
        id: &str,
        stage_tag: Option<&str>,
        destination_changed: bool,
        updated_at_ms: i64,
    ) -> Result<bool, StateDbError> {
        mark_job_stage_conn(&self.tx, id, stage_tag, destination_changed, updated_at_ms)
    }

    pub fn mark_job_verified(
        &self,
        id: &str,
        verified: Option<&str>,
        updated_at_ms: i64,
    ) -> Result<bool, StateDbError> {
        mark_job_verified_conn(&self.tx, id, verified, updated_at_ms)
    }

    pub fn delete_job(&self, id: &str) -> Result<bool, StateDbError> {
        delete_job_conn(&self.tx, id)
    }

    pub fn prune_terminal_jobs(
        &self,
        kind: Option<&str>,
        keep_newest: usize,
    ) -> Result<usize, StateDbError> {
        let keep = to_sql_i64(keep_newest as u64);
        let deleted = match kind {
            Some(k) => self.tx.execute(
                "DELETE FROM transfer_jobs
                 WHERE id IN (
                     SELECT id FROM transfer_jobs
                     WHERE kind = ?1 AND status IN ('done', 'failed', 'cancelled')
                     ORDER BY updated_at_ms DESC, created_at_ms DESC
                     LIMIT -1 OFFSET ?2
                 )",
                params![k, keep],
            )?,
            None => self.tx.execute(
                "DELETE FROM transfer_jobs
                 WHERE id IN (
                     SELECT id FROM transfer_jobs
                     WHERE status IN ('done', 'failed', 'cancelled')
                     ORDER BY updated_at_ms DESC, created_at_ms DESC
                     LIMIT -1 OFFSET ?1
                 )",
                params![keep],
            )?,
        };
        Ok(deleted)
    }

    pub fn upsert_item_checkpoint(&self, item: &TransferItemRow) -> Result<(), StateDbError> {
        upsert_item_checkpoint_conn(&self.tx, item)
    }

    pub fn upsert_item_checkpoints(&self, items: &[TransferItemRow]) -> Result<(), StateDbError> {
        for item in items {
            upsert_item_checkpoint_conn(&self.tx, item)?;
        }
        Ok(())
    }

    pub fn get_item(
        &self,
        job_id: &str,
        rel_path: &str,
    ) -> Result<Option<TransferItemRow>, StateDbError> {
        get_item_conn(&self.tx, job_id, rel_path)
    }

    pub fn load_job_items(&self, job_id: &str) -> Result<Vec<TransferItemRow>, StateDbError> {
        load_job_items_conn(&self.tx, job_id)
    }

    pub fn load_incomplete_job_items(
        &self,
        job_id: &str,
    ) -> Result<Vec<TransferItemRow>, StateDbError> {
        load_incomplete_job_items_conn(&self.tx, job_id)
    }

    pub fn delete_job_items(&self, job_id: &str) -> Result<usize, StateDbError> {
        delete_job_items_conn(&self.tx, job_id)
    }

    pub fn upsert_receipt(&self, receipt: &ReceiptRow) -> Result<(), StateDbError> {
        upsert_receipt_conn(&self.tx, receipt)
    }

    pub fn get_receipt(&self, seq: u64) -> Result<Option<ReceiptRow>, StateDbError> {
        get_receipt_conn(&self.tx, seq)
    }

    pub fn load_all_receipts(&self) -> Result<Vec<ReceiptRow>, StateDbError> {
        load_all_receipts_conn(&self.tx)
    }

    pub fn load_receipts_since(
        &self,
        since_seq: u64,
        limit: usize,
    ) -> Result<Vec<ReceiptRow>, StateDbError> {
        load_receipts_since_conn(&self.tx, since_seq, limit)
    }

    pub fn delete_receipt(&self, seq: u64) -> Result<bool, StateDbError> {
        delete_receipt_conn(&self.tx, seq)
    }

    pub fn prune_receipts(
        &self,
        cutoff_timestamp_ms: i64,
        max_retained: usize,
    ) -> Result<u64, StateDbError> {
        let mut highest_pruned = kv_get_u64_conn(&self.tx, KV_HIGHEST_PRUNED_SEQ)?.unwrap_or(0);

        let max_expired: Option<i64> = self.tx.query_row(
            "SELECT MAX(seq) FROM receipts WHERE timestamp_ms < ?1",
            params![cutoff_timestamp_ms],
            |row| row.get(0),
        )?;
        if let Some(seq) = max_expired {
            highest_pruned = highest_pruned.max(from_sql_u64(seq));
            self.tx.execute(
                "DELETE FROM receipts WHERE timestamp_ms < ?1",
                params![cutoff_timestamp_ms],
            )?;
        }

        let keep = to_sql_i64(max_retained as u64);
        let max_evicted: Option<i64> = self.tx.query_row(
            "SELECT MAX(seq) FROM (
                 SELECT seq FROM receipts
                 ORDER BY seq DESC
                 LIMIT -1 OFFSET ?1
             )",
            params![keep],
            |row| row.get(0),
        )?;
        if let Some(seq) = max_evicted {
            highest_pruned = highest_pruned.max(from_sql_u64(seq));
            self.tx.execute(
                "DELETE FROM receipts
                 WHERE seq IN (
                     SELECT seq FROM receipts
                     ORDER BY seq DESC
                     LIMIT -1 OFFSET ?1
                 )",
                params![keep],
            )?;
        }

        kv_set_u64_conn(&self.tx, KV_HIGHEST_PRUNED_SEQ, highest_pruned)?;
        Ok(highest_pruned)
    }

    pub fn kv_get(&self, key: &str) -> Result<Option<String>, StateDbError> {
        kv_get_conn(&self.tx, key)
    }

    pub fn kv_set(&self, key: &str, value: &str) -> Result<(), StateDbError> {
        kv_set_conn(&self.tx, key, value)
    }

    pub fn kv_delete(&self, key: &str) -> Result<bool, StateDbError> {
        kv_delete_conn(&self.tx, key)
    }

    pub fn kv_get_u64(&self, key: &str) -> Result<Option<u64>, StateDbError> {
        kv_get_u64_conn(&self.tx, key)
    }

    pub fn kv_set_u64(&self, key: &str, value: u64) -> Result<(), StateDbError> {
        kv_set_u64_conn(&self.tx, key, value)
    }

    pub fn get_receipt_cursors(&self) -> Result<ReceiptCursors, StateDbError> {
        get_receipt_cursors_conn(&self.tx)
    }

    pub fn set_receipt_cursors(
        &self,
        next_seq: u64,
        highest_pruned_seq: u64,
    ) -> Result<(), StateDbError> {
        kv_set_u64_conn(&self.tx, KV_NEXT_SEQ, next_seq)?;
        kv_set_u64_conn(&self.tx, KV_HIGHEST_PRUNED_SEQ, highest_pruned_seq)?;
        Ok(())
    }

    pub fn upsert_pending_ack(&self, ack: &PendingInboxAckRow) -> Result<(), StateDbError> {
        upsert_pending_ack_conn(&self.tx, ack)
    }

    pub fn delete_pending_ack(
        &self,
        safe_name: &str,
        arrival_id: &str,
    ) -> Result<bool, StateDbError> {
        delete_pending_ack_conn(&self.tx, safe_name, arrival_id)
    }

    pub fn load_pending_acks(&self) -> Result<Vec<PendingInboxAckRow>, StateDbError> {
        load_pending_acks_conn(&self.tx)
    }

    pub fn upsert_staging_lease(&self, lease: &StagingLeaseRow) -> Result<(), StateDbError> {
        upsert_staging_lease_conn(&self.tx, lease)
    }

    pub fn get_staging_lease(
        &self,
        lease_id: &str,
    ) -> Result<Option<StagingLeaseRow>, StateDbError> {
        get_staging_lease_conn(&self.tx, lease_id)
    }

    pub fn load_staging_leases(&self) -> Result<Vec<StagingLeaseRow>, StateDbError> {
        load_staging_leases_conn(&self.tx)
    }

    pub fn load_staging_leases_for_job(
        &self,
        job_id: &str,
    ) -> Result<Vec<StagingLeaseRow>, StateDbError> {
        load_staging_leases_for_job_conn(&self.tx, job_id)
    }

    pub fn list_expired_staging_leases(
        &self,
        now_ms: i64,
    ) -> Result<Vec<StagingLeaseRow>, StateDbError> {
        list_expired_staging_leases_conn(&self.tx, now_ms)
    }

    pub fn extend_staging_lease(
        &self,
        lease_id: &str,
        new_expires_at_ms: i64,
    ) -> Result<bool, StateDbError> {
        extend_staging_lease_conn(&self.tx, lease_id, new_expires_at_ms)
    }

    pub fn delete_staging_lease(&self, lease_id: &str) -> Result<bool, StateDbError> {
        delete_staging_lease_conn(&self.tx, lease_id)
    }
}

// ---------------------------------------------------------------------------
// Connection configuration & versioned migrations
// ---------------------------------------------------------------------------

fn configure_connection(conn: &Connection) -> Result<(), StateDbError> {
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;
         PRAGMA busy_timeout = 5000;",
    )?;
    Ok(())
}

fn tighten_unix_db_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(path) {
            if meta.is_file() {
                let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
            }
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

fn run_migrations(conn: &mut Connection) -> Result<(), StateDbError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_version (
             version INTEGER PRIMARY KEY,
             applied_at_ms INTEGER NOT NULL
         );",
    )?;

    let current: i64 = conn.query_row(
        "SELECT COALESCE(MAX(version), 0) FROM schema_version",
        [],
        |row| row.get(0),
    )?;

    if current > CURRENT_SCHEMA_VERSION {
        return Err(StateDbError::UnsupportedSchemaVersion {
            found: current,
            supported: CURRENT_SCHEMA_VERSION,
        });
    }

    if current < 1 {
        let tx = conn.transaction()?;
        apply_migration_v1(&tx)?;
        tx.execute(
            "INSERT INTO schema_version (version, applied_at_ms) VALUES (?1, ?2)",
            params![1i64, now_ms()],
        )?;
        tx.commit()?;
    }

    Ok(())
}

fn apply_migration_v1(tx: &Transaction<'_>) -> Result<(), StateDbError> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS transfer_jobs (
             id TEXT PRIMARY KEY,
             kind TEXT NOT NULL,
             request_json TEXT NOT NULL,
             status TEXT NOT NULL,
             attempt INTEGER NOT NULL DEFAULT 0,
             max_attempts INTEGER NOT NULL DEFAULT 5,
             next_retry_at_ms INTEGER,
             bytes_done INTEGER NOT NULL DEFAULT 0,
             bytes_total INTEGER NOT NULL DEFAULT 0,
             resumed_bytes INTEGER NOT NULL DEFAULT 0,
             stage_tag TEXT,
             destination_changed INTEGER NOT NULL DEFAULT 0,
             verified TEXT,
             error TEXT,
             error_kind TEXT,
             created_at_ms INTEGER NOT NULL,
             updated_at_ms INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_transfer_jobs_status_updated
             ON transfer_jobs(status, updated_at_ms);
         CREATE INDEX IF NOT EXISTS idx_transfer_jobs_kind_status
             ON transfer_jobs(kind, status);

         CREATE TABLE IF NOT EXISTS transfer_items (
             job_id TEXT NOT NULL,
             rel_path TEXT NOT NULL,
             item_kind TEXT NOT NULL,
             size INTEGER NOT NULL,
             mtime INTEGER NOT NULL,
             bytes_committed INTEGER NOT NULL DEFAULT 0,
             prefix_hash TEXT,
             final_sha256 TEXT,
             status TEXT NOT NULL,
             error TEXT,
             error_kind TEXT,
             updated_at_ms INTEGER NOT NULL,
             PRIMARY KEY (job_id, rel_path),
             FOREIGN KEY (job_id) REFERENCES transfer_jobs(id) ON DELETE CASCADE
         );
         CREATE INDEX IF NOT EXISTS idx_transfer_items_job_status
             ON transfer_items(job_id, status);

         CREATE TABLE IF NOT EXISTS receipts (
             seq INTEGER PRIMARY KEY,
             id TEXT,
             name TEXT NOT NULL,
             saved_name TEXT,
             saved_path TEXT NOT NULL,
             size INTEGER NOT NULL,
             peer_name TEXT,
             direction TEXT,
             status TEXT NOT NULL,
             error TEXT,
             recovery TEXT,
             receive_id TEXT,
             landing_id TEXT,
             verified TEXT,
             timestamp_ms INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_receipts_timestamp
             ON receipts(timestamp_ms);

         CREATE TABLE IF NOT EXISTS kv_meta (
             key TEXT PRIMARY KEY,
             value TEXT NOT NULL
         );
         INSERT OR IGNORE INTO kv_meta (key, value) VALUES ('highest_pruned_seq', '0');
         INSERT OR IGNORE INTO kv_meta (key, value) VALUES ('next_seq', '1');

         CREATE TABLE IF NOT EXISTS pending_inbox_acks (
             safe_name TEXT NOT NULL,
             arrival_id TEXT NOT NULL,
             saved_path TEXT NOT NULL,
             size INTEGER NOT NULL DEFAULT 0,
             receive_id TEXT,
             created_at_ms INTEGER NOT NULL,
             PRIMARY KEY (safe_name, arrival_id)
         );

         CREATE TABLE IF NOT EXISTS staging_leases (
             lease_id TEXT PRIMARY KEY,
             kind TEXT NOT NULL,
             host_key TEXT NOT NULL,
             user_name TEXT NOT NULL,
             dir_path TEXT NOT NULL,
             stage_name TEXT NOT NULL,
             job_id TEXT,
             created_at_ms INTEGER NOT NULL,
             expires_at_ms INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_staging_leases_expires
             ON staging_leases(expires_at_ms);
         CREATE INDEX IF NOT EXISTS idx_staging_leases_job_id
             ON staging_leases(job_id);",
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Internal SQL helpers shared by StateDb and StateDbTx
// ---------------------------------------------------------------------------

fn row_to_job(row: &Row<'_>) -> rusqlite::Result<TransferJobRow> {
    Ok(TransferJobRow {
        id: row.get(0)?,
        kind: row.get(1)?,
        request_json: row.get(2)?,
        status: row.get(3)?,
        attempt: from_sql_u32(row.get::<_, i64>(4)?),
        max_attempts: from_sql_u32(row.get::<_, i64>(5)?),
        next_retry_at_ms: row.get(6)?,
        bytes_done: from_sql_u64(row.get::<_, i64>(7)?),
        bytes_total: from_sql_u64(row.get::<_, i64>(8)?),
        resumed_bytes: from_sql_u64(row.get::<_, i64>(9)?),
        stage_tag: row.get(10)?,
        destination_changed: row.get::<_, i64>(11)? != 0,
        verified: row.get(12)?,
        error: row.get(13)?,
        error_kind: row.get(14)?,
        created_at_ms: row.get(15)?,
        updated_at_ms: row.get(16)?,
    })
}

const JOB_SELECT_COLS: &str = "id, kind, request_json, status, attempt, max_attempts,
     next_retry_at_ms, bytes_done, bytes_total, resumed_bytes, stage_tag,
     destination_changed, verified, error, error_kind, created_at_ms, updated_at_ms";

fn upsert_job_conn(conn: &Connection, job: &TransferJobRow) -> Result<(), StateDbError> {
    conn.execute(
        "INSERT INTO transfer_jobs (
             id, kind, request_json, status, attempt, max_attempts,
             next_retry_at_ms, bytes_done, bytes_total, resumed_bytes,
             stage_tag, destination_changed, verified, error, error_kind,
             created_at_ms, updated_at_ms
         ) VALUES (
             ?1, ?2, ?3, ?4, ?5, ?6,
             ?7, ?8, ?9, ?10,
             ?11, ?12, ?13, ?14, ?15,
             ?16, ?17
         )
         ON CONFLICT(id) DO UPDATE SET
             kind = excluded.kind,
             request_json = excluded.request_json,
             status = excluded.status,
             attempt = excluded.attempt,
             max_attempts = excluded.max_attempts,
             next_retry_at_ms = excluded.next_retry_at_ms,
             bytes_done = excluded.bytes_done,
             bytes_total = excluded.bytes_total,
             resumed_bytes = excluded.resumed_bytes,
             stage_tag = excluded.stage_tag,
             destination_changed = excluded.destination_changed,
             verified = excluded.verified,
             error = excluded.error,
             error_kind = excluded.error_kind,
             created_at_ms = excluded.created_at_ms,
             updated_at_ms = excluded.updated_at_ms",
        params![
            job.id,
            job.kind,
            job.request_json,
            job.status,
            i64::from(job.attempt),
            i64::from(job.max_attempts),
            job.next_retry_at_ms,
            to_sql_i64(job.bytes_done),
            to_sql_i64(job.bytes_total),
            to_sql_i64(job.resumed_bytes),
            job.stage_tag,
            if job.destination_changed { 1i64 } else { 0i64 },
            job.verified,
            job.error,
            job.error_kind,
            job.created_at_ms,
            job.updated_at_ms,
        ],
    )?;
    Ok(())
}

fn get_job_conn(conn: &Connection, id: &str) -> Result<Option<TransferJobRow>, StateDbError> {
    let sql = format!("SELECT {JOB_SELECT_COLS} FROM transfer_jobs WHERE id = ?1");
    let row = conn.query_row(&sql, params![id], row_to_job).optional()?;
    Ok(row)
}

fn list_jobs_conn(
    conn: &Connection,
    kind: Option<&str>,
    limit: Option<usize>,
) -> Result<Vec<TransferJobRow>, StateDbError> {
    let lim = limit.map(|l| to_sql_i64(l as u64)).unwrap_or(-1);
    let mut out = Vec::new();
    match kind {
        Some(k) => {
            let sql = format!(
                "SELECT {JOB_SELECT_COLS} FROM transfer_jobs
                 WHERE kind = ?1
                 ORDER BY created_at_ms DESC, id DESC
                 LIMIT ?2"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(params![k, lim], row_to_job)?;
            for row in rows {
                out.push(row?);
            }
        }
        None => {
            let sql = format!(
                "SELECT {JOB_SELECT_COLS} FROM transfer_jobs
                 ORDER BY created_at_ms DESC, id DESC
                 LIMIT ?1"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(params![lim], row_to_job)?;
            for row in rows {
                out.push(row?);
            }
        }
    }
    Ok(out)
}

fn load_resumable_jobs_conn(conn: &Connection) -> Result<Vec<TransferJobRow>, StateDbError> {
    let sql = format!(
        "SELECT {JOB_SELECT_COLS} FROM transfer_jobs
         WHERE status IN ('queued', 'running', 'waiting_retry', 'paused')
         ORDER BY created_at_ms ASC, id ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], row_to_job)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

fn update_job_progress_conn(
    conn: &Connection,
    id: &str,
    bytes_done: u64,
    bytes_total: u64,
    resumed_bytes: u64,
    updated_at_ms: i64,
) -> Result<bool, StateDbError> {
    let changed = conn.execute(
        "UPDATE transfer_jobs
         SET bytes_done = ?2, bytes_total = ?3, resumed_bytes = ?4, updated_at_ms = ?5
         WHERE id = ?1",
        params![
            id,
            to_sql_i64(bytes_done),
            to_sql_i64(bytes_total),
            to_sql_i64(resumed_bytes),
            updated_at_ms,
        ],
    )?;
    Ok(changed > 0)
}

#[allow(clippy::too_many_arguments)]
fn update_job_status_conn(
    conn: &Connection,
    id: &str,
    status: &str,
    attempt: u32,
    next_retry_at_ms: Option<i64>,
    error: Option<&str>,
    error_kind: Option<&str>,
    updated_at_ms: i64,
) -> Result<bool, StateDbError> {
    let changed = conn.execute(
        "UPDATE transfer_jobs
         SET status = ?2, attempt = ?3, next_retry_at_ms = ?4,
             error = ?5, error_kind = ?6, updated_at_ms = ?7
         WHERE id = ?1",
        params![
            id,
            status,
            i64::from(attempt),
            next_retry_at_ms,
            error,
            error_kind,
            updated_at_ms,
        ],
    )?;
    Ok(changed > 0)
}

fn mark_job_stage_conn(
    conn: &Connection,
    id: &str,
    stage_tag: Option<&str>,
    destination_changed: bool,
    updated_at_ms: i64,
) -> Result<bool, StateDbError> {
    let changed = conn.execute(
        "UPDATE transfer_jobs
         SET stage_tag = ?2, destination_changed = ?3, updated_at_ms = ?4
         WHERE id = ?1",
        params![
            id,
            stage_tag,
            if destination_changed { 1i64 } else { 0i64 },
            updated_at_ms,
        ],
    )?;
    Ok(changed > 0)
}

fn mark_job_verified_conn(
    conn: &Connection,
    id: &str,
    verified: Option<&str>,
    updated_at_ms: i64,
) -> Result<bool, StateDbError> {
    let changed = conn.execute(
        "UPDATE transfer_jobs
         SET verified = ?2, updated_at_ms = ?3
         WHERE id = ?1",
        params![id, verified, updated_at_ms],
    )?;
    Ok(changed > 0)
}

fn delete_job_conn(conn: &Connection, id: &str) -> Result<bool, StateDbError> {
    let changed = conn.execute("DELETE FROM transfer_jobs WHERE id = ?1", params![id])?;
    Ok(changed > 0)
}

fn row_to_item(row: &Row<'_>) -> rusqlite::Result<TransferItemRow> {
    Ok(TransferItemRow {
        job_id: row.get(0)?,
        rel_path: row.get(1)?,
        item_kind: row.get(2)?,
        size: from_sql_u64(row.get::<_, i64>(3)?),
        mtime: row.get(4)?,
        bytes_committed: from_sql_u64(row.get::<_, i64>(5)?),
        prefix_hash: row.get(6)?,
        final_sha256: row.get(7)?,
        status: row.get(8)?,
        error: row.get(9)?,
        error_kind: row.get(10)?,
        updated_at_ms: row.get(11)?,
    })
}

const ITEM_SELECT_COLS: &str = "job_id, rel_path, item_kind, size, mtime, bytes_committed,
     prefix_hash, final_sha256, status, error, error_kind, updated_at_ms";

fn upsert_item_checkpoint_conn(
    conn: &Connection,
    item: &TransferItemRow,
) -> Result<(), StateDbError> {
    conn.execute(
        "INSERT INTO transfer_items (
             job_id, rel_path, item_kind, size, mtime, bytes_committed,
             prefix_hash, final_sha256, status, error, error_kind, updated_at_ms
         ) VALUES (
             ?1, ?2, ?3, ?4, ?5, ?6,
             ?7, ?8, ?9, ?10, ?11, ?12
         )
         ON CONFLICT(job_id, rel_path) DO UPDATE SET
             item_kind = excluded.item_kind,
             size = excluded.size,
             mtime = excluded.mtime,
             bytes_committed = excluded.bytes_committed,
             prefix_hash = excluded.prefix_hash,
             final_sha256 = excluded.final_sha256,
             status = excluded.status,
             error = excluded.error,
             error_kind = excluded.error_kind,
             updated_at_ms = excluded.updated_at_ms",
        params![
            item.job_id,
            item.rel_path,
            item.item_kind,
            to_sql_i64(item.size),
            item.mtime,
            to_sql_i64(item.bytes_committed),
            item.prefix_hash,
            item.final_sha256,
            item.status,
            item.error,
            item.error_kind,
            item.updated_at_ms,
        ],
    )?;
    Ok(())
}

fn get_item_conn(
    conn: &Connection,
    job_id: &str,
    rel_path: &str,
) -> Result<Option<TransferItemRow>, StateDbError> {
    let sql = format!(
        "SELECT {ITEM_SELECT_COLS} FROM transfer_items
         WHERE job_id = ?1 AND rel_path = ?2"
    );
    let row = conn
        .query_row(&sql, params![job_id, rel_path], row_to_item)
        .optional()?;
    Ok(row)
}

fn load_job_items_conn(
    conn: &Connection,
    job_id: &str,
) -> Result<Vec<TransferItemRow>, StateDbError> {
    let sql = format!(
        "SELECT {ITEM_SELECT_COLS} FROM transfer_items
         WHERE job_id = ?1
         ORDER BY rel_path ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params![job_id], row_to_item)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

fn load_incomplete_job_items_conn(
    conn: &Connection,
    job_id: &str,
) -> Result<Vec<TransferItemRow>, StateDbError> {
    let sql = format!(
        "SELECT {ITEM_SELECT_COLS} FROM transfer_items
         WHERE job_id = ?1 AND status NOT IN ('committed', 'skipped')
         ORDER BY rel_path ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params![job_id], row_to_item)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

fn delete_job_items_conn(conn: &Connection, job_id: &str) -> Result<usize, StateDbError> {
    let deleted = conn.execute(
        "DELETE FROM transfer_items WHERE job_id = ?1",
        params![job_id],
    )?;
    Ok(deleted)
}

fn row_to_receipt(row: &Row<'_>) -> rusqlite::Result<ReceiptRow> {
    Ok(ReceiptRow {
        seq: from_sql_u64(row.get::<_, i64>(0)?),
        id: row.get(1)?,
        name: row.get(2)?,
        saved_name: row.get(3)?,
        saved_path: row.get(4)?,
        size: from_sql_u64(row.get::<_, i64>(5)?),
        peer_name: row.get(6)?,
        direction: row.get(7)?,
        status: row.get(8)?,
        error: row.get(9)?,
        recovery: row.get(10)?,
        receive_id: row.get(11)?,
        landing_id: row.get(12)?,
        verified: row.get(13)?,
        timestamp_ms: row.get(14)?,
    })
}

const RECEIPT_SELECT_COLS: &str = "seq, id, name, saved_name, saved_path, size, peer_name,
     direction, status, error, recovery, receive_id, landing_id, verified, timestamp_ms";

fn upsert_receipt_conn(conn: &Connection, receipt: &ReceiptRow) -> Result<(), StateDbError> {
    conn.execute(
        "INSERT INTO receipts (
             seq, id, name, saved_name, saved_path, size, peer_name,
             direction, status, error, recovery, receive_id, landing_id,
             verified, timestamp_ms
         ) VALUES (
             ?1, ?2, ?3, ?4, ?5, ?6, ?7,
             ?8, ?9, ?10, ?11, ?12, ?13,
             ?14, ?15
         )
         ON CONFLICT(seq) DO UPDATE SET
             id = excluded.id,
             name = excluded.name,
             saved_name = excluded.saved_name,
             saved_path = excluded.saved_path,
             size = excluded.size,
             peer_name = excluded.peer_name,
             direction = excluded.direction,
             status = excluded.status,
             error = excluded.error,
             recovery = excluded.recovery,
             receive_id = excluded.receive_id,
             landing_id = excluded.landing_id,
             verified = excluded.verified,
             timestamp_ms = excluded.timestamp_ms",
        params![
            to_sql_i64(receipt.seq),
            receipt.id,
            receipt.name,
            receipt.saved_name,
            receipt.saved_path,
            to_sql_i64(receipt.size),
            receipt.peer_name,
            receipt.direction,
            receipt.status,
            receipt.error,
            receipt.recovery,
            receipt.receive_id,
            receipt.landing_id,
            receipt.verified,
            receipt.timestamp_ms,
        ],
    )?;
    Ok(())
}

fn get_receipt_conn(conn: &Connection, seq: u64) -> Result<Option<ReceiptRow>, StateDbError> {
    let sql = format!("SELECT {RECEIPT_SELECT_COLS} FROM receipts WHERE seq = ?1");
    let row = conn
        .query_row(&sql, params![to_sql_i64(seq)], row_to_receipt)
        .optional()?;
    Ok(row)
}

fn load_all_receipts_conn(conn: &Connection) -> Result<Vec<ReceiptRow>, StateDbError> {
    let sql = format!("SELECT {RECEIPT_SELECT_COLS} FROM receipts ORDER BY seq ASC");
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], row_to_receipt)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

fn load_receipts_since_conn(
    conn: &Connection,
    since_seq: u64,
    limit: usize,
) -> Result<Vec<ReceiptRow>, StateDbError> {
    let sql = format!(
        "SELECT {RECEIPT_SELECT_COLS} FROM receipts
         WHERE seq > ?1
         ORDER BY seq ASC
         LIMIT ?2"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(
        params![to_sql_i64(since_seq), to_sql_i64(limit as u64)],
        row_to_receipt,
    )?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

fn delete_receipt_conn(conn: &Connection, seq: u64) -> Result<bool, StateDbError> {
    let deleted = conn.execute(
        "DELETE FROM receipts WHERE seq = ?1",
        params![to_sql_i64(seq)],
    )?;
    Ok(deleted > 0)
}

fn kv_get_conn(conn: &Connection, key: &str) -> Result<Option<String>, StateDbError> {
    let val = conn
        .query_row(
            "SELECT value FROM kv_meta WHERE key = ?1",
            params![key],
            |row| row.get(0),
        )
        .optional()?;
    Ok(val)
}

fn kv_set_conn(conn: &Connection, key: &str, value: &str) -> Result<(), StateDbError> {
    conn.execute(
        "INSERT INTO kv_meta (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

fn kv_delete_conn(conn: &Connection, key: &str) -> Result<bool, StateDbError> {
    let deleted = conn.execute("DELETE FROM kv_meta WHERE key = ?1", params![key])?;
    Ok(deleted > 0)
}

fn kv_get_u64_conn(conn: &Connection, key: &str) -> Result<Option<u64>, StateDbError> {
    match kv_get_conn(conn, key)? {
        Some(raw) => raw
            .parse::<u64>()
            .map(Some)
            .map_err(|e| StateDbError::InvalidValue {
                field: "kv_meta.value",
                detail: format!("key '{key}' value '{raw}' is not u64: {e}"),
            }),
        None => Ok(None),
    }
}

fn kv_set_u64_conn(conn: &Connection, key: &str, value: u64) -> Result<(), StateDbError> {
    kv_set_conn(conn, key, &value.to_string())
}

fn get_receipt_cursors_conn(conn: &Connection) -> Result<ReceiptCursors, StateDbError> {
    let next_seq = kv_get_u64_conn(conn, KV_NEXT_SEQ)?.unwrap_or(1);
    let highest_pruned_seq = kv_get_u64_conn(conn, KV_HIGHEST_PRUNED_SEQ)?.unwrap_or(0);
    Ok(ReceiptCursors {
        next_seq,
        highest_pruned_seq,
    })
}

fn row_to_pending_ack(row: &Row<'_>) -> rusqlite::Result<PendingInboxAckRow> {
    Ok(PendingInboxAckRow {
        safe_name: row.get(0)?,
        arrival_id: row.get(1)?,
        saved_path: row.get(2)?,
        size: from_sql_u64(row.get::<_, i64>(3)?),
        receive_id: row.get(4)?,
        created_at_ms: row.get(5)?,
    })
}

fn upsert_pending_ack_conn(
    conn: &Connection,
    ack: &PendingInboxAckRow,
) -> Result<(), StateDbError> {
    conn.execute(
        "INSERT INTO pending_inbox_acks (
             safe_name, arrival_id, saved_path, size, receive_id, created_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(safe_name, arrival_id) DO UPDATE SET
             saved_path = excluded.saved_path,
             size = excluded.size,
             receive_id = excluded.receive_id,
             created_at_ms = excluded.created_at_ms",
        params![
            ack.safe_name,
            ack.arrival_id,
            ack.saved_path,
            to_sql_i64(ack.size),
            ack.receive_id,
            ack.created_at_ms,
        ],
    )?;
    Ok(())
}

fn delete_pending_ack_conn(
    conn: &Connection,
    safe_name: &str,
    arrival_id: &str,
) -> Result<bool, StateDbError> {
    let deleted = conn.execute(
        "DELETE FROM pending_inbox_acks WHERE safe_name = ?1 AND arrival_id = ?2",
        params![safe_name, arrival_id],
    )?;
    Ok(deleted > 0)
}

fn load_pending_acks_conn(conn: &Connection) -> Result<Vec<PendingInboxAckRow>, StateDbError> {
    let mut stmt = conn.prepare(
        "SELECT safe_name, arrival_id, saved_path, size, receive_id, created_at_ms
         FROM pending_inbox_acks
         ORDER BY created_at_ms ASC, safe_name ASC, arrival_id ASC",
    )?;
    let rows = stmt.query_map([], row_to_pending_ack)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

fn row_to_staging_lease(row: &Row<'_>) -> rusqlite::Result<StagingLeaseRow> {
    Ok(StagingLeaseRow {
        lease_id: row.get(0)?,
        kind: row.get(1)?,
        host_key: row.get(2)?,
        user_name: row.get(3)?,
        dir_path: row.get(4)?,
        stage_name: row.get(5)?,
        job_id: row.get(6)?,
        created_at_ms: row.get(7)?,
        expires_at_ms: row.get(8)?,
    })
}

const LEASE_SELECT_COLS: &str = "lease_id, kind, host_key, user_name, dir_path,
     stage_name, job_id, created_at_ms, expires_at_ms";

fn upsert_staging_lease_conn(
    conn: &Connection,
    lease: &StagingLeaseRow,
) -> Result<(), StateDbError> {
    conn.execute(
        "INSERT INTO staging_leases (
             lease_id, kind, host_key, user_name, dir_path,
             stage_name, job_id, created_at_ms, expires_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT(lease_id) DO UPDATE SET
             kind = excluded.kind,
             host_key = excluded.host_key,
             user_name = excluded.user_name,
             dir_path = excluded.dir_path,
             stage_name = excluded.stage_name,
             job_id = excluded.job_id,
             created_at_ms = excluded.created_at_ms,
             expires_at_ms = excluded.expires_at_ms",
        params![
            lease.lease_id,
            lease.kind,
            lease.host_key,
            lease.user_name,
            lease.dir_path,
            lease.stage_name,
            lease.job_id,
            lease.created_at_ms,
            lease.expires_at_ms,
        ],
    )?;
    Ok(())
}

fn get_staging_lease_conn(
    conn: &Connection,
    lease_id: &str,
) -> Result<Option<StagingLeaseRow>, StateDbError> {
    let sql = format!("SELECT {LEASE_SELECT_COLS} FROM staging_leases WHERE lease_id = ?1");
    let row = conn
        .query_row(&sql, params![lease_id], row_to_staging_lease)
        .optional()?;
    Ok(row)
}

fn load_staging_leases_conn(conn: &Connection) -> Result<Vec<StagingLeaseRow>, StateDbError> {
    let sql = format!(
        "SELECT {LEASE_SELECT_COLS} FROM staging_leases
         ORDER BY created_at_ms ASC, lease_id ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], row_to_staging_lease)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

fn load_staging_leases_for_job_conn(
    conn: &Connection,
    job_id: &str,
) -> Result<Vec<StagingLeaseRow>, StateDbError> {
    let sql = format!(
        "SELECT {LEASE_SELECT_COLS} FROM staging_leases
         WHERE job_id = ?1
         ORDER BY created_at_ms ASC, lease_id ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params![job_id], row_to_staging_lease)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

fn list_expired_staging_leases_conn(
    conn: &Connection,
    now_ms: i64,
) -> Result<Vec<StagingLeaseRow>, StateDbError> {
    let sql = format!(
        "SELECT {LEASE_SELECT_COLS} FROM staging_leases
         WHERE expires_at_ms <= ?1
         ORDER BY expires_at_ms ASC, lease_id ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params![now_ms], row_to_staging_lease)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

fn extend_staging_lease_conn(
    conn: &Connection,
    lease_id: &str,
    new_expires_at_ms: i64,
) -> Result<bool, StateDbError> {
    let changed = conn.execute(
        "UPDATE staging_leases SET expires_at_ms = ?2 WHERE lease_id = ?1",
        params![lease_id, new_expires_at_ms],
    )?;
    Ok(changed > 0)
}

fn delete_staging_lease_conn(conn: &Connection, lease_id: &str) -> Result<bool, StateDbError> {
    let deleted = conn.execute(
        "DELETE FROM staging_leases WHERE lease_id = ?1",
        params![lease_id],
    )?;
    Ok(deleted > 0)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDbDir {
        dir: PathBuf,
    }

    impl TempDbDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "taildrop-state-db-test-{}-{}-{}",
                label,
                std::process::id(),
                n
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("create temp test dir");
            Self { dir }
        }

        fn db_path(&self) -> PathBuf {
            default_state_db_path(&self.dir)
        }
    }

    impl Drop for TempDbDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn sample_job(id: &str, kind: &str, status: &str, created_at_ms: i64) -> TransferJobRow {
        TransferJobRow {
            id: id.to_string(),
            kind: kind.to_string(),
            request_json: format!(r#"{{"id":"{id}","kind":"{kind}"}}"#),
            status: status.to_string(),
            attempt: 1,
            max_attempts: 5,
            next_retry_at_ms: Some(created_at_ms + 5_000),
            bytes_done: 4_194_304,
            bytes_total: 10_485_760,
            resumed_bytes: 1_048_576,
            stage_tag: Some("a1b2c3d4e5f60708".to_string()),
            destination_changed: false,
            verified: None,
            error: Some("connection reset".to_string()),
            error_kind: Some("unreachable".to_string()),
            created_at_ms,
            updated_at_ms: created_at_ms + 250,
        }
    }

    #[test]
    fn wal_mode_and_migrations_initialize_cleanly_on_disk() {
        let tmp = TempDbDir::new("wal");
        let db_path = tmp.db_path();
        assert!(!db_path.exists());

        let db = StateDb::open_in_app_data_dir(&tmp.dir).expect("open db");
        assert_eq!(db.path(), Some(db_path.as_path()));
        assert!(db_path.exists());
        assert_eq!(
            db.journal_mode()
                .expect("journal_mode")
                .to_ascii_lowercase(),
            "wal"
        );
        assert_eq!(
            db.schema_version().expect("schema_version"),
            CURRENT_SCHEMA_VERSION
        );

        let cursors = db.get_receipt_cursors().expect("default cursors");
        assert_eq!(
            cursors,
            ReceiptCursors {
                next_seq: 1,
                highest_pruned_seq: 0,
            }
        );

        // Reopening is idempotent and preserves WAL mode and schema version.
        drop(db);
        let reopened = StateDb::open_at(&db_path).expect("reopen db");
        assert_eq!(
            reopened
                .journal_mode()
                .expect("reopened journal_mode")
                .to_ascii_lowercase(),
            "wal"
        );
        assert_eq!(
            reopened.schema_version().expect("reopened schema_version"),
            CURRENT_SCHEMA_VERSION
        );
    }

    #[test]
    fn rejects_future_schema_version() {
        let tmp = TempDbDir::new("future-schema");
        let db_path = tmp.db_path();
        {
            let db = StateDb::open_at(&db_path).expect("open db");
            let conn = db.conn.lock().unwrap_or_else(|p| p.into_inner());
            conn.execute(
                "INSERT INTO schema_version (version, applied_at_ms) VALUES (?1, ?2)",
                params![CURRENT_SCHEMA_VERSION + 10, now_ms()],
            )
            .expect("insert future version");
        }

        let err = StateDb::open_at(&db_path).expect_err("must reject newer schema");
        match err {
            StateDbError::UnsupportedSchemaVersion { found, supported } => {
                assert_eq!(found, CURRENT_SCHEMA_VERSION + 10);
                assert_eq!(supported, CURRENT_SCHEMA_VERSION);
            }
            other => panic!("expected UnsupportedSchemaVersion, got {other:?}"),
        }
    }

    #[test]
    fn crash_reopen_persists_all_five_tables_and_kv_meta() {
        let tmp = TempDbDir::new("crash-reopen");
        let db_path = tmp.db_path();

        let job = sample_job(
            "job-1",
            JOB_KIND_BROWSER_COPY,
            JOB_STATUS_WAITING_RETRY,
            1000,
        );
        let item = TransferItemRow {
            job_id: "job-1".to_string(),
            rel_path: "photos/2026/img.raw".to_string(),
            item_kind: "file".to_string(),
            size: 10_485_760,
            mtime: 1_700_000_123,
            bytes_committed: 4_194_304,
            prefix_hash: Some("blake3:deadbeef".to_string()),
            final_sha256: None,
            status: ITEM_STATUS_IN_PROGRESS.to_string(),
            error: None,
            error_kind: None,
            updated_at_ms: 1500,
        };
        let receipt = ReceiptRow {
            seq: 7,
            id: Some("recv-1500-0001".to_string()),
            name: "archive.tar.zst".to_string(),
            saved_name: Some("archive (1).tar.zst".to_string()),
            saved_path: "/Users/test/Downloads/archive (1).tar.zst".to_string(),
            size: 98_765_432,
            peer_name: Some("macbook-pro".to_string()),
            direction: Some("received".to_string()),
            status: "saved".to_string(),
            error: None,
            recovery: None,
            receive_id: Some("rid-7".to_string()),
            landing_id: Some("lid-7".to_string()),
            verified: Some(VERIFIED_END_TO_END.to_string()),
            timestamp_ms: 1600,
        };
        let ack = PendingInboxAckRow {
            safe_name: "archive.tar.zst".to_string(),
            arrival_id: "arr-001".to_string(),
            saved_path: "/Users/test/Downloads/archive (1).tar.zst".to_string(),
            size: 98_765_432,
            receive_id: Some("rid-7".to_string()),
            created_at_ms: 1601,
        };
        let lease = StagingLeaseRow {
            lease_id: "lease-1".to_string(),
            kind: "remote_browser".to_string(),
            host_key: "100.64.0.10".to_string(),
            user_name: "alice".to_string(),
            dir_path: "/home/alice/backup".to_string(),
            stage_name: ".tailfiles-incoming-a1b2c3d4e5f60708".to_string(),
            job_id: Some("job-1".to_string()),
            created_at_ms: 1000,
            expires_at_ms: 86_401_000,
        };

        {
            let db = StateDb::open_at(&db_path).expect("open db");
            db.upsert_job(&job).expect("upsert job");
            db.upsert_item_checkpoint(&item).expect("upsert item");
            db.upsert_receipt(&receipt).expect("upsert receipt");
            db.set_receipt_cursors(8, 2).expect("set cursors");
            db.upsert_pending_ack(&ack).expect("upsert ack");
            db.upsert_staging_lease(&lease).expect("upsert lease");

            // While the connection is still open (no close checkpoint), verify
            // WAL file exists and snapshot main+wal files to simulate a hard crash.
            let wal_src = PathBuf::from(format!("{}-wal", db_path.display()));
            assert!(wal_src.exists(), "WAL file should exist after writes");
            let crash_copy = TempDbDir::new("crash-wal-replay");
            let crash_db_path = crash_copy.db_path();
            std::fs::copy(&db_path, &crash_db_path).expect("copy main db");
            std::fs::copy(
                &wal_src,
                PathBuf::from(format!("{}-wal", crash_db_path.display())),
            )
            .expect("copy wal");
            let recovered = StateDb::open_at(&crash_db_path).expect("recover from wal");
            assert_eq!(
                recovered.get_job("job-1").expect("wal job"),
                Some(job.clone())
            );
            assert_eq!(
                recovered.load_job_items("job-1").expect("wal items"),
                vec![item.clone()]
            );
            assert_eq!(
                recovered.load_all_receipts().expect("wal receipts"),
                vec![receipt.clone()]
            );
            assert_eq!(
                recovered.load_pending_acks().expect("wal acks"),
                vec![ack.clone()]
            );
            assert_eq!(
                recovered.load_staging_leases().expect("wal leases"),
                vec![lease.clone()]
            );
        }

        let reopened = StateDb::open_at(&db_path).expect("reopen after crash");
        assert_eq!(reopened.get_job("job-1").expect("get job"), Some(job));
        assert_eq!(
            reopened.load_job_items("job-1").expect("load items"),
            vec![item]
        );
        assert_eq!(
            reopened.load_all_receipts().expect("load receipts"),
            vec![receipt]
        );
        assert_eq!(
            reopened.get_receipt_cursors().expect("get cursors"),
            ReceiptCursors {
                next_seq: 8,
                highest_pruned_seq: 2,
            }
        );
        assert_eq!(
            reopened.load_pending_acks().expect("load pending acks"),
            vec![ack]
        );
        assert_eq!(
            reopened.load_staging_leases().expect("load leases"),
            vec![lease]
        );
    }

    #[test]
    fn item_checkpoint_resume_and_cascade_delete() {
        let db = StateDb::open_in_memory().expect("open in-memory db");

        let running_job = sample_job("job-run", JOB_KIND_BROWSER_COPY, JOB_STATUS_RUNNING, 100);
        let queued_job = sample_job("job-q", JOB_KIND_TAILDROP_SEND, JOB_STATUS_QUEUED, 200);
        let done_job = sample_job("job-done", JOB_KIND_BROWSER_COPY, JOB_STATUS_DONE, 300);
        let failed_job = sample_job("job-fail", JOB_KIND_TAILDROP_SEND, JOB_STATUS_FAILED, 400);
        let paused_job = sample_job("job-pause", JOB_KIND_BROWSER_COPY, JOB_STATUS_PAUSED, 500);

        for j in [
            &running_job,
            &queued_job,
            &done_job,
            &failed_job,
            &paused_job,
        ] {
            db.upsert_job(j).expect("upsert job");
        }

        let resumable: Vec<String> = db
            .load_resumable_jobs()
            .expect("load resumable")
            .into_iter()
            .map(|j| j.id)
            .collect();
        assert_eq!(resumable, vec!["job-run", "job-q", "job-pause"]);

        let items = vec![
            TransferItemRow {
                job_id: "job-run".to_string(),
                rel_path: "a.bin".to_string(),
                item_kind: "file".to_string(),
                size: 1024,
                mtime: 10,
                bytes_committed: 1024,
                prefix_hash: Some("sha256:aaa".to_string()),
                final_sha256: Some("sha256:aaa_full".to_string()),
                status: ITEM_STATUS_COMMITTED.to_string(),
                error: None,
                error_kind: None,
                updated_at_ms: 110,
            },
            TransferItemRow {
                job_id: "job-run".to_string(),
                rel_path: "b.bin".to_string(),
                item_kind: "file".to_string(),
                size: 8_388_608,
                mtime: 20,
                bytes_committed: 4_194_304,
                prefix_hash: Some("blake3:4mib_prefix".to_string()),
                final_sha256: None,
                status: ITEM_STATUS_IN_PROGRESS.to_string(),
                error: None,
                error_kind: None,
                updated_at_ms: 120,
            },
            TransferItemRow {
                job_id: "job-run".to_string(),
                rel_path: "c.bin".to_string(),
                item_kind: "file".to_string(),
                size: 512,
                mtime: 30,
                bytes_committed: 0,
                prefix_hash: None,
                final_sha256: None,
                status: ITEM_STATUS_FAILED.to_string(),
                error: Some("permission denied".to_string()),
                error_kind: Some("permission_denied".to_string()),
                updated_at_ms: 130,
            },
        ];
        db.upsert_item_checkpoints(&items)
            .expect("batch upsert items");

        // Advance checkpoint on b.bin and verify upsert updates in place.
        let mut b_updated = items[1].clone();
        b_updated.bytes_committed = 8_388_608;
        b_updated.final_sha256 = Some("sha256:bbb_full".to_string());
        b_updated.status = ITEM_STATUS_STAGED.to_string();
        b_updated.updated_at_ms = 140;
        db.upsert_item_checkpoint(&b_updated)
            .expect("update item checkpoint");

        let loaded_b = db
            .get_item("job-run", "b.bin")
            .expect("get b.bin")
            .expect("b.bin exists");
        assert_eq!(loaded_b, b_updated);

        let incomplete: Vec<String> = db
            .load_incomplete_job_items("job-run")
            .expect("load incomplete")
            .into_iter()
            .map(|i| i.rel_path)
            .collect();
        assert_eq!(incomplete, vec!["b.bin", "c.bin"]);

        // Progress/status/stage/verified partial updates.
        assert!(db
            .update_job_progress("job-run", 8_389_632, 8_390_144, 4_194_304, 150)
            .expect("update progress"));
        assert!(db
            .mark_job_stage("job-run", Some("tag-new"), true, 160)
            .expect("mark stage"));
        assert!(db
            .mark_job_verified("job-run", Some(VERIFIED_END_TO_END), 170)
            .expect("mark verified"));
        assert!(db
            .update_job_status("job-run", JOB_STATUS_DONE, 2, None, None, None, 180,)
            .expect("update status"));

        let updated_job = db.get_job("job-run").expect("get").expect("exists");
        assert_eq!(updated_job.bytes_done, 8_389_632);
        assert_eq!(updated_job.resumed_bytes, 4_194_304);
        assert_eq!(updated_job.stage_tag.as_deref(), Some("tag-new"));
        assert!(updated_job.destination_changed);
        assert_eq!(updated_job.verified.as_deref(), Some(VERIFIED_END_TO_END));
        assert_eq!(updated_job.status, JOB_STATUS_DONE);
        assert_eq!(updated_job.attempt, 2);

        // Deleting parent job cascades to transfer_items via PRAGMA foreign_keys = ON.
        assert!(db.delete_job("job-run").expect("delete job"));
        assert!(db.load_job_items("job-run").expect("load items").is_empty());
    }

    #[test]
    fn pending_ack_roundtrip_and_delete() {
        let db = StateDb::open_in_memory().expect("open db");
        let ack1 = PendingInboxAckRow {
            safe_name: "report.pdf".to_string(),
            arrival_id: "arr-1".to_string(),
            saved_path: "/tmp/report.pdf".to_string(),
            size: 1000,
            receive_id: Some("r1".to_string()),
            created_at_ms: 100,
        };
        let ack2 = PendingInboxAckRow {
            safe_name: "report.pdf".to_string(),
            arrival_id: "arr-2".to_string(),
            saved_path: "/tmp/report (1).pdf".to_string(),
            size: 2000,
            receive_id: None,
            created_at_ms: 200,
        };

        db.upsert_pending_ack(&ack1).expect("upsert ack1");
        db.upsert_pending_ack(&ack2).expect("upsert ack2");
        assert_eq!(
            db.load_pending_acks().expect("load"),
            vec![ack1.clone(), ack2.clone()]
        );

        // Upsert with same composite primary key updates in place.
        let mut ack1_updated = ack1.clone();
        ack1_updated.saved_path = "/tmp/report-final.pdf".to_string();
        ack1_updated.created_at_ms = 150;
        db.upsert_pending_ack(&ack1_updated).expect("update ack1");

        assert_eq!(
            db.load_pending_acks().expect("load after update"),
            vec![ack1_updated, ack2.clone()]
        );

        assert!(db
            .delete_pending_ack("report.pdf", "arr-1")
            .expect("delete ack1"));
        assert!(!db
            .delete_pending_ack("report.pdf", "arr-1")
            .expect("second delete is false"));
        assert_eq!(db.load_pending_acks().expect("remaining"), vec![ack2]);
    }

    #[test]
    fn expired_staging_leases_query_and_lifecycle() {
        let db = StateDb::open_in_memory().expect("open db");
        let leases = vec![
            StagingLeaseRow {
                lease_id: "l-expired-1".to_string(),
                kind: "local_browser".to_string(),
                host_key: "local".to_string(),
                user_name: "me".to_string(),
                dir_path: "/tmp/dst".to_string(),
                stage_name: ".tailfiles-incoming-1111".to_string(),
                job_id: Some("j1".to_string()),
                created_at_ms: 100,
                expires_at_ms: 500,
            },
            StagingLeaseRow {
                lease_id: "l-boundary".to_string(),
                kind: "taildrop_recv".to_string(),
                host_key: "local".to_string(),
                user_name: "me".to_string(),
                dir_path: "/tmp/dl".to_string(),
                stage_name: ".taildrop-recv-2222".to_string(),
                job_id: None,
                created_at_ms: 200,
                expires_at_ms: 1000,
            },
            StagingLeaseRow {
                lease_id: "l-fresh".to_string(),
                kind: "remote_browser".to_string(),
                host_key: "100.64.0.2".to_string(),
                user_name: "bob".to_string(),
                dir_path: "/srv/data".to_string(),
                stage_name: ".tailfiles-incoming-3333".to_string(),
                job_id: Some("j1".to_string()),
                created_at_ms: 300,
                expires_at_ms: 2000,
            },
        ];

        for lease in &leases {
            db.upsert_staging_lease(lease).expect("upsert lease");
        }

        let expired_at_1000: Vec<String> = db
            .list_expired_staging_leases(1000)
            .expect("expired at 1000")
            .into_iter()
            .map(|l| l.lease_id)
            .collect();
        assert_eq!(expired_at_1000, vec!["l-expired-1", "l-boundary"]);

        let j1_leases: Vec<String> = db
            .load_staging_leases_for_job("j1")
            .expect("for job j1")
            .into_iter()
            .map(|l| l.lease_id)
            .collect();
        assert_eq!(j1_leases, vec!["l-expired-1", "l-fresh"]);

        assert!(db
            .extend_staging_lease("l-boundary", 5000)
            .expect("extend lease"));
        let expired_after_extend: Vec<String> = db
            .list_expired_staging_leases(1000)
            .expect("expired after extend")
            .into_iter()
            .map(|l| l.lease_id)
            .collect();
        assert_eq!(expired_after_extend, vec!["l-expired-1"]);

        assert!(db
            .delete_staging_lease("l-expired-1")
            .expect("delete lease"));
        assert!(db
            .list_expired_staging_leases(1000)
            .expect("none expired")
            .is_empty());
    }

    #[test]
    fn receipts_paging_pruning_and_transaction_rollback() {
        let db = StateDb::open_in_memory().expect("open db");
        for seq in 1..=5u64 {
            db.upsert_receipt(&ReceiptRow {
                seq,
                id: Some(format!("recv-{seq}")),
                name: format!("file-{seq}.bin"),
                saved_name: Some(format!("file-{seq}.bin")),
                saved_path: format!("/tmp/file-{seq}.bin"),
                size: seq * 100,
                peer_name: Some("peer".to_string()),
                direction: Some("received".to_string()),
                status: "saved".to_string(),
                error: None,
                recovery: None,
                receive_id: None,
                landing_id: None,
                verified: Some(VERIFIED_TRANSPORT_ONLY.to_string()),
                timestamp_ms: (seq as i64) * 1000,
            })
            .expect("upsert receipt");
        }

        let page = db.load_receipts_since(2, 2).expect("load since 2");
        assert_eq!(page.iter().map(|r| r.seq).collect::<Vec<_>>(), vec![3, 4]);

        // Prune receipts with timestamp_ms < 2500 (drops seq 1, 2) and cap at 2 (drops seq 3).
        let highest_pruned = db.prune_receipts(2500, 2).expect("prune receipts");
        assert_eq!(highest_pruned, 3);
        assert_eq!(
            db.load_all_receipts()
                .expect("remaining receipts")
                .iter()
                .map(|r| r.seq)
                .collect::<Vec<_>>(),
            vec![4, 5]
        );
        assert_eq!(
            db.get_receipt_cursors()
                .expect("cursors")
                .highest_pruned_seq,
            3
        );

        // Transaction rollback leaves state completely untouched on error.
        let rollback_res: Result<(), StateDbError> = db.transaction(|tx| {
            tx.upsert_job(&sample_job(
                "tx-job",
                JOB_KIND_BROWSER_COPY,
                JOB_STATUS_QUEUED,
                1,
            ))?;
            tx.kv_set("should_rollback", "yes")?;
            Err(StateDbError::InvalidValue {
                field: "test",
                detail: "simulated failure".to_string(),
            })
        });
        assert!(rollback_res.is_err());
        assert!(db.get_job("tx-job").expect("get rolled-back job").is_none());
        assert!(db
            .kv_get("should_rollback")
            .expect("get rolled-back kv")
            .is_none());
    }

    #[test]
    fn global_state_db_init_and_concurrent_access() {
        let tmp = TempDbDir::new("global");
        let db = init_global_state_db(tmp.db_path()).expect("init global db");
        let fetched = global_state_db().expect("global db present");
        assert!(Arc::ptr_eq(&db, &fetched));

        // Second call is idempotent and returns the same instance.
        let second = init_global_state_db(tmp.db_path()).expect("idempotent init");
        assert!(Arc::ptr_eq(&db, &second));

        // Verify thread-safe concurrent access on a dedicated WAL DB.
        let tmp_conc = TempDbDir::new("concurrent");
        let shared = Arc::new(StateDb::open_at(tmp_conc.db_path()).expect("open shared db"));
        let mut handles = Vec::new();
        for t in 0..4u32 {
            let db_clone = Arc::clone(&shared);
            handles.push(std::thread::spawn(move || {
                for i in 0..10u32 {
                    let id = format!("t{t}-j{i}");
                    let job = sample_job(
                        &id,
                        JOB_KIND_BROWSER_COPY,
                        JOB_STATUS_QUEUED,
                        i64::from(t * 100 + i),
                    );
                    db_clone.upsert_job(&job).expect("concurrent upsert");
                }
            }));
        }
        for h in handles {
            h.join().expect("thread joined");
        }
        assert_eq!(shared.list_jobs(None, None).expect("list all").len(), 40);
        shared.checkpoint_wal().expect("checkpoint wal");
    }
}
