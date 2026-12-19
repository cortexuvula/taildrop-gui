//! The copy engine (report §7.1 `transfer`, §7.4 v1 column).
//!
//! Shape: the plugin's record-stream architecture, expressed as a walker
//! driving a `CopySink` — the sink consumes items one at a time in
//! depth-first order exactly like the plugin's `sink.write(rec, prog)`
//! (bin/tailfiles:2420-2428), so ordering/stack rules port 1:1.
//!
//!   source walker ──(dir/file/link/skip, DFS)──► CopySink
//!     local:  held dir-fds, O_NOFOLLOW, dev/ino re-check, exact-size reads
//!     remote: SFTP lstat-then-open, exact-size enforcement, size caps
//!   CopySink ── exclusive random-tag staging ──► placement ──► cleanup
//!     local:  LocalSink  (full handle-bound invariant set)
//!     remote: RemoteSink (SFTP tier — ceilings documented below)
//!
//! Progress counts REAL acknowledged bytes, throttled to ~4 Hz (the plugin's
//! 0.25 s cadence). Cancellation is cooperative at chunk boundaries with
//! awaited cleanup on every exit path (M0-proven model).
//!
//! M1 ceilings (documented, from M0 + report §6.4):
//!   - Remote staging: random 64-bit tag, exclusive mkdir, stat-verify what
//!     attrs allow, cleanup removes ONLY our own tag dir. Full handle-bound
//!     remote invariants arrive with the M2 exec agents.
//!   - Remote placement: hardlink@openssh.com no-replace tier where
//!     advertised (collision fails the item into `conflicts`), else
//!     check-then-rename with mandatory conflict consent — a documented
//!     TOCTOU window. Never requires fsync (Tailscale SSH lacks it — M0).
//!   - Local destination: FULL invariant set (dir-fds, O_NOFOLLOW, dev/ino,
//!     renameat2 RENAME_NOREPLACE / renameatx_np RENAME_EXCL, fail closed on
//!     non-atomic filesystems).

pub mod place;
pub mod plan;

#[cfg(unix)]
pub mod local_side;
pub mod remote_side;

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tokio_util::sync::CancellationToken;

use crate::browser::agent::{AgentCap, AgentRecvOptions};
use crate::browser::guards;
use crate::browser::transport::SftpTransport;
use crate::browser::{human_rate, BrowserError, CopyRequest, ErrorKind};
use crate::state_db::{
    now_ms, StagingLeaseRow, StateDb, TransferItemRow, TransferJobRow, ITEM_STATUS_COMMITTED,
    ITEM_STATUS_FAILED, ITEM_STATUS_IN_PROGRESS, ITEM_STATUS_PENDING, ITEM_STATUS_STAGED,
    JOB_KIND_BROWSER_COPY, JOB_STATUS_RUNNING, VERIFIED_END_TO_END, VERIFIED_TRANSPORT_ONLY,
};

/// Chunk size for streaming reads/writes (M0-proven 256 KiB).
pub const CHUNK: usize = 256 * 1024;

/// Per-file checkpointing cadence in bytes (4 MiB) for resumable transfers.
pub const CHECKPOINT_INTERVAL_BYTES: u64 = 4 * 1024 * 1024;

/// Bounded async ring-buffer slot count for remote-to-remote streaming
/// (`16 × 256 KiB = 4 MiB` max in flight).
pub const RING_BUFFER_SLOTS: usize = 16;

/// POSIX / APFS / ext4 / NTFS single-component filename byte limit.
pub const NAME_MAX_BYTES: usize = 255;

/// FAT32 single-file size ceiling (`4 GiB - 1`).
pub const FAT32_MAX_FILE_BYTES: u64 = 4 * 1024 * 1024 * 1024 - 1;

/// Safety margin required on non-tiny destination volumes during pre-flight
/// free-space checks (matches `tailscale::check_local_free_space`).
const FREE_SPACE_SAFETY_MARGIN: u64 = 16 * 1024 * 1024;

/// Default TTL (24 hours) for resumable staging leases persisted in `StateDb`.
pub const STAGING_LEASE_TTL_MS: i64 = 24 * 60 * 60 * 1000;

/// Transaction-ID marker filename stored inside resumable staging folders.
pub const TXID_MARKER_NAME: &str = ".tailfiles-txid";

/// Lowercase SHA-256 hex digest of an empty byte slice (`""`).
pub const EMPTY_SHA256_HEX: &str =
    "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// Encode raw digest bytes as lowercase hexadecimal.
pub fn sha256_hex_bytes(digest: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(digest.len() * 2);
    for &b in digest {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Compute lowercase SHA-256 hex digest of `data`.
#[allow(dead_code)]
pub fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    sha256_hex_bytes(&hasher.finalize())
}

/// Build a deterministic, protocol-valid (`^[0-9A-Za-z._-]{8,128}$`) resumable
/// transaction ID for `(job_id, stage_tag)`.
pub fn resumable_txid(job_id: &str, stage_tag: &str) -> String {
    let safe_job: String = job_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        .take(64)
        .collect();
    if safe_job.is_empty() {
        format!("tx-{stage_tag}")
    } else {
        format!("tx-{safe_job}-{stage_tag}")
    }
}

tokio::task_local! {
    /// Task-local pause flag scoped by `commands.rs` around `run_copy_resumable`.
    /// When set to `true`, cancelling the job's `CancellationToken` preserves
    /// the resumable staging directory (instead of deleting it like an explicit
    /// user Cancel) so a subsequent Resume picks up from the saved checkpoints.
    pub(crate) static PAUSE_PRESERVE_STAGE: Arc<std::sync::atomic::AtomicBool>;
}

pub(crate) fn is_pause_preserving_stage() -> bool {
    PAUSE_PRESERVE_STAGE
        .try_with(|flag| flag.load(std::sync::atomic::Ordering::Acquire))
        .unwrap_or(false)
}

/// Normalize an agent checksum-mismatch error (typed exit code 11) to
/// `ErrorKind::ChecksumMismatch` when the transport returned `ErrorKind::Other`.
fn normalize_agent_checksum_err(mut err: BrowserError) -> BrowserError {
    if crate::browser::agent::is_checksum_mismatch(&err) && err.kind == ErrorKind::Other {
        err.kind = ErrorKind::ChecksumMismatch;
    }
    err
}

/// True when an error is a permanent per-file error eligible for fault
/// isolation (`Denied`, `Notfound`, `Unsupported`) and NOT a cancellation or
/// transient disconnect (`Unreachable`).
pub fn is_isolatable_file_error(err: &BrowserError, cancel: &CancellationToken) -> bool {
    !cancel.is_cancelled()
        && !is_cancelled(err)
        && matches!(
            err.kind,
            ErrorKind::Denied | ErrorKind::Notfound | ErrorKind::Unsupported
        )
}

/// Pure pre-flight limit validator (free space, FAT32 4 GiB single-file limit,
/// and `NAME_MAX` 255-byte component limit), shared by local and remote
/// pre-flight checks and unit-tested directly.
pub fn check_preflight_limits(
    available_bytes: Option<u64>,
    total_fs_bytes: Option<u64>,
    required_bytes: u64,
    max_file_bytes: u64,
    is_fat32: bool,
    max_component_bytes: usize,
    dst_label: &str,
) -> Result<(), BrowserError> {
    if max_component_bytes > NAME_MAX_BYTES {
        return Err(BrowserError::new(
            ErrorKind::Other,
            format!(
                "Filename component ({max_component_bytes} bytes) exceeds filesystem NAME_MAX \
                 limit ({NAME_MAX_BYTES} bytes) for {dst_label}"
            ),
        )
        .with_destination_changed(false));
    }
    if is_fat32 && max_file_bytes > FAT32_MAX_FILE_BYTES {
        return Err(BrowserError::new(
            ErrorKind::Other,
            format!(
                "File size ({max_file_bytes} bytes) exceeds the FAT32 4 GiB single-file limit \
                 for {dst_label}"
            ),
        )
        .with_destination_changed(false));
    }
    if let Some(avail) = available_bytes {
        let apply_margin = total_fs_bytes
            .map(|t| t >= FREE_SPACE_SAFETY_MARGIN.saturating_mul(4))
            .unwrap_or_else(|| avail >= FREE_SPACE_SAFETY_MARGIN.saturating_mul(4));
        let needed = if apply_margin && required_bytes > 0 {
            required_bytes.saturating_add(FREE_SPACE_SAFETY_MARGIN)
        } else {
            required_bytes
        };
        if avail < needed {
            return Err(BrowserError::disk_full(format!(
                "Not enough free space on destination {dst_label}: need {needed} bytes, \
                 only {avail} bytes available"
            ))
            .with_destination_changed(false));
        }
    }
    Ok(())
}

/// Source metadata for one streamed file. `file_begin` carries this because
/// the M2b exec-agent's `F` record needs the exact size UP FRONT (the record
/// header frames the raw bytes that follow). The SFTP/local sinks ignore it —
/// they apply source attrs at `file_end` through their own handles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileMeta {
    /// Exact expected size in bytes (short streams fail the copy).
    pub size: u64,
    /// Mode bits as the walker saw them; masking (files 0o777 — W1: no
    /// setuid/setgid/sticky travel) is applied by the sink that uses it.
    pub mode: u32,
    pub mtime: i64,
}

/// One side of a copy, resolved by the commands layer.
pub enum Side<'a> {
    Local,
    Remote {
        transport: &'a dyn SftpTransport,
        /// Windows destinations require a proven C# helper; sources remain
        /// readable without one, with symlinks/junctions skipped by the
        /// Windows SFTP source planner.
        windows: bool,
    },
}

/// Destination sink interface — the port of the plugin's AgentSink/LocalSink
/// shared surface. Walkers drive it in DFS order; the sink enforces the
/// stack discipline (a child arriving after its parent was closed is a
/// protocol error, not a silent mkdir -p).
#[async_trait]
#[allow(clippy::double_must_use)] // async_trait + Result output (known interaction)
pub trait CopySink: Send {
    /// Create a staging subdirectory (0700; final mode applied at dir_end).
    async fn dir_begin(&mut self, rel: &str, mode: u32, mtime: i64) -> Result<(), BrowserError>;
    /// Close the innermost directory, applying source mode/mtime.
    async fn dir_end(&mut self) -> Result<(), BrowserError>;
    /// Exclusively create a file (0600 while streaming). `meta` carries the
    /// source size/mode/mtime — the exec-agent sink needs the size up front
    /// for its `F` record header; the SFTP/local sinks apply attrs at
    /// `file_end` and ignore it.
    async fn file_begin(&mut self, rel: &str, meta: &FileMeta) -> Result<(), BrowserError>;
    async fn file_chunk(&mut self, data: &[u8]) -> Result<(), BrowserError>;
    /// Close the file, applying source mode/mtime.
    async fn file_end(&mut self, mode: u32, mtime: i64) -> Result<(), BrowserError>;
    /// Create a symlink inside staging. `Ok(false)` = destination can't hold
    /// links (skipped+counted, never a silent drop, never a hard failure).
    async fn symlink(&mut self, rel: &str, target: &str) -> Result<bool, BrowserError>;
    /// Byte-preserving symlink variant for POSIX local sources (Finding #23).
    /// Sinks backed by raw-byte POSIX APIs override this; UTF-8 transports
    /// default to validating UTF-8 and returning `Ok(false)` (skip+count)
    /// rather than silently mangling bytes with `U+FFFD`.
    #[cfg_attr(not(unix), allow(dead_code))]
    async fn symlink_bytes(&mut self, rel: &str, target: &[u8]) -> Result<bool, BrowserError> {
        match std::str::from_utf8(target) {
            Ok(s) => self.symlink(rel, s).await,
            Err(_) => Ok(false),
        }
    }
    /// True once this sink may have modified the destination directory (e.g.,
    /// Windows helper streaming records that commit incrementally, or once
    /// placement started) (Finding #8).
    fn may_have_changed_destination(&self) -> bool {
        false
    }
    /// When a replace commit failed after staging and the staging tree should
    /// be retained for user recovery rather than deleted (Finding #3), returns
    /// the staging path.
    fn retained_stage_for_recovery(&self) -> Option<&str> {
        None
    }
    /// Move staged items into place. Returns (conflicts, errors) exactly as
    /// the plugin's place step: conflicts = existed-without-consent or
    /// kind-mismatch; errors = placement failures (non-atomic FS etc).
    async fn place(
        &mut self,
        top_names: &[String],
        replace: bool,
    ) -> Result<(Vec<String>, Vec<(String, String)>), BrowserError> {
        self.place_selective(top_names, replace, None, &CancellationToken::new())
            .await
    }
    /// Selective-replace + cooperatively cancellable variant of [`place`]
    /// (Finding #2 & Holistic Finding #6): when `replace` is true and
    /// `replace_allow` is `Some(allow)`, only top-level names in `allow` may
    /// overwrite existing items; all other items enforce no-replace semantics.
    /// Checks `cancel` before starting each new mutation or recursive merge.
    async fn place_selective(
        &mut self,
        top_names: &[String],
        replace: bool,
        replace_allow: Option<&[String]>,
        cancel: &CancellationToken,
    ) -> Result<(Vec<String>, Vec<(String, String)>), BrowserError>;
    /// Remove the staging area through the sink's OWN references only
    /// (local: held fds + dev/ino-matched unlink; remote: our own random-tag
    /// dir). Runs on every exit path. Best effort — errors logged.
    async fn remove(&mut self) -> Result<(), BrowserError>;

    /// True when this sink verifies end-to-end SHA-256 digests (`LocalSink`,
    /// Agent v2 `AgentSink` / `WinAgentSink`). Plain SFTP returns `false`.
    fn supports_end_to_end_hash(&self) -> bool {
        false
    }

    /// Canonical integrity verification tier string for `CopyOutcome::verified`.
    fn verification_tier(&self) -> &'static str {
        if self.supports_end_to_end_hash() {
            VERIFIED_END_TO_END
        } else {
            VERIFIED_TRANSPORT_ONLY
        }
    }

    /// True when this sink was opened with resumable staging and supports
    /// verified byte-offset resume (`file_resume_begin`).
    fn supports_resume(&self) -> bool {
        false
    }

    /// True when this sink reopened a verified pre-existing resumable stage
    /// (containing matching `.tailfiles-txid`), so per-file checkpoints may be
    /// resumed from disk.
    fn reopened_existing_stage(&self) -> bool {
        false
    }

    /// Resume a staged regular file at byte `offset` after verifying that the
    /// staged `[0..offset)` prefix matches `prefix_sha256`. Defaults to
    /// `file_begin` for `offset == 0` and `Unsupported` otherwise.
    async fn file_resume_begin(
        &mut self,
        rel: &str,
        meta: &FileMeta,
        offset: u64,
        _prefix_sha256: &str,
    ) -> Result<(), BrowserError> {
        if offset == 0 {
            self.file_begin(rel, meta).await
        } else {
            Err(BrowserError::unsupported(
                "destination sink does not support byte-offset resume",
            ))
        }
    }

    /// Verify the just-finished file's end-to-end SHA-256 hex digest.
    async fn file_verify_sha256(&mut self, _sha256_hex: &str) -> Result<(), BrowserError> {
        Ok(())
    }

    /// Finalize the open file and verify its end-to-end SHA-256 digest when
    /// supported (`LocalSink` checks before `fsync`+close; Agent v2 sends
    /// `H <sha256>\0` after `file_end` and drains `O`/`N` when acks enabled).
    async fn file_end_verified(
        &mut self,
        mode: u32,
        mtime: i64,
        expected_sha256: Option<&str>,
    ) -> Result<(), BrowserError> {
        self.file_end(mode, mtime).await?;
        if let Some(hex) = expected_sha256 {
            if self.supports_end_to_end_hash() {
                self.file_verify_sha256(hex).await?;
            }
        }
        Ok(())
    }

    /// Flush/close handles on a transient disconnect WITHOUT deleting the
    /// resumable staging directory.
    async fn disconnect_preserve_stage(&mut self) -> Result<(), BrowserError> {
        Ok(())
    }

    /// Explicitly cancel a transfer, ensuring even a resumable staging
    /// directory is deleted cleanly.
    async fn cancel_explicit(&mut self) -> Result<(), BrowserError> {
        self.remove().await
    }
}

/// Preserve per-item placement failures when a later error or cancellation
/// interrupts the batch, including exact paths needed for recovery.
pub(crate) fn with_placement_errors(
    mut err: BrowserError,
    errors: &[(String, String)],
) -> BrowserError {
    if !errors.is_empty() {
        let detail = errors
            .iter()
            .map(|(path, why)| format!("{path}: {why}"))
            .collect::<Vec<_>>()
            .join("; ");
        err.message = format!("{} (placement errors: {detail})", err.message);
    }
    err
}

/// Resumable transfer & fault-isolation configuration for [`run_copy_resumable`].
#[derive(Debug, Clone, Default)]
pub struct CopyResumeConfig {
    /// Durable job ID used as the foreign key for `StateDb` item checkpoints
    /// and staging leases.
    pub job_id: String,
    /// Optional 16-hex staging tag to reuse across retries. When `None`, a
    /// fresh random tag is generated.
    pub stage_tag: Option<String>,
    /// Optional SQLite WAL database for per-file checkpoints and staging leases.
    pub state_db: Option<Arc<StateDb>>,
    /// When `true`, permanent per-file errors (`Denied`, `Notfound`,
    /// `Unsupported`) are isolated into [`CopyOutcome::failed_items`] so the
    /// rest of the batch finishes cleanly. Transient disconnects (`Unreachable`)
    /// and explicit cancellation always abort immediately.
    pub isolate_file_errors: bool,
}

/// Alias for [`CopyResumeConfig`] exposed for callers importing `CopyOptions`.
#[allow(dead_code)]
pub type CopyOptions = CopyResumeConfig;

/// One permanent per-file failure isolated during a batch copy when
/// `CopyResumeConfig::isolate_file_errors` is enabled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FailedTransferItem {
    pub rel_path: String,
    pub error: String,
    pub kind: ErrorKind,
}

/// Outcome of a copy attempt (before failure aggregation).
#[derive(Debug, Clone, Default)]
pub struct CopyOutcome {
    pub skipped: u32,
    /// Real bytes streamed (outcome surface for job snapshots).
    pub bytes: u64,
    /// End-to-end integrity tier (`Some("end_to_end")` for `LocalSink`,
    /// Agent v2, and SFTP servers with `check-file` SHA-256;
    /// `Some("transport_only")` for plain SFTP).
    pub verified: Option<String>,
    /// Bytes skipped/reused from verified resumable stage prefixes.
    pub resumed_bytes: u64,
    /// Permanent per-file failures isolated when `isolate_file_errors` is true.
    pub failed_items: Vec<FailedTransferItem>,
}

/// Internal execution context threaded through walkers for checkpointing,
/// byte-offset resume, fault isolation, and remote-to-remote ring buffering.
#[derive(Default)]
pub(crate) struct TransferContext {
    pub job_id: String,
    pub state_db: Option<Arc<StateDb>>,
    pub reopened_stage: bool,
    pub isolate_file_errors: bool,
    pub use_ring_buffer: bool,
    pub resumed_bytes: u64,
    pub failed_items: Vec<FailedTransferItem>,
    pub staged_files: Vec<String>,
}

impl TransferContext {
    /// Look up a valid resumable byte offset + expected prefix SHA-256 for
    /// `rel` when reopening an existing stage and source `(size, mtime)` still
    /// match the saved checkpoint.
    pub fn load_resume_checkpoint(
        &self,
        rel: &str,
        size: u64,
        mtime: i64,
    ) -> Option<(u64, String)> {
        if !self.reopened_stage || self.job_id.is_empty() {
            return None;
        }
        let db = self.state_db.as_ref()?;
        let row = db.get_item(&self.job_id, rel).ok()??;
        if row.size != size || row.mtime != mtime {
            return None;
        }
        if row.status == ITEM_STATUS_STAGED && row.bytes_committed == size {
            let sha = row.final_sha256.as_ref().or(row.prefix_hash.as_ref())?;
            if size > 0 {
                return Some((size, sha.clone()));
            }
        }
        if row.status == ITEM_STATUS_IN_PROGRESS
            && row.bytes_committed > 0
            && row.bytes_committed <= size
        {
            let sha = row.prefix_hash?;
            return Some((row.bytes_committed, sha));
        }
        None
    }

    /// Persist a periodic (`4 MiB`) in-progress file checkpoint in `StateDb`.
    pub fn checkpoint_progress(
        &self,
        rel: &str,
        size: u64,
        mtime: i64,
        bytes_committed: u64,
        prefix_hash: &str,
    ) {
        if self.job_id.is_empty() {
            return;
        }
        let Some(db) = self.state_db.as_ref() else {
            return;
        };
        let row = TransferItemRow {
            job_id: self.job_id.clone(),
            rel_path: rel.to_string(),
            item_kind: "file".to_string(),
            size,
            mtime,
            bytes_committed,
            prefix_hash: Some(prefix_hash.to_string()),
            final_sha256: None,
            status: ITEM_STATUS_IN_PROGRESS.to_string(),
            error: None,
            error_kind: None,
            updated_at_ms: now_ms(),
        };
        if let Err(e) = db.upsert_item_checkpoint(&row) {
            log::warn!("browser copy: failed to persist item progress checkpoint for {rel}: {e}");
        }
    }

    /// Persist a completed & SHA-256-verified staged file checkpoint in `StateDb`.
    pub fn checkpoint_staged(&mut self, rel: &str, size: u64, mtime: i64, final_sha256: &str) {
        self.staged_files.push(rel.to_string());
        if self.job_id.is_empty() {
            return;
        }
        let Some(db) = self.state_db.as_ref() else {
            return;
        };
        let row = TransferItemRow {
            job_id: self.job_id.clone(),
            rel_path: rel.to_string(),
            item_kind: "file".to_string(),
            size,
            mtime,
            bytes_committed: size,
            prefix_hash: Some(final_sha256.to_string()),
            final_sha256: Some(final_sha256.to_string()),
            status: ITEM_STATUS_STAGED.to_string(),
            error: None,
            error_kind: None,
            updated_at_ms: now_ms(),
        };
        if let Err(e) = db.upsert_item_checkpoint(&row) {
            log::warn!("browser copy: failed to persist staged checkpoint for {rel}: {e}");
        }
    }

    /// Reset a stale/mismatched checkpoint so the next attempt starts clean.
    pub fn clear_item_checkpoint(&self, rel: &str, size: u64, mtime: i64) {
        if self.job_id.is_empty() {
            return;
        }
        let Some(db) = self.state_db.as_ref() else {
            return;
        };
        let row = TransferItemRow {
            job_id: self.job_id.clone(),
            rel_path: rel.to_string(),
            item_kind: "file".to_string(),
            size,
            mtime,
            bytes_committed: 0,
            prefix_hash: None,
            final_sha256: None,
            status: ITEM_STATUS_PENDING.to_string(),
            error: None,
            error_kind: None,
            updated_at_ms: now_ms(),
        };
        let _ = db.upsert_item_checkpoint(&row);
    }

    /// Record a permanent per-file failure isolated during streaming/planning.
    pub fn record_isolated_failure(
        &mut self,
        rel: &str,
        item_kind: &str,
        size: u64,
        mtime: i64,
        err: &BrowserError,
    ) {
        self.failed_items.push(FailedTransferItem {
            rel_path: rel.to_string(),
            error: err.message.clone(),
            kind: err.kind,
        });
        if self.job_id.is_empty() {
            return;
        }
        let Some(db) = self.state_db.as_ref() else {
            return;
        };
        let row = TransferItemRow {
            job_id: self.job_id.clone(),
            rel_path: rel.to_string(),
            item_kind: item_kind.to_string(),
            size,
            mtime,
            bytes_committed: 0,
            prefix_hash: None,
            final_sha256: None,
            status: ITEM_STATUS_FAILED.to_string(),
            error: Some(err.message.clone()),
            error_kind: Some(err.kind.as_str().to_string()),
            updated_at_ms: now_ms(),
        };
        let _ = db.upsert_item_checkpoint(&row);
    }

    /// Mark staged items as `committed` in `StateDb` after atomic placement.
    pub fn mark_staged_items_committed(&self) {
        if self.job_id.is_empty() {
            return;
        }
        let Some(db) = self.state_db.as_ref() else {
            return;
        };
        let now = now_ms();
        for rel in &self.staged_files {
            if let Ok(Some(mut row)) = db.get_item(&self.job_id, rel) {
                row.status = ITEM_STATUS_COMMITTED.to_string();
                row.updated_at_ms = now;
                let _ = db.upsert_item_checkpoint(&row);
            }
        }
    }
}

/// Thin adapter wiring `AgentSink`'s Wave 1 Agent Protocol v2 methods
/// (`file_resume_begin`, `file_verify_sha256`, `disconnect_preserve_stage`,
/// `cancel_explicit`) through the `CopySink` trait without modifying `agent.rs`.
struct AgentSinkV2 {
    inner: crate::browser::agent::AgentSink,
    resumable: bool,
    reopened: bool,
}

#[async_trait]
impl CopySink for AgentSinkV2 {
    async fn dir_begin(&mut self, rel: &str, mode: u32, mtime: i64) -> Result<(), BrowserError> {
        self.inner.dir_begin(rel, mode, mtime).await
    }
    async fn dir_end(&mut self) -> Result<(), BrowserError> {
        self.inner.dir_end().await
    }
    async fn file_begin(&mut self, rel: &str, meta: &FileMeta) -> Result<(), BrowserError> {
        self.inner.file_begin(rel, meta).await
    }
    async fn file_chunk(&mut self, data: &[u8]) -> Result<(), BrowserError> {
        self.inner.file_chunk(data).await
    }
    async fn file_end(&mut self, mode: u32, mtime: i64) -> Result<(), BrowserError> {
        self.inner.file_end(mode, mtime).await
    }
    async fn symlink(&mut self, rel: &str, target: &str) -> Result<bool, BrowserError> {
        self.inner.symlink(rel, target).await
    }
    async fn symlink_bytes(&mut self, rel: &str, target: &[u8]) -> Result<bool, BrowserError> {
        self.inner.symlink_bytes(rel, target).await
    }
    fn may_have_changed_destination(&self) -> bool {
        self.inner.may_have_changed_destination()
    }
    fn retained_stage_for_recovery(&self) -> Option<&str> {
        self.inner.retained_stage_for_recovery()
    }
    async fn place_selective(
        &mut self,
        top_names: &[String],
        replace: bool,
        replace_allow: Option<&[String]>,
        cancel: &CancellationToken,
    ) -> Result<(Vec<String>, Vec<(String, String)>), BrowserError> {
        self.inner
            .place_selective(top_names, replace, replace_allow, cancel)
            .await
            .map_err(normalize_agent_checksum_err)
    }
    async fn remove(&mut self) -> Result<(), BrowserError> {
        self.inner.remove().await
    }
    fn supports_end_to_end_hash(&self) -> bool {
        true
    }
    fn supports_resume(&self) -> bool {
        self.resumable
    }
    fn reopened_existing_stage(&self) -> bool {
        self.reopened
    }
    async fn file_resume_begin(
        &mut self,
        rel: &str,
        meta: &FileMeta,
        offset: u64,
        prefix_sha256: &str,
    ) -> Result<(), BrowserError> {
        self.inner
            .file_resume_begin(rel, meta, offset, prefix_sha256)
            .await
    }
    async fn file_verify_sha256(&mut self, sha256_hex: &str) -> Result<(), BrowserError> {
        self.inner
            .file_verify_sha256(sha256_hex)
            .await
            .map_err(normalize_agent_checksum_err)
    }
    async fn disconnect_preserve_stage(&mut self) -> Result<(), BrowserError> {
        self.inner.disconnect_preserve_stage().await
    }
    async fn cancel_explicit(&mut self) -> Result<(), BrowserError> {
        self.inner.cancel_explicit().await
    }
}

/// Thin adapter wiring `WinAgentSink`'s Wave 1 Agent Protocol v2 methods
/// through `CopySink` without modifying `win_agent.rs`.
struct WinAgentSinkV2 {
    inner: crate::browser::win_agent::WinAgentSink,
    resumable: bool,
    reopened: bool,
}

#[async_trait]
impl CopySink for WinAgentSinkV2 {
    async fn dir_begin(&mut self, rel: &str, mode: u32, mtime: i64) -> Result<(), BrowserError> {
        self.inner.dir_begin(rel, mode, mtime).await
    }
    async fn dir_end(&mut self) -> Result<(), BrowserError> {
        self.inner.dir_end().await
    }
    async fn file_begin(&mut self, rel: &str, meta: &FileMeta) -> Result<(), BrowserError> {
        self.inner.file_begin(rel, meta).await
    }
    async fn file_chunk(&mut self, data: &[u8]) -> Result<(), BrowserError> {
        self.inner.file_chunk(data).await
    }
    async fn file_end(&mut self, mode: u32, mtime: i64) -> Result<(), BrowserError> {
        self.inner.file_end(mode, mtime).await
    }
    async fn symlink(&mut self, rel: &str, target: &str) -> Result<bool, BrowserError> {
        self.inner.symlink(rel, target).await
    }
    async fn symlink_bytes(&mut self, rel: &str, target: &[u8]) -> Result<bool, BrowserError> {
        self.inner.symlink_bytes(rel, target).await
    }
    fn may_have_changed_destination(&self) -> bool {
        self.inner.may_have_changed_destination()
    }
    fn retained_stage_for_recovery(&self) -> Option<&str> {
        self.inner.retained_stage_for_recovery()
    }
    async fn place_selective(
        &mut self,
        top_names: &[String],
        replace: bool,
        replace_allow: Option<&[String]>,
        cancel: &CancellationToken,
    ) -> Result<(Vec<String>, Vec<(String, String)>), BrowserError> {
        self.inner
            .place_selective(top_names, replace, replace_allow, cancel)
            .await
            .map_err(normalize_agent_checksum_err)
    }
    async fn remove(&mut self) -> Result<(), BrowserError> {
        self.inner.remove().await
    }
    fn supports_end_to_end_hash(&self) -> bool {
        true
    }
    fn supports_resume(&self) -> bool {
        self.resumable
    }
    fn reopened_existing_stage(&self) -> bool {
        self.reopened
    }
    async fn file_resume_begin(
        &mut self,
        rel: &str,
        meta: &FileMeta,
        offset: u64,
        prefix_sha256: &str,
    ) -> Result<(), BrowserError> {
        self.inner
            .file_resume_begin(rel, meta, offset, prefix_sha256)
            .await
    }
    async fn file_verify_sha256(&mut self, sha256_hex: &str) -> Result<(), BrowserError> {
        self.inner
            .file_verify_sha256(sha256_hex)
            .await
            .map_err(normalize_agent_checksum_err)
    }
    async fn disconnect_preserve_stage(&mut self) -> Result<(), BrowserError> {
        self.inner.disconnect_preserve_stage().await
    }
    async fn cancel_explicit(&mut self) -> Result<(), BrowserError> {
        self.inner.cancel_explicit().await
    }
}

/// Shared cumulative batch context across two-pass mixed selective-replace
/// batches (Audit Bug #20) so progress percentage and transfer rate stay
/// monotonic instead of resetting at pass 2.
#[derive(Clone, Copy)]
struct BatchProgress {
    offset: u64,
    total: u64,
    start: Instant,
}

/// Throttled progress (4 Hz), mirroring the plugin's Progress class:
/// pct capped at 99 until done, average rate, current file name.
pub struct ProgressReporter {
    total: u64,
    offset: u64,
    done: u64,
    start: Instant,
    last_emit: Instant,
    file: String,
    emit: Arc<dyn Fn(u8, String, String) + Send + Sync>,
}

impl ProgressReporter {
    #[cfg(test)]
    pub fn new(total: u64, emit: Arc<dyn Fn(u8, String, String) + Send + Sync>) -> Self {
        Self::new_with_batch(total, emit, None)
    }

    fn new_with_batch(
        pass_total: u64,
        emit: Arc<dyn Fn(u8, String, String) + Send + Sync>,
        batch: Option<BatchProgress>,
    ) -> Self {
        let now = Instant::now();
        let (total, offset, start) = match batch {
            Some(b) => (
                b.total.max(b.offset.saturating_add(pass_total)),
                b.offset,
                b.start,
            ),
            None => (pass_total, 0, now),
        };
        Self {
            total,
            offset,
            done: offset,
            start,
            last_emit: now,
            file: String::new(),
            emit,
        }
    }

    pub fn add(&mut self, n: u64, file: &str) {
        self.done += n;
        if !file.is_empty() {
            self.file = file.to_string();
        }
        if self.last_emit.elapsed().as_secs_f64() > 0.25 {
            self.flush();
        }
    }

    pub fn flush(&mut self) {
        self.last_emit = Instant::now();
        let elapsed = self
            .last_emit
            .duration_since(self.start)
            .as_secs_f64()
            .max(0.001);
        let pct = if self.total > 0 {
            (100u64
                .saturating_mul(self.done)
                .checked_div(self.total)
                .unwrap_or(0))
            .min(99) as u8
        } else {
            0
        };
        let rate = human_rate(self.done as f64 / elapsed);
        (self.emit)(pct, self.file.clone(), rate);
    }

    pub fn done_bytes(&self) -> u64 {
        self.done.saturating_sub(self.offset)
    }
}

/// Pre-flight validation shared by every copy: guards, account pinning,
/// Windows-write refusal, control chars, unique single-parent selection,
/// copy-into-itself.
#[cfg(test)]
pub fn preflight(req: &CopyRequest, dst_windows: bool) -> Result<(), BrowserError> {
    preflight_with_cap(req, dst_windows, false)
}

pub fn preflight_with_cap(
    req: &CopyRequest,
    dst_windows: bool,
    win_agent: bool,
) -> Result<(), BrowserError> {
    if req.names.is_empty() {
        return Err(BrowserError::new(
            ErrorKind::Other,
            "Nothing selected to copy",
        ));
    }
    // Same-host two-account refusal (bin/tailfiles:2824-2829): one connection
    // can't be two accounts; a saved-user change mid-run must not split them.
    if req.src_target == req.dst_target
        && req.src_target != crate::browser::LOCAL_TARGET
        && req.src_user != req.dst_user
    {
        return Err(BrowserError::new(
            ErrorKind::Account,
            format!(
                "{} is shown as two different accounts ({} and {}) — a copy needs one account \
                 for both sides",
                req.src_target,
                req.src_user.clone().unwrap_or_default(),
                req.dst_user.clone().unwrap_or_default()
            ),
        ));
    }
    // M2a: remote→remote streams THROUGH the app (two independent sessions,
    // no local disk) — the M1 B5 refusal is lifted. Same-host two-account
    // stays refused above (M1 invariant), Windows destinations below (M3
    // gate), and the copy-into-itself rules apply per target.
    // Remote sides need a pinned account before copying (pane loadedUser).
    for (target, user) in [
        (&req.src_target, &req.src_user),
        (&req.dst_target, &req.dst_user),
    ] {
        if target != crate::browser::LOCAL_TARGET && user.as_deref().unwrap_or("").is_empty() {
            return Err(BrowserError::new(
                ErrorKind::Account,
                format!("Can't tell which account to use on {target}"),
            ));
        }
    }
    if dst_windows {
        if !win_agent {
            return Err(crate::browser::win_agent::unavailable());
        }
        crate::browser::win_agent::validate_absolute(&req.dst_dir)?;
        for name in &req.names {
            if let Some(why) = crate::browser::winnames::windows_name_problem(name) {
                return Err(BrowserError::new(ErrorKind::Denied, why));
            }
        }
    }
    if let Some(allow) = &req.replace_names {
        if !req.replace {
            return Err(BrowserError::new(
                ErrorKind::Other,
                "Replace allowlist requires replace confirmation",
            )
            .with_destination_changed(false));
        }
        if allow.is_empty() {
            return Err(
                BrowserError::new(ErrorKind::Other, "Replace allowlist cannot be empty")
                    .with_destination_changed(false),
            );
        }
        for n in allow {
            if let Some(why) = guards::new_name_problem(n) {
                return Err(
                    BrowserError::new(ErrorKind::Other, why).with_destination_changed(false)
                );
            }
            let in_batch = if dst_windows {
                req.names.iter().any(|item| item.eq_ignore_ascii_case(n))
            } else {
                req.names.iter().any(|item| item == n)
            };
            if !in_batch {
                return Err(BrowserError::new(
                    ErrorKind::Other,
                    format!("Replace allowlist entry {n:?} is not part of this copy"),
                )
                .with_destination_changed(false));
            }
        }
    }
    if let Some(reason) = guards::copy_precondition_problem(
        &req.src_target,
        &req.dst_target,
        &req.src_dir,
        &req.dst_dir,
        &req.names,
        dst_windows,
    ) {
        return Err(BrowserError::new(ErrorKind::Other, reason).with_destination_changed(false));
    }
    Ok(())
}

/// Destination existence pre-check — "ask the filesystem itself" so
/// case-insensitive volumes count case-variant clashes (bin/tailfiles:
/// 2391-2398). Only the early answer; placement enforces it atomically.
/// Skipped entirely when replace consent was given.
/// Finding #19: cancellation-aware existence pre-check; checks `cancel` before
/// each entry and selects cancellation against remote read-only I/O.
pub async fn existing_names_cancellable(
    dst: &Side<'_>,
    dst_dir: &str,
    names: &[String],
    cancel: &CancellationToken,
) -> Result<Vec<String>, BrowserError> {
    if cancel.is_cancelled() {
        return Err(cancelled_err().with_destination_changed(false));
    }
    if let Side::Remote {
        transport,
        windows: true,
    } = dst
    {
        return tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(cancelled_err().with_destination_changed(false)),
            res = crate::browser::win_agent::exists(*transport, dst_dir, names) => res,
        };
    }
    let mut clash = Vec::new();
    for n in names {
        if cancel.is_cancelled() {
            return Err(cancelled_err().with_destination_changed(false));
        }
        let exists = match dst {
            Side::Local => {
                #[cfg(unix)]
                {
                    let p = std::path::Path::new(dst_dir).join(n);
                    tokio::fs::symlink_metadata(p).await.is_ok()
                }
                #[cfg(not(unix))]
                {
                    let _ = (dst_dir, n);
                    return Err(local_unsupported());
                }
            }
            Side::Remote { transport, .. } => {
                let target = join_remote(dst_dir, n);
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        return Err(cancelled_err().with_destination_changed(false));
                    }
                    res = transport.lstat(&target) => res?.is_some(),
                }
            }
        };
        if exists {
            clash.push(n.clone());
        }
    }
    Ok(clash)
}

/// POSIX-style remote path join (SFTP always uses `/` on the wire).
pub fn join_remote(dir: &str, name: &str) -> String {
    if dir.is_empty() || dir == "/" {
        format!("/{name}")
    } else {
        format!("{}/{}", dir.trim_end_matches('/'), name)
    }
}

#[cfg(not(unix))]
pub fn local_unsupported() -> BrowserError {
    BrowserError::unsupported(
        "Local filesystem operations are not available on this platform in M1 \
         (the handle-bound local sink is Unix-only; fail closed, never weaker)",
    )
}

/// 16 hex chars from a CSPRNG — 64 bits of staging-tag randomness
/// (invariant §4.3; the plugin uses os.urandom(8)).
pub fn new_stage_tag() -> String {
    use rand::Rng as _;
    let n: u64 = rand::rng().random();
    format!("{n:016x}")
}

pub fn stage_dir_name(tag: &str) -> String {
    format!("{}{tag}", crate::browser::STAGE_PREFIX)
}

fn uses_exec_agent_sink(dst: &Side<'_>) -> bool {
    match dst {
        Side::Remote { transport, windows } => {
            *windows || transport.agent_cap() == crate::browser::agent::AgentCap::PerlExec
        }
        Side::Local => false,
    }
}

/// The full copy pipeline. Cleanup of the destination staging runs on EVERY
/// exit path (done/failed/cancelled) before this returns — cooperative
/// cancel with awaited cleanup, the M0-proven ordering. Failure aggregation
/// matches run_copy (bin/tailfiles:2430-2441).
///
/// Finding #2 (selective replace allowlist): when `req.replace` is true and
/// `req.replace_names` is `Some`, `LocalSink`/`RemoteSink` enforce the
/// allowlist per top-level item, while exec-agent sinks (`AgentSink` /
/// `WinAgentSink`, whose vendored binaries take one session-wide mode) split
/// mixed batches into Pass 1 (confirmed `replace_names` with `replace=true`)
/// followed by Pass 2 (remaining items with `replace=false`), retaining
/// `destination_changed = true` if Pass 1 placed files before Pass 2 fails.
pub async fn run_copy(
    req: &CopyRequest,
    src: &Side<'_>,
    dst: &Side<'_>,
    cancel: CancellationToken,
    emit: Arc<dyn Fn(u8, String, String) + Send + Sync>,
) -> Result<CopyOutcome, BrowserError> {
    run_copy_resumable(req, src, dst, cancel, emit, None).await
}

/// Resumable, end-to-end verified, fault-isolated copy pipeline.
///
/// When `resume` is `Some(cfg)`:
/// - Reuses `cfg.stage_tag` (or generates a persistent tag) with `.tailfiles-txid`
///   verification and `StateDb::upsert_staging_lease` tracking.
/// - Preserves the staging directory on transient `ErrorKind::Unreachable`
///   disconnects (calling `disconnect_preserve_stage`, NEVER `remove()`), and
///   deletes staging ONLY on explicit cancellation (`cancel.is_cancelled()`) or
///   completion (or non-transient errors).
/// - Checkpoints per-file progress every 4 MiB + on file completion in `StateDb`
///   so retries resume from verified byte offsets without re-transferring data.
/// - Isolates permanent per-file errors (`Denied`, `Notfound`, `Unsupported`)
///   into `CopyOutcome::failed_items` when `cfg.isolate_file_errors` is true.
pub async fn run_copy_resumable(
    req: &CopyRequest,
    src: &Side<'_>,
    dst: &Side<'_>,
    cancel: CancellationToken,
    emit: Arc<dyn Fn(u8, String, String) + Send + Sync>,
    resume: Option<CopyResumeConfig>,
) -> Result<CopyOutcome, BrowserError> {
    let dst_windows = matches!(dst, Side::Remote { windows: true, .. });
    if uses_exec_agent_sink(dst) && req.replace && req.replace_names.is_some() {
        let allowed: Vec<String> = req
            .names
            .iter()
            .filter(|n| req.replace_allowed_for(n, dst_windows))
            .cloned()
            .collect();
        let kept: Vec<String> = req
            .names
            .iter()
            .filter(|n| !req.replace_allowed_for(n, dst_windows))
            .cloned()
            .collect();
        if !allowed.is_empty() && !kept.is_empty() {
            // Audit Bug #20: pre-compute combined batch totals and share start
            // time + cumulative offset across pass 1 and pass 2 so reported
            // progress is monotonic instead of resetting at pass 2.
            let combined_total = precompute_batch_total(req, src, &cancel).await?;
            let batch_start = Instant::now();
            let pass1_req = CopyRequest {
                names: allowed,
                replace: true,
                replace_names: None,
                ..req.clone()
            };
            let pass1 = run_copy_single(
                &pass1_req,
                src,
                dst,
                cancel.clone(),
                Arc::clone(&emit),
                Some(BatchProgress {
                    offset: 0,
                    total: combined_total,
                    start: batch_start,
                }),
                resume.clone(),
            )
            .await?;
            if cancel.is_cancelled() {
                return Err(cancelled_err().with_destination_changed(true));
            }
            let pass2_req = CopyRequest {
                names: kept,
                replace: false,
                replace_names: None,
                ..req.clone()
            };
            let pass2_resume = resume.map(|mut c| {
                c.stage_tag = None;
                c
            });
            match run_copy_single(
                &pass2_req,
                src,
                dst,
                cancel,
                emit,
                Some(BatchProgress {
                    offset: pass1.bytes,
                    total: combined_total,
                    start: batch_start,
                }),
                pass2_resume,
            )
            .await
            {
                Ok(pass2) => {
                    let mut failed_items = pass1.failed_items;
                    failed_items.extend(pass2.failed_items);
                    let verified = match (pass1.verified.as_deref(), pass2.verified.as_deref()) {
                        (Some(VERIFIED_END_TO_END), Some(VERIFIED_END_TO_END)) => {
                            Some(VERIFIED_END_TO_END.to_string())
                        }
                        (Some(v), _) | (_, Some(v)) => Some(v.to_string()),
                        (None, None) => None,
                    };
                    return Ok(CopyOutcome {
                        skipped: pass1.skipped + pass2.skipped,
                        bytes: pass1.bytes + pass2.bytes,
                        verified,
                        resumed_bytes: pass1.resumed_bytes + pass2.resumed_bytes,
                        failed_items,
                    });
                }
                Err(mut err) => {
                    err = err.with_destination_changed(true);
                    if err.kind == ErrorKind::Exists {
                        if let Some(names) = &err.names {
                            err.message = guards::exists_message(names, &req.dst_dir, true);
                        }
                    }
                    return Err(err);
                }
            }
        } else if allowed.is_empty() {
            let keep_only = CopyRequest {
                replace: false,
                replace_names: None,
                ..req.clone()
            };
            return run_copy_single(&keep_only, src, dst, cancel, emit, None, resume).await;
        } else {
            let replace_only = CopyRequest {
                replace: true,
                replace_names: None,
                ..req.clone()
            };
            return run_copy_single(&replace_only, src, dst, cancel, emit, None, resume).await;
        }
    }
    run_copy_single(req, src, dst, cancel, emit, None, resume).await
}

/// Pre-compute the combined source byte total for a two-pass mixed selective-
/// replace batch (Audit Bug #20).
async fn precompute_batch_total(
    req: &CopyRequest,
    src: &Side<'_>,
    cancel: &CancellationToken,
) -> Result<u64, BrowserError> {
    match src {
        Side::Local => {
            #[cfg(unix)]
            {
                let src_dir = req.src_dir.clone();
                let names = req.names.clone();
                let cancel_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let flag_worker = Arc::clone(&cancel_flag);
                let mut handle = tokio::task::spawn_blocking(move || {
                    local_side::total_size_cancellable(&src_dir, &names, &flag_worker, &[])
                });
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        cancel_flag.store(true, std::sync::atomic::Ordering::Release);
                        let _ = tokio::time::timeout(
                            std::time::Duration::from_secs(2),
                            &mut handle,
                        )
                        .await;
                        Err(cancelled_err().with_destination_changed(false))
                    }
                    res = &mut handle => {
                        res.map_err(|e| BrowserError::other(format!("local inventory failed: {e}")))?
                    }
                }
            }
            #[cfg(not(unix))]
            Err(local_unsupported())
        }
        Side::Remote { transport, windows } => {
            let plan = remote_side::build_plan_cancellable(
                *transport,
                &req.src_dir,
                &req.names,
                *windows,
                cancel,
                None,
            )
            .await?;
            Ok(plan.total)
        }
    }
}

/// Relative trailing path suffixes of `path` (e.g. `/a/b/c` -> `["", "c", "b/c", "a/b/c"]`)
/// used by the remote distinct-realpath alias probe (Finding #30).
fn remote_path_suffixes(path: &str) -> Vec<String> {
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let mut out = Vec::with_capacity(segs.len() + 1);
    out.push(String::new());
    for i in (0..segs.len()).rev() {
        out.push(segs[i..].join("/"));
    }
    out
}

/// Finding #30 (same-host remote alias check + planning):
/// 1. Resolves `src_dir` and `dst_dir` via `realpath` and checks string containment.
/// 2. On POSIX same-host remote copies, creates ONE exclusive random probe
///    directory `.tailfiles-selfcheck-<16hex>` inside `dst_dir` (failing closed
///    if creation fails), checks `lstat(join(src_item, suffix, probe))` across
///    every suffix of `dst_dir` (catching distinct-realpath aliases like macOS
///    APFS firmlinks `/Users` vs `/System/Volumes/Data/Users` and whole-tree
///    bind mounts), and passes `probe_name` to `build_plan_cancellable` (catching
///    mid-tree bind mounts).
/// 3. Unconditionally removes the probe dir on EVERY exit path before returning.
#[allow(clippy::too_many_arguments)]
async fn plan_same_host_remote_checked(
    req: &CopyRequest,
    src_t: &dyn SftpTransport,
    src_windows: bool,
    dst_t: &dyn SftpTransport,
    dst_windows: bool,
    cancel: &CancellationToken,
    isolate_file_errors: bool,
    plan_failed: &mut Vec<FailedTransferItem>,
) -> Result<plan::CopyPlan, BrowserError> {
    let src_real = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(cancelled_err().with_destination_changed(false)),
        res = src_t.realpath(&req.src_dir) => res?,
    };
    let dst_real = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(cancelled_err().with_destination_changed(false)),
        res = dst_t.realpath(&req.dst_dir) => res?,
    };
    if let Some(reason) = guards::copy_precondition_problem(
        &req.src_target,
        &req.dst_target,
        &src_real,
        &dst_real,
        &req.names,
        dst_windows,
    ) {
        return Err(BrowserError::new(ErrorKind::Other, reason).with_destination_changed(false));
    }

    if dst_windows {
        return remote_side::build_plan_with_isolation(
            src_t,
            &req.src_dir,
            &req.names,
            src_windows,
            cancel,
            None,
            isolate_file_errors,
            plan_failed,
        )
        .await;
    }

    let probe_name = format!(".tailfiles-selfcheck-{}", new_stage_tag());
    let probe_path = join_remote(&req.dst_dir, &probe_name);
    if cancel.is_cancelled() {
        return Err(cancelled_err().with_destination_changed(false));
    }
    // Settle the mutating request before checking cancellation so a successful
    // remote mkdir cannot be abandoned before its cleanup owner is installed.
    dst_t.mkdir(&probe_path, 0o700).await.map_err(|e| {
        BrowserError::new(
            e.kind,
            format!("cannot verify destination folder identity: {e}"),
        )
        .with_destination_changed(false)
    })?;

    let plan_res: Result<plan::CopyPlan, BrowserError> = async {
        let probe = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(cancelled_err().with_destination_changed(false)),
            res = dst_t.lstat(&probe_path) => res?,
        };
        if !probe.is_some_and(|node| node.is_dir && !node.is_symlink) {
            return Err(BrowserError::other("cannot verify destination identity probe")
                .with_destination_changed(false));
        }
        // Direct same-directory alias check (e.g. /Users/a -> /System/Volumes/Data/Users/a).
        let same_dir_probe = join_remote(&src_real, &probe_name);
        let same_dir_hit = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(cancelled_err().with_destination_changed(false)),
            res = src_t.lstat(&same_dir_probe) => res,
        };
        match same_dir_hit {
            Ok(Some(_)) => {
                return Err(
                    BrowserError::new(ErrorKind::Other, "Can't copy a folder onto itself")
                        .with_destination_changed(false),
                );
            }
            Ok(None) => {}
            Err(e) if e.kind == ErrorKind::Notfound => {}
            Err(e) => {
                return Err(BrowserError::new(
                    e.kind,
                    format!("cannot verify copy-into-self guard: {e}"),
                )
                .with_destination_changed(false));
            }
        }

        // Suffix checks across every trailing path component of dst_real / dst_dir.
        let mut suffixes = remote_path_suffixes(&dst_real);
        for s in remote_path_suffixes(&req.dst_dir) {
            if !suffixes.contains(&s) {
                suffixes.push(s);
            }
        }
        for name in &req.names {
            if cancel.is_cancelled() {
                return Err(cancelled_err().with_destination_changed(false));
            }
            let src_item = join_remote(&src_real, name);
            let st_opt = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(cancelled_err().with_destination_changed(false)),
                res = src_t.lstat(&src_item) => res?,
            };
            let Some(st) = st_opt else { continue };
            if !st.is_dir || st.is_symlink {
                continue;
            }
            for suffix in &suffixes {
                if cancel.is_cancelled() {
                    return Err(cancelled_err().with_destination_changed(false));
                }
                let candidate = if suffix.is_empty() {
                    join_remote(&src_item, &probe_name)
                } else {
                    join_remote(&join_remote(&src_item, suffix), &probe_name)
                };
                let probe_check = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(cancelled_err().with_destination_changed(false)),
                    res = src_t.lstat(&candidate) => res,
                };
                match probe_check {
                    Ok(Some(_)) => {
                        return Err(BrowserError::new(
                            ErrorKind::Other,
                            "Can't copy a folder into itself",
                        )
                        .with_destination_changed(false));
                    }
                    Ok(None) => {}
                    Err(e) if e.kind == ErrorKind::Notfound => {}
                    Err(e) => {
                        return Err(BrowserError::new(
                            e.kind,
                            format!("cannot verify copy-into-self guard: {e}"),
                        )
                        .with_destination_changed(false));
                    }
                }
            }
        }

        remote_side::build_plan_with_isolation(
            src_t,
            &req.src_dir,
            &req.names,
            src_windows,
            cancel,
            Some(&probe_name),
            isolate_file_errors,
            plan_failed,
        )
        .await
    }
    .await;

    // Unconditional cleanup on every exit path (alias rejection, verification
    // failure, planning failure, cancellation, and successful planning).
    if let Err(e) = dst_t.remove_dir(&probe_path).await {
        if e.kind != ErrorKind::Notfound {
            let cleanup = format!("self-check probe cleanup failed; retained '{probe_path}': {e}");
            return Err(match plan_res {
                Err(mut primary) => {
                    primary.message = format!("{} ({cleanup})", primary.message);
                    primary.with_destination_changed(true)
                }
                Ok(_) => BrowserError::new(e.kind, cleanup).with_destination_changed(true),
            });
        }
    }
    plan_res
}

fn validate_stage_tag(tag: &str) -> Result<(), BrowserError> {
    if tag.len() != 16
        || !tag
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return Err(
            BrowserError::other(format!("invalid resumable stage tag: {tag:?}"))
                .with_destination_changed(false),
        );
    }
    Ok(())
}

fn ensure_state_db_job_row(
    db: &StateDb,
    job_id: &str,
    req: &CopyRequest,
    total_bytes: u64,
    stage_tag: &str,
) {
    if job_id.is_empty() {
        return;
    }
    let now = now_ms();
    match db.get_job(job_id) {
        Ok(Some(_)) => {
            let _ = db.mark_job_stage(job_id, Some(stage_tag), false, now);
        }
        Ok(None) => {
            let request_json = serde_json::to_string(req).unwrap_or_else(|_| "{}".to_string());
            let row = TransferJobRow {
                id: job_id.to_string(),
                kind: JOB_KIND_BROWSER_COPY.to_string(),
                request_json,
                status: JOB_STATUS_RUNNING.to_string(),
                attempt: 1,
                max_attempts: 5,
                next_retry_at_ms: None,
                bytes_done: 0,
                bytes_total: total_bytes,
                resumed_bytes: 0,
                stage_tag: Some(stage_tag.to_string()),
                destination_changed: false,
                verified: None,
                error: None,
                error_kind: None,
                created_at_ms: now,
                updated_at_ms: now,
            };
            if let Err(e) = db.upsert_job(&row) {
                log::warn!("browser copy: failed to initialize StateDb job row {job_id}: {e}");
            }
        }
        Err(e) => {
            log::warn!("browser copy: failed to query StateDb job row {job_id}: {e}");
        }
    }
}

fn build_staging_lease(
    dst: &Side<'_>,
    req: &CopyRequest,
    job_id: &str,
    stage_tag: &str,
    created_at_ms: i64,
) -> StagingLeaseRow {
    let stage_name = stage_dir_name(stage_tag);
    let lease_id = if job_id.is_empty() {
        stage_name.clone()
    } else {
        format!("{job_id}:{stage_tag}")
    };
    let kind = match dst {
        Side::Local => "local_browser",
        Side::Remote { .. } => "remote_browser",
    };
    StagingLeaseRow {
        lease_id,
        kind: kind.to_string(),
        host_key: req.dst_target.clone(),
        user_name: req.dst_user.clone().unwrap_or_default(),
        dir_path: req.dst_dir.clone(),
        stage_name,
        job_id: if job_id.is_empty() {
            None
        } else {
            Some(job_id.to_string())
        },
        created_at_ms,
        expires_at_ms: created_at_ms.saturating_add(STAGING_LEASE_TTL_MS),
    }
}

/// Pre-flight destination free-space, FAT32 4 GiB, `NAME_MAX`, and missing
/// SFTP hardlink guard — runs BEFORE creating staging or streaming byte 1.
#[allow(clippy::too_many_arguments)]
async fn preflight_destination_resources(
    req: &CopyRequest,
    dst: &Side<'_>,
    required_bytes: u64,
    max_file_bytes: u64,
    max_component_bytes: usize,
    top_has_regular_file: &HashSet<String>,
    use_win_v2: bool,
    cancel: &CancellationToken,
) -> Result<(), BrowserError> {
    if cancel.is_cancelled() {
        return Err(cancelled_err().with_destination_changed(false));
    }
    // 1. NAME_MAX (255-byte component limit) before touching destination.
    check_preflight_limits(
        None,
        None,
        required_bytes,
        max_file_bytes,
        false,
        max_component_bytes,
        &req.dst_dir,
    )?;

    match dst {
        Side::Local => {
            let dst_dir = req.dst_dir.clone();
            let check_bytes = required_bytes.max(max_file_bytes);
            let res = tokio::task::spawn_blocking(move || {
                crate::tailscale::check_local_free_space(
                    std::path::Path::new(&dst_dir),
                    check_bytes,
                )
            })
            .await
            .map_err(|e| {
                BrowserError::other(format!("local free-space preflight task failed: {e}"))
                    .with_destination_changed(false)
            })?;
            if let Err(msg) = res {
                return Err(BrowserError::disk_full(msg).with_destination_changed(false));
            }
            Ok(())
        }
        Side::Remote { transport, windows } => {
            // 2. Pre-flight SFTP missing-hardlink guard BEFORE streaming byte 1
            //    (previously failed only after uploading 100% of bytes).
            if !*windows && transport.agent_cap() != AgentCap::PerlExec {
                let needs_hardlink = place::remote_keep_requires_hardlink(
                    transport.has_hardlink(),
                    req.replace,
                    req.replace_names.as_deref(),
                    &req.names,
                    |name| top_has_regular_file.contains(name),
                );
                if needs_hardlink {
                    return Err(BrowserError::unsupported(
                        "the remote server lacks atomic no-replace placement (no Perl agent and no \
                         hardlink@openssh.com support); refusing unsafe keep-mode copy",
                    )
                    .with_destination_changed(false));
                }
            }

            // 3. Best-effort remote free-space pre-flight: query the exec agent
            //    when available, falling back to SFTP `statvfs@openssh.com`
            //    (`transport.statvfs_avail`) when agent free-space isn't available.
            if required_bytes > 0 {
                let mut avail_opt: Option<u64> = None;
                let agent_res = if *windows && use_win_v2 {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            return Err(cancelled_err().with_destination_changed(false));
                        }
                        res = crate::browser::win_agent::win_agent_free_space(*transport, &req.dst_dir) => {
                            Some(res)
                        }
                    }
                } else if !*windows && transport.agent_cap() == AgentCap::PerlExec {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            return Err(cancelled_err().with_destination_changed(false));
                        }
                        res = crate::browser::agent::agent_free_space(*transport, &req.dst_dir) => {
                            Some(res)
                        }
                    }
                } else {
                    None
                };

                if let Some(res) = agent_res {
                    match res {
                        Ok(avail) => avail_opt = Some(avail),
                        Err(e) if crate::browser::agent::is_perl_too_old(&e) => {
                            return Err(e.with_destination_changed(false));
                        }
                        Err(e) => {
                            log::debug!(
                                "browser copy: agent free-space preflight skipped for {}: {e}",
                                req.dst_dir
                            );
                        }
                    }
                }

                if avail_opt.is_none() {
                    let statvfs_res = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            return Err(cancelled_err().with_destination_changed(false));
                        }
                        res = transport.statvfs_avail(&req.dst_dir) => res,
                    };
                    match statvfs_res {
                        Ok(Some(avail)) => avail_opt = Some(avail),
                        Ok(None) => {}
                        Err(e) => {
                            log::debug!(
                                "browser copy: remote statvfs preflight skipped for {}: {e}",
                                req.dst_dir
                            );
                        }
                    }
                }

                if let Some(avail) = avail_opt {
                    check_preflight_limits(
                        Some(avail),
                        None,
                        required_bytes,
                        max_file_bytes,
                        false,
                        max_component_bytes,
                        &req.dst_dir,
                    )?;
                }
            }
            Ok(())
        }
    }
}

async fn run_copy_single(
    req: &CopyRequest,
    src: &Side<'_>,
    dst: &Side<'_>,
    cancel: CancellationToken,
    emit: Arc<dyn Fn(u8, String, String) + Send + Sync>,
    batch: Option<BatchProgress>,
    resume: Option<CopyResumeConfig>,
) -> Result<CopyOutcome, BrowserError> {
    if cancel.is_cancelled() {
        return Err(cancelled_err().with_destination_changed(false));
    }
    let (windows, proven) = match dst {
        Side::Remote { transport, windows } => {
            (*windows, transport.win_agent().is_some_and(|a| a.proven()))
        }
        Side::Local => (false, false),
    };
    // Preserve the POSIX engine contract; commands owns its general preflight.
    // Windows gets an engine-level fail-closed guard too: never reach RemoteSink.
    if windows {
        preflight_with_cap(req, true, proven)?;
    }

    let isolate_file_errors = resume.as_ref().is_some_and(|c| c.isolate_file_errors);
    let resumable_stage = resume
        .as_ref()
        .is_some_and(|c| c.stage_tag.is_some() || c.state_db.is_some());
    let job_id = resume
        .as_ref()
        .map(|c| c.job_id.clone())
        .unwrap_or_default();
    let state_db = resume.as_ref().and_then(|c| c.state_db.clone());
    let supplied_stage_tag = resume.as_ref().and_then(|c| c.stage_tag.clone());
    let caller_supplied_tag = supplied_stage_tag.is_some();
    let stage_tag = match supplied_stage_tag {
        Some(tag) => {
            validate_stage_tag(&tag)?;
            tag
        }
        None => new_stage_tag(),
    };

    // Finding #30 & Audit Bug #13: resolved-identity local copy-into-itself
    // check before any planning or staging dir creation, plus tracking `dst_id`
    // (and later `stage_id`) for mid-tree firmlink/bind-mount checks.
    #[allow(unused_mut)]
    let mut local_forbidden_ids: Vec<(u64, u64)> = Vec::new();
    if matches!((src, dst), (Side::Local, Side::Local)) {
        #[cfg(unix)]
        {
            let src_dir = req.src_dir.clone();
            let dst_dir = req.dst_dir.clone();
            let names = req.names.clone();
            let dst_id = tokio::task::spawn_blocking(move || {
                local_side::check_local_copy_into_self(&src_dir, &dst_dir, &names)
            })
            .await
            .map_err(|e| BrowserError::other(format!("local guard task failed: {e}")))??;
            local_forbidden_ids.push(dst_id);
        }
    }

    // ---- 1. Pre-walk for the progress total & pre-flight metadata ----
    let mut plan_failed_items: Vec<FailedTransferItem> = Vec::new();
    let (total, max_file_bytes, max_component_bytes, top_has_regular_file, remote_plan) = match (
        src, dst,
    ) {
        (Side::Local, _) => {
            #[cfg(unix)]
            {
                let src_dir = req.src_dir.clone();
                let names = req.names.clone();
                let forbidden = local_forbidden_ids.clone();
                let cancel_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let flag_worker = Arc::clone(&cancel_flag);
                let mut handle = tokio::task::spawn_blocking(move || {
                    local_side::local_inventory_cancellable(
                        &src_dir,
                        &names,
                        &flag_worker,
                        &forbidden,
                        isolate_file_errors,
                    )
                });
                let inv = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        cancel_flag.store(true, std::sync::atomic::Ordering::Release);
                        let _ = tokio::time::timeout(
                            std::time::Duration::from_secs(2),
                            &mut handle,
                        )
                        .await;
                        return Err(cancelled_err().with_destination_changed(false));
                    }
                    res = &mut handle => {
                        res.map_err(|e| BrowserError::other(format!("local inventory failed: {e}")))??
                    }
                };
                (
                    inv.total_bytes,
                    inv.max_file_bytes,
                    inv.max_component_bytes,
                    inv.top_has_regular_file,
                    None,
                )
            }
            #[cfg(not(unix))]
            return Err(local_unsupported());
        }
        (
            Side::Remote {
                transport: src_t,
                windows: src_win,
            },
            Side::Remote {
                transport: dst_t,
                windows: dst_win,
            },
        ) if req.src_target == req.dst_target => {
            let plan = plan_same_host_remote_checked(
                req,
                *src_t,
                *src_win,
                *dst_t,
                *dst_win,
                &cancel,
                isolate_file_errors,
                &mut plan_failed_items,
            )
            .await?;
            let top_files: HashSet<String> = req
                .names
                .iter()
                .filter(|n| plan.top_has_regular_file(n))
                .cloned()
                .collect();
            (
                plan.total,
                plan.max_file_size(),
                plan.max_component_bytes(),
                top_files,
                Some(plan),
            )
        }
        (
            Side::Remote {
                transport,
                windows: src_win,
            },
            _,
        ) => {
            let plan = remote_side::build_plan_with_isolation(
                *transport,
                &req.src_dir,
                &req.names,
                *src_win,
                &cancel,
                None,
                isolate_file_errors,
                &mut plan_failed_items,
            )
            .await?;
            let top_files: HashSet<String> = req
                .names
                .iter()
                .filter(|n| plan.top_has_regular_file(n))
                .cloned()
                .collect();
            (
                plan.total,
                plan.max_file_size(),
                plan.max_component_bytes(),
                top_files,
                Some(plan),
            )
        }
    };
    if cancel.is_cancelled() {
        return Err(cancelled_err().with_destination_changed(false));
    }

    // ---- 1b. Pre-flight destination free space, FAT32/NAME_MAX & hardlink guards ----
    let use_win_v2 = resume.is_some();
    preflight_destination_resources(
        req,
        dst,
        total,
        max_file_bytes,
        max_component_bytes,
        &top_has_regular_file,
        use_win_v2,
        &cancel,
    )
    .await?;

    // ---- 2. Destination staging: exclusive (or verified resumable), identity-checked ----
    let txid = resumable_txid(&job_id, &stage_tag);
    if let Some(ref db) = state_db {
        ensure_state_db_job_row(db, &job_id, req, total, &stage_tag);
    }
    let mut sink: Box<dyn CopySink> = match dst {
        Side::Local => {
            #[cfg(unix)]
            {
                let local_sink = if resumable_stage {
                    local_side::LocalSink::open_resumable_async(&req.dst_dir, &stage_tag, &txid)
                        .await?
                } else {
                    local_side::LocalSink::open_async(&req.dst_dir, &stage_tag).await?
                };
                if let Some(stage_id) = local_sink.stage_id() {
                    local_forbidden_ids.push(stage_id);
                }
                Box::new(local_sink)
            }
            #[cfg(not(unix))]
            return Err(local_unsupported());
        }
        Side::Remote { transport, windows } => {
            // Windows is C#-only, never SFTP destination writes. POSIX uses
            // the Perl helper when proven and otherwise its unchanged SFTP tiers.
            if *windows {
                if use_win_v2 {
                    let stage_existed = if resumable_stage {
                        let stage_path = join_remote(&req.dst_dir, &stage_dir_name(&stage_tag));
                        match transport.lstat(&stage_path).await {
                            Ok(Some(_)) => true,
                            Ok(None) => false,
                            Err(_) => caller_supplied_tag,
                        }
                    } else {
                        false
                    };
                    let opts = AgentRecvOptions {
                        v2: true,
                        resumable_txid: resumable_stage.then(|| txid.clone()),
                        stream_acks: resumable_stage,
                    };
                    let inner = crate::browser::win_agent::WinAgentSink::open_v2(
                        *transport,
                        &req.dst_dir,
                        &stage_tag,
                        req.replace,
                        opts,
                        cancel.clone(),
                    )
                    .await?;
                    Box::new(WinAgentSinkV2 {
                        inner,
                        resumable: resumable_stage,
                        reopened: stage_existed,
                    })
                } else {
                    Box::new(
                        crate::browser::win_agent::WinAgentSink::open_with_cancel(
                            *transport,
                            &req.dst_dir,
                            &stage_tag,
                            req.replace,
                            cancel.clone(),
                        )
                        .await?,
                    )
                }
            } else if transport.agent_cap() == AgentCap::PerlExec {
                let stage_existed = if resumable_stage {
                    let stage_path = join_remote(&req.dst_dir, &stage_dir_name(&stage_tag));
                    match transport.lstat(&stage_path).await {
                        Ok(Some(_)) => true,
                        Ok(None) => false,
                        Err(_) => caller_supplied_tag,
                    }
                } else {
                    false
                };
                let opts = AgentRecvOptions {
                    v2: true,
                    resumable_txid: resumable_stage.then(|| txid.clone()),
                    stream_acks: resumable_stage,
                };
                let inner = crate::browser::agent::AgentSink::open_v2(
                    *transport,
                    &req.dst_dir,
                    &stage_tag,
                    req.replace,
                    opts,
                    cancel.clone(),
                )
                .await?;
                Box::new(AgentSinkV2 {
                    inner,
                    resumable: resumable_stage,
                    reopened: stage_existed,
                })
            } else if resumable_stage {
                Box::new(
                    remote_side::RemoteSink::open_resumable(
                        *transport,
                        &req.dst_dir,
                        &stage_tag,
                        &txid,
                    )
                    .await?,
                )
            } else {
                Box::new(remote_side::RemoteSink::open(*transport, &req.dst_dir, &stage_tag).await?)
            }
        }
    };

    // Record active staging lease in StateDb for resumable transfers.
    let lease = if resumable_stage && state_db.is_some() {
        let row = build_staging_lease(dst, req, &job_id, &stage_tag, now_ms());
        if let Some(ref db) = state_db {
            if let Err(e) = db.upsert_staging_lease(&row) {
                log::warn!("browser copy: failed to record staging lease: {e}");
            }
        }
        Some(row)
    } else {
        None
    };

    let mut ctx = TransferContext {
        job_id: job_id.clone(),
        state_db: state_db.clone(),
        reopened_stage: sink.reopened_existing_stage(),
        isolate_file_errors,
        use_ring_buffer: matches!((src, dst), (Side::Remote { .. }, Side::Remote { .. })),
        resumed_bytes: 0,
        failed_items: plan_failed_items,
        staged_files: Vec::new(),
    };

    // From here, EVERY exit path either:
    //   - preserves the stage on transient `ErrorKind::Unreachable` disconnect
    //     when `resumable_stage` is true (refreshing its lease in `StateDb`), OR
    //   - retains recoverable stage after failed replace commit (Finding #3), OR
    //   - deletes the stage (explicit cancel via `cancel_explicit`, or normal
    //     completion / non-transient error via `remove`) and clears its lease.
    let mut result = stream_place_aggregate(
        req,
        src,
        windows,
        total,
        remote_plan.as_ref(),
        sink.as_mut(),
        &cancel,
        emit,
        batch,
        &local_forbidden_ids,
        &mut ctx,
    )
    .await;
    if let Err(ref mut err) = result {
        if sink.may_have_changed_destination() {
            err.destination_changed = Some(true);
        }
    }

    let is_paused = is_pause_preserving_stage();
    let is_explicit_cancel =
        !is_paused && (cancel.is_cancelled() || result.as_ref().is_err_and(is_cancelled));
    let preserve_for_resume = resumable_stage
        && (is_paused || (!is_explicit_cancel && result.as_ref().is_err_and(|e| e.is_transient())));

    if preserve_for_resume {
        if let Err(e) = sink.disconnect_preserve_stage().await {
            log::debug!("browser copy: preserve-stage flush reported: {e}");
        }
        if let (Some(ref db), Some(mut lease_row)) = (&state_db, lease) {
            let now = now_ms();
            lease_row.expires_at_ms = now.saturating_add(STAGING_LEASE_TTL_MS);
            if let Err(e) = db.upsert_staging_lease(&lease_row) {
                log::warn!("browser copy: failed to refresh resumable staging lease: {e}");
            }
        }
        log::info!(
            "browser copy: preserved resumable stage '{}' after transient disconnect",
            stage_dir_name(&stage_tag)
        );
    } else if let Some(retained) = sink.retained_stage_for_recovery().map(str::to_string) {
        log::warn!(
            "browser copy: retaining recoverable staging '{}' after commit failure",
            retained
        );
        if let Err(ref mut err) = result {
            if !err.message.contains(&retained) {
                err.message = format!(
                    "{} (staged copy retained for recovery in '{}')",
                    err.message, retained
                );
            }
            err.destination_changed = Some(true);
        }
    } else {
        let cleanup_res = if is_explicit_cancel {
            sink.cancel_explicit().await
        } else {
            sink.remove().await
        };
        if let Err(e) = cleanup_res {
            log::warn!("browser copy: staging cleanup reported: {e}");
            if let Err(ref mut err) = result {
                if let Some(rc) = e.agent_rc {
                    err.agent_rc = Some(rc);
                    if crate::browser::agent::is_perl_too_old(&e) {
                        err.kind = ErrorKind::Unsupported;
                    }
                }
                // Finding #24: cleanup could not confirm removal of the staging
                // folder inside dst_dir — mark destination_changed and surface the
                // retained-stage warning.
                err.destination_changed = Some(true);
                if !err.message.contains("cleanup") && !err.message.contains("retained") {
                    err.message = format!("{} (staging cleanup incomplete: {})", err.message, e);
                }
            } else {
                result = Err(e.with_destination_changed(true));
            }
        } else if let (Some(ref db), Some(ref lease_row)) = (&state_db, &lease) {
            let _ = db.delete_staging_lease(&lease_row.lease_id);
        }
    }
    result
}

#[allow(clippy::too_many_arguments)]
async fn stream_place_aggregate(
    req: &CopyRequest,
    src: &Side<'_>,
    dst_windows: bool,
    total: u64,
    remote_plan: Option<&plan::CopyPlan>,
    sink: &mut dyn CopySink,
    cancel: &CancellationToken,
    emit: Arc<dyn Fn(u8, String, String) + Send + Sync>,
    batch: Option<BatchProgress>,
    #[cfg_attr(not(unix), allow(unused_variables))] local_forbidden_ids: &[(u64, u64)],
    ctx: &mut TransferContext,
) -> Result<CopyOutcome, BrowserError> {
    let mut prog = ProgressReporter::new_with_batch(total, emit, batch);

    // ---- 3. Stream in DFS order (walker drives the sink) ----
    let skipped = match src {
        Side::Local => {
            #[cfg(unix)]
            {
                local_side::stream_names_with_ctx(
                    &req.src_dir,
                    &req.names,
                    sink,
                    &mut prog,
                    cancel,
                    local_forbidden_ids,
                    ctx,
                )
                .await?
            }
            #[cfg(not(unix))]
            return Err(local_unsupported());
        }
        Side::Remote { transport, .. } => {
            let plan = remote_plan.expect("remote plan built in run_copy");
            remote_side::stream_plan_with_ctx(
                *transport,
                &req.src_dir,
                plan,
                sink,
                &mut prog,
                cancel,
                ctx,
            )
            .await?
        }
    };
    if cancel.is_cancelled() {
        return Err(cancelled_err().with_destination_changed(sink.may_have_changed_destination()));
    }

    // ---- 4. Placement ----
    let (conflicts, errors) = sink
        .place_selective(
            &req.names,
            req.replace,
            req.replace_names.as_deref(),
            cancel,
        )
        .await
        .map_err(|err| {
            let changed = err
                .destination_changed
                .unwrap_or_else(|| sink.may_have_changed_destination());
            err.with_destination_changed(changed)
        })?;
    prog.flush();

    // Audit Bug #36: compute `placed_any` strictly from whether any top-level
    // item succeeded (or a nested merge occurred), never from
    // `unallowed_conflicts.len() < req.names.len()`, so a batch where every
    // item failed (e.g. kind mismatch + unallowed conflict) never claims
    // "everything else was copied".
    let failed_tops: std::collections::HashSet<&str> = conflicts
        .iter()
        .map(String::as_str)
        .chain(errors.iter().map(|(n, _)| n.as_str()))
        .filter(|p| !p.contains('/'))
        .collect();
    let has_nested_merge =
        conflicts.iter().any(|p| p.contains('/')) || errors.iter().any(|(n, _)| n.contains('/'));
    let placed_any =
        has_nested_merge || req.names.iter().any(|n| !failed_tops.contains(n.as_str()));
    // Conflicts/errors can name nested children, and a replacing SFTP sink
    // can remove a destination before reporting a placement failure. Counts
    // cannot prove that nothing changed once placement has begun. Only the
    // commands-layer preflight refusal may suppress a completion refresh.

    // ---- 5. Failure aggregation (run_copy, bin/tailfiles:2430-2441) ----
    if !errors.is_empty() {
        let shown: Vec<String> = errors
            .iter()
            .take(3)
            .map(|(n, why)| format!("{n}: {why}"))
            .collect();
        let all_backup_cleanup = errors
            .iter()
            .all(|(_, why)| why.contains("failed to remove backup"));
        let message = if all_backup_cleanup {
            format!(
                "Replaced {} in {}, but cleanup left temporary backup files behind",
                shown.join(", "),
                req.dst_dir,
            )
        } else {
            format!(
                "Couldn't move {} into {} without a chance of replacing something (that disk \
                 can't rename atomically), so {} left out",
                shown.join(", "),
                req.dst_dir,
                if errors.len() == 1 {
                    "it was"
                } else {
                    "they were"
                }
            )
        };
        return Err(BrowserError::new(ErrorKind::Other, message).with_destination_changed(true));
    }
    // Holistic Finding #6: observe cancellation after placement settles if no
    // higher-priority mutation/cleanup error occurred.
    if cancel.is_cancelled() {
        return Err(cancelled_err().with_destination_changed(sink.may_have_changed_destination()));
    }
    if !conflicts.is_empty() {
        let (replace_mismatches, unallowed_conflicts): (Vec<String>, Vec<String>) = conflicts
            .into_iter()
            .partition(|c| req.replace_allowed_for(c, dst_windows));
        if !unallowed_conflicts.is_empty() {
            let mut err = BrowserError::exists(unallowed_conflicts, &req.dst_dir, placed_any)
                .with_destination_changed(true);
            if !replace_mismatches.is_empty() {
                err.message = format!(
                    "{}; also couldn't replace {}: a folder can only replace a folder, and a \
                     file a file or link",
                    err.message,
                    replace_mismatches[..replace_mismatches.len().min(3)].join(", ")
                );
            }
            return Err(err);
        }
        return Err(BrowserError::new(
            ErrorKind::Other,
            format!(
                "Couldn't replace {}: a folder can only replace a folder, and a file a file \
                 or link",
                replace_mismatches[..replace_mismatches.len().min(3)].join(", ")
            ),
        )
        .with_destination_changed(true));
    }
    ctx.mark_staged_items_committed();
    let verification_tier = sink.verification_tier().to_string();
    Ok(CopyOutcome {
        skipped: skipped + prog_skipped_adjust(),
        bytes: prog.done_bytes(),
        verified: Some(verification_tier),
        resumed_bytes: ctx.resumed_bytes,
        failed_items: std::mem::take(&mut ctx.failed_items),
    })
}

/// Skipped items are counted by the walkers; nothing extra to adjust here.
fn prog_skipped_adjust() -> u32 {
    0
}

fn cancelled_err() -> BrowserError {
    BrowserError::new(ErrorKind::Other, "Cancelled")
}

/// Convenience used by commands.rs: is this error the cancellation sentinel?
/// Matches both clean `"Cancelled"` and `"Cancelled (...)"` (Holistic Finding #26:
/// cancellation carrying cleanup/rollback diagnostics).
pub fn is_cancelled(e: &BrowserError) -> bool {
    e.message == "Cancelled" || e.message.starts_with("Cancelled (")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_tag_is_16_hex_and_unique() {
        let a = new_stage_tag();
        let b = new_stage_tag();
        assert_eq!(a.len(), 16);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
        assert!(stage_dir_name(&a).starts_with(".tailfiles-incoming-"));
    }

    #[test]
    fn join_remote_rules() {
        assert_eq!(join_remote("/", "a"), "/a");
        assert_eq!(join_remote("", "a"), "/a");
        assert_eq!(join_remote("/x/y", "a"), "/x/y/a");
        assert_eq!(join_remote("/x/y/", "a"), "/x/y/a");
        assert_eq!(join_remote("/C:/Users/corte", "a"), "/C:/Users/corte/a");
    }

    #[test]
    fn preflight_refusals() {
        let base = CopyRequest {
            src_target: "local".into(),
            src_user: None,
            src_dir: "/a".into(),
            dst_target: "host".into(),
            dst_user: Some("u".into()),
            dst_dir: "/b".into(),
            names: vec!["x".into()],
            replace: false,
            replace_names: None,
        };
        assert!(preflight(&base, false).is_ok());
        // Windows destination refused (M1 gate).
        let e = preflight(&base, true).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Unsupported);
        // Missing account pin on a remote side.
        let mut r = base.clone();
        r.dst_user = None;
        assert_eq!(preflight(&r, false).unwrap_err().kind, ErrorKind::Account);
        // Same host, two accounts (refused even though M2a lifted the
        // remote→remote scope refusal — one connection can't be two accounts).
        let mut r = base.clone();
        r.src_target = "host".into();
        r.src_user = Some("u1".into());
        r.dst_user = Some("u2".into());
        assert_eq!(preflight(&r, false).unwrap_err().kind, ErrorKind::Account);
        // M2a: remote→remote between DIFFERENT hosts is now allowed at
        // preflight (the M1 B5 refusal is lifted; the copy streams through
        // the app on two independent sessions).
        let mut r = base.clone();
        r.src_target = "other-host".into();
        r.src_user = Some("u".into());
        assert!(
            preflight(&r, false).is_ok(),
            "remote→remote must pass preflight in M2a"
        );
        // A Windows DESTINATION is still refused for remote→remote too
        // (M3 gate — the refusal is destination-flavor based, direction
        // independent).
        assert_eq!(
            preflight(&r, true).unwrap_err().kind,
            ErrorKind::Unsupported
        );
        // Same host, SAME account, different folders: allowed (the plugin's
        // same-host rule; one connection serves both sides).
        let mut r = base.clone();
        r.src_target = "host".into();
        r.src_user = Some("u".into());
        r.dst_target = "host".into();
        r.dst_user = Some("u".into());
        r.src_dir = "/a".into();
        r.dst_dir = "/b".into();
        assert!(preflight(&r, false).is_ok());
        // Same host, same account, into itself.
        let mut r = base.clone();
        r.src_target = "host".into();
        r.src_user = Some("u".into());
        r.src_dir = "/a".into();
        r.dst_dir = "/a/x".into();
        assert!(preflight(&r, false).is_err());
        // Empty selection.
        let mut r = base.clone();
        r.names = vec![];
        assert!(preflight(&r, false).is_err());
    }

    #[test]
    fn preflight_validates_replace_names_and_deserializes_omitted_field() {
        // Legacy wire payload omitting replaceNames must still deserialize cleanly.
        let legacy_json = r#"{
            "srcTarget":"local",
            "srcUser":null,
            "srcDir":"/a",
            "dstTarget":"host",
            "dstUser":"u",
            "dstDir":"/b",
            "names":["x","y"],
            "replace":true
        }"#;
        let parsed: CopyRequest =
            serde_json::from_str(legacy_json).expect("legacy CopyRequest without replaceNames");
        assert!(parsed.replace_names.is_none());
        assert!(parsed.replace_allowed_for("x", false));
        assert!(parsed.replace_allowed_for("y", false));
        assert!(preflight(&parsed, false).is_ok());

        // replaceNames allowlist with replace=true permits only listed names.
        let mut selective = parsed.clone();
        selective.replace_names = Some(vec!["x".into()]);
        assert!(preflight(&selective, false).is_ok());
        assert!(selective.replace_allowed_for("x", false));
        assert!(!selective.replace_allowed_for("y", false));

        // replaceNames requires replace=true.
        let mut bad_flag = selective.clone();
        bad_flag.replace = false;
        assert!(preflight(&bad_flag, false).is_err());

        // Empty replaceNames allowlist is refused.
        let mut empty_allow = selective.clone();
        empty_allow.replace_names = Some(vec![]);
        assert!(preflight(&empty_allow, false).is_err());

        // Unrequested name in replaceNames is refused.
        let mut foreign_allow = selective.clone();
        foreign_allow.replace_names = Some(vec!["z".into()]);
        assert!(preflight(&foreign_allow, false).is_err());
    }

    #[tokio::test]
    async fn progress_throttles_and_caps_at_99() {
        use std::sync::Mutex;
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        let emit = Arc::new(move |pct: u8, _f: String, _r: String| {
            seen2.lock().unwrap().push(pct);
        });
        let mut p = ProgressReporter::new(1000, emit);
        // Force emissions by rewinding last_emit.
        for _ in 0..5 {
            p.last_emit = Instant::now() - std::time::Duration::from_secs(1);
            p.add(199, "f");
        }
        let v = seen.lock().unwrap().clone();
        assert!(!v.is_empty());
        assert!(v.iter().all(|x| *x <= 99), "pct must cap at 99: {v:?}");
        assert_eq!(*v.last().unwrap(), 99);
    }

    /// Audit Bug #20: mixed selective-replace batches through `AgentSink`
    /// (pass 1 confirmed replace + pass 2 non-colliding keep) emit monotonic
    /// cumulative progress percentages across both passes rather than hitting
    /// 99% at the end of pass 1 and resetting for pass 2.
    #[cfg(unix)]
    #[tokio::test]
    async fn u3_audit_bug20_mixed_selective_replace_progress_is_monotonic_across_passes() {
        use std::sync::Mutex;

        let base = std::env::temp_dir().join(format!("taildrop-u3-bug20-{}", new_stage_tag()));
        let src_dir = base.join("src");
        let dst_dir = base.join("dst");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::create_dir_all(&dst_dir).unwrap();
        // Equal 500-byte files: pass 1 (`a.bin`, replace) = 50%, pass 2 (`b.bin`, keep) = 99%.
        std::fs::write(src_dir.join("a.bin"), vec![b'A'; 500]).unwrap();
        std::fs::write(src_dir.join("b.bin"), vec![b'B'; 500]).unwrap();
        std::fs::write(dst_dir.join("a.bin"), b"old").unwrap();

        let t = crate::browser::agent::loopback::LoopTransport::new();
        let req = CopyRequest {
            src_target: "local".into(),
            src_user: None,
            src_dir: src_dir.to_str().unwrap().into(),
            dst_target: "peer".into(),
            dst_user: Some("alice".into()),
            dst_dir: dst_dir.to_str().unwrap().into(),
            names: vec!["a.bin".into(), "b.bin".into()],
            replace: true,
            replace_names: Some(vec!["a.bin".into()]),
        };

        let pcts = Arc::new(Mutex::new(Vec::<u8>::new()));
        let pcts2 = Arc::clone(&pcts);
        let emit = Arc::new(move |pct: u8, _file: String, _rate: String| {
            pcts2.lock().unwrap().push(pct);
        });

        let outcome = run_copy(
            &req,
            &Side::Local,
            &Side::Remote {
                transport: &t,
                windows: false,
            },
            CancellationToken::new(),
            emit,
        )
        .await
        .expect("mixed selective-replace copy must succeed");
        assert_eq!(outcome.bytes, 1000);
        assert_eq!(
            std::fs::read(dst_dir.join("a.bin")).unwrap(),
            vec![b'A'; 500]
        );
        assert_eq!(
            std::fs::read(dst_dir.join("b.bin")).unwrap(),
            vec![b'B'; 500]
        );

        let recorded = pcts.lock().unwrap().clone();
        assert!(
            recorded.len() >= 2,
            "expected emissions from both passes, got {recorded:?}"
        );
        // Pass 1 flush must reflect 50% of combined 1000 bytes (NOT 99%!).
        assert_eq!(
            recorded[0], 50,
            "pass 1 must report 50% of combined batch total, not 99%: {recorded:?}"
        );
        assert_eq!(
            *recorded.last().unwrap(),
            99,
            "final pass reaches 99%: {recorded:?}"
        );
        for pair in recorded.windows(2) {
            assert!(
                pair[0] <= pair[1],
                "progress percentage must never regress across passes: {recorded:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Audit Bug #36: when a selective-replace batch hits BOTH a kind mismatch
    /// (`replace_mismatches`) and an unallowed conflict (`unallowed_conflicts`)
    /// with 0 items placed, `stream_place_aggregate` MUST NOT claim `"everything
    /// else was copied"` and MUST surface the `replace_mismatches` failure.
    #[cfg(unix)]
    #[tokio::test]
    async fn audit_bug36_selective_replace_surfaces_mismatches_and_accurate_partial() {
        let base = std::env::temp_dir().join(format!("taildrop-bug36-{}", new_stage_tag()));
        let src = base.join("src");
        let dst = base.join("dst");
        std::fs::create_dir_all(src.join("dirA")).unwrap();
        std::fs::write(src.join("dirA/child.txt"), b"x").unwrap();
        std::fs::write(src.join("fileB"), b"from-src").unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        // dirA is a FILE at dst (kind mismatch even though replace_names allows dirA),
        // fileB already exists at dst (unallowed conflict since not in replace_names).
        std::fs::write(dst.join("dirA"), b"file-at-dst").unwrap();
        std::fs::write(dst.join("fileB"), b"existing-at-dst").unwrap();

        let req = CopyRequest {
            src_target: "local".into(),
            src_user: None,
            src_dir: src.to_str().unwrap().into(),
            dst_target: "local".into(),
            dst_user: None,
            dst_dir: dst.to_str().unwrap().into(),
            names: vec!["dirA".into(), "fileB".into()],
            replace: true,
            replace_names: Some(vec!["dirA".into()]),
        };
        let err = run_copy(
            &req,
            &Side::Local,
            &Side::Local,
            CancellationToken::new(),
            Arc::new(|_, _, _| {}),
        )
        .await
        .expect_err("both items failed");
        assert_eq!(err.kind, ErrorKind::Exists, "{err:?}");
        assert_eq!(err.names.as_deref(), Some(&["fileB".to_string()][..]));
        assert!(
            !err.message.contains("everything else was copied"),
            "0 items placed must NOT claim 'everything else was copied': {err:?}"
        );
        assert!(
            err.message.contains("dirA") && err.message.contains("couldn't replace"),
            "replace mismatch 'dirA' must be surfaced in error message: {err:?}"
        );

        // Now add a third item `fileC` that DOES get copied -> partial IS true,
        // and `dirA` mismatch is still surfaced.
        std::fs::write(src.join("fileC"), b"copied-ok").unwrap();
        let req2 = CopyRequest {
            names: vec!["dirA".into(), "fileB".into(), "fileC".into()],
            ..req
        };
        let err2 = run_copy(
            &req2,
            &Side::Local,
            &Side::Local,
            CancellationToken::new(),
            Arc::new(|_, _, _| {}),
        )
        .await
        .expect_err("dirA and fileB still failed");
        assert_eq!(err2.kind, ErrorKind::Exists, "{err2:?}");
        assert!(
            err2.message.contains("everything else was copied"),
            "when fileC was placed, partial wording applies: {err2:?}"
        );
        assert!(
            err2.message.contains("dirA"),
            "replace mismatch 'dirA' must still be surfaced: {err2:?}"
        );
        assert_eq!(std::fs::read(dst.join("fileC")).unwrap(), b"copied-ok");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn preflight_limits_rejects_insufficient_space_fat32_and_name_max() {
        // Healthy case passes.
        assert!(check_preflight_limits(
            Some(1024 * 1024 * 1024),
            Some(2 * 1024 * 1024 * 1024),
            10 * 1024 * 1024,
            10 * 1024 * 1024,
            false,
            255,
            "/dst",
        )
        .is_ok());

        // NAME_MAX > 255 rejected.
        let err_name =
            check_preflight_limits(Some(1024 * 1024 * 1024), None, 100, 100, false, 256, "/dst")
                .expect_err("NAME_MAX > 255 must fail pre-flight");
        assert!(err_name.message.contains("NAME_MAX"), "{err_name:?}");
        assert_eq!(err_name.destination_changed, Some(false));

        // FAT32 > 4 GiB - 1 rejected; exact 4 GiB - 1 allowed.
        assert!(check_preflight_limits(
            Some(10 * 1024 * 1024 * 1024),
            Some(16 * 1024 * 1024 * 1024),
            FAT32_MAX_FILE_BYTES,
            FAT32_MAX_FILE_BYTES,
            true,
            16,
            "/fat32",
        )
        .is_ok());
        let err_fat = check_preflight_limits(
            Some(10 * 1024 * 1024 * 1024),
            Some(16 * 1024 * 1024 * 1024),
            FAT32_MAX_FILE_BYTES + 1,
            FAT32_MAX_FILE_BYTES + 1,
            true,
            16,
            "/fat32",
        )
        .expect_err("FAT32 > 4 GiB must fail pre-flight");
        assert!(err_fat.message.contains("FAT32"), "{err_fat:?}");
        assert_eq!(err_fat.destination_changed, Some(false));

        // Insufficient free space (including 16 MiB margin on non-tiny volume) rejected.
        let err_space = check_preflight_limits(
            Some(20 * 1024 * 1024),
            Some(500 * 1024 * 1024),
            10 * 1024 * 1024,
            10 * 1024 * 1024,
            false,
            16,
            "/dst",
        )
        .expect_err("insufficient space with safety margin must fail pre-flight");
        assert!(
            err_space.message.contains("Not enough free space"),
            "{err_space:?}"
        );
        assert_eq!(err_space.destination_changed, Some(false));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn resumable_stage_preserved_on_unreachable_resumes_from_state_db_and_deletes_on_cancel()
    {
        use crate::browser::fake::{temp_root, FakeConfig, FakeServer};
        use crate::browser::transport::{RemoteNode, RemoteReader};
        use std::collections::BTreeMap;
        use std::sync::atomic::{AtomicU64, Ordering};

        /// Wrapper reader that drops with `ErrorKind::Unreachable` once a
        /// threshold of bytes has been read across the transfer.
        struct DroppingReader {
            inner: Box<dyn RemoteReader>,
            budget: Arc<AtomicU64>,
            drop_enabled: bool,
        }
        #[async_trait]
        impl RemoteReader for DroppingReader {
            async fn read(&mut self, buf: &mut [u8]) -> Result<usize, BrowserError> {
                if self.drop_enabled {
                    let rem = self.budget.load(Ordering::SeqCst);
                    if rem == 0 {
                        return Err(BrowserError::new(
                            ErrorKind::Unreachable,
                            "simulated mid-stream TCP drop",
                        ));
                    }
                    let cap = (rem as usize).min(buf.len());
                    let n = self.inner.read(&mut buf[..cap]).await?;
                    self.budget.fetch_sub(n as u64, Ordering::SeqCst);
                    return Ok(n);
                }
                self.inner.read(buf).await
            }
            async fn stat(&self) -> Result<Option<RemoteNode>, BrowserError> {
                self.inner.stat().await
            }
            async fn close(self: Box<Self>) -> Result<(), BrowserError> {
                self.inner.close().await
            }
        }

        struct DroppingTransport<'a> {
            inner: &'a dyn SftpTransport,
            budget: Arc<AtomicU64>,
            drop_enabled: bool,
        }
        #[async_trait]
        impl SftpTransport for DroppingTransport<'_> {
            async fn realpath(&self, p: &str) -> Result<String, BrowserError> {
                self.inner.realpath(p).await
            }
            async fn read_dir(&self, p: &str) -> Result<Vec<RemoteNode>, BrowserError> {
                self.inner.read_dir(p).await
            }
            async fn stat(&self, p: &str) -> Result<Option<RemoteNode>, BrowserError> {
                self.inner.stat(p).await
            }
            async fn lstat(&self, p: &str) -> Result<Option<RemoteNode>, BrowserError> {
                self.inner.lstat(p).await
            }
            async fn mkdir(&self, p: &str, perm: u32) -> Result<(), BrowserError> {
                self.inner.mkdir(p, perm).await
            }
            async fn remove_file(&self, p: &str) -> Result<(), BrowserError> {
                self.inner.remove_file(p).await
            }
            async fn remove_dir(&self, p: &str) -> Result<(), BrowserError> {
                self.inner.remove_dir(p).await
            }
            async fn rename(&self, f: &str, t: &str) -> Result<(), BrowserError> {
                self.inner.rename(f, t).await
            }
            async fn posix_rename(&self, f: &str, t: &str) -> Result<(), BrowserError> {
                self.inner.posix_rename(f, t).await
            }
            async fn hardlink(&self, f: &str, t: &str) -> Result<(), BrowserError> {
                self.inner.hardlink(f, t).await
            }
            async fn symlink(&self, t: &str, p: &str) -> Result<(), BrowserError> {
                self.inner.symlink(t, p).await
            }
            async fn read_link(&self, p: &str) -> Result<String, BrowserError> {
                self.inner.read_link(p).await
            }
            async fn open_read(&self, p: &str) -> Result<Box<dyn RemoteReader>, BrowserError> {
                let r = self.inner.open_read(p).await?;
                Ok(Box::new(DroppingReader {
                    inner: r,
                    budget: Arc::clone(&self.budget),
                    drop_enabled: self.drop_enabled,
                }))
            }
            async fn create_exclusive(
                &self,
                p: &str,
                perm: u32,
            ) -> Result<Box<dyn crate::browser::transport::RemoteWriter>, BrowserError>
            {
                self.inner.create_exclusive(p, perm).await
            }
            async fn set_attrs(
                &self,
                p: &str,
                m: Option<u32>,
                mt: Option<i64>,
            ) -> Result<(), BrowserError> {
                self.inner.set_attrs(p, m, mt).await
            }
            fn has_hardlink(&self) -> bool {
                self.inner.has_hardlink()
            }
            fn has_posix_rename(&self) -> bool {
                self.inner.has_posix_rename()
            }
            fn extensions(&self) -> &BTreeMap<String, String> {
                self.inner.extensions()
            }
            async fn close(self: Box<Self>) -> Result<(), BrowserError> {
                Ok(())
            }
        }

        let srv = FakeServer::start(FakeConfig::tailscale(temp_root("resume-e2e-src"))).await;
        let dst = temp_root("resume-e2e-dst");
        // File 1: 4.5 MiB (crosses 4 MiB checkpoint cadence), File 2: 512 KiB.
        let mut big = vec![0u8; 4 * 1024 * 1024 + 512 * 1024];
        for (i, b) in big.iter_mut().enumerate() {
            *b = ((i * 17 + 3) & 0xff) as u8;
        }
        let small = vec![0x5Au8; 512 * 1024];
        std::fs::write(srv.root.join("big.bin"), &big).unwrap();
        std::fs::write(srv.root.join("small.bin"), &small).unwrap();

        let t_raw = srv.connect(&temp_root("trustRESUMEE2E")).await;
        let db = Arc::new(StateDb::open_in_memory().unwrap());
        let tag = new_stage_tag();
        let job_id = "job-resume-e2e".to_string();
        let req = CopyRequest {
            src_target: "peer".into(),
            src_user: Some("alice".into()),
            src_dir: "/".into(),
            dst_target: "local".into(),
            dst_user: None,
            dst_dir: dst.to_str().unwrap().into(),
            names: vec!["big.bin".into(), "small.bin".into()],
            replace: false,
            replace_names: None,
        };
        let cfg = CopyResumeConfig {
            job_id: job_id.clone(),
            stage_tag: Some(tag.clone()),
            state_db: Some(Arc::clone(&db)),
            isolate_file_errors: false,
        };

        // Attempt 1: drop after 4 MiB + 256 KiB (so big.bin has >= 4 MiB checkpointed).
        let t_drop = DroppingTransport {
            inner: &t_raw,
            budget: Arc::new(AtomicU64::new(CHECKPOINT_INTERVAL_BYTES + CHUNK as u64)),
            drop_enabled: true,
        };
        let err1 = run_copy_resumable(
            &req,
            &Side::Remote {
                transport: &t_drop,
                windows: false,
            },
            &Side::Local,
            CancellationToken::new(),
            Arc::new(|_, _, _| {}),
            Some(cfg.clone()),
        )
        .await
        .expect_err("attempt 1 must fail with Unreachable");
        assert_eq!(err1.kind, ErrorKind::Unreachable);

        // Stage MUST be preserved on disk with .tailfiles-txid, lease persisted,
        // and big.bin checkpointed in StateDb!
        let stage_path = dst.join(stage_dir_name(&tag));
        assert!(
            stage_path.is_dir(),
            "stage must survive transient Unreachable"
        );
        assert!(stage_path.join(TXID_MARKER_NAME).is_file());
        let leases = db.load_staging_leases_for_job(&job_id).unwrap();
        assert_eq!(leases.len(), 1);
        let ckpt = db
            .get_item(&job_id, "big.bin")
            .unwrap()
            .expect("big.bin checkpoint");
        assert_eq!(ckpt.status, ITEM_STATUS_IN_PROGRESS);
        assert!(ckpt.bytes_committed >= CHECKPOINT_INTERVAL_BYTES);
        assert!(ckpt.prefix_hash.is_some());

        // Attempt 2: clean transport resumes from the verified stage & completes!
        let outcome = run_copy_resumable(
            &req,
            &Side::Remote {
                transport: &t_raw,
                windows: false,
            },
            &Side::Local,
            CancellationToken::new(),
            Arc::new(|_, _, _| {}),
            Some(cfg),
        )
        .await
        .expect("attempt 2 must resume and complete cleanly");
        assert_eq!(outcome.verified.as_deref(), Some(VERIFIED_END_TO_END));
        assert!(
            outcome.resumed_bytes >= CHECKPOINT_INTERVAL_BYTES,
            "expected >= 4 MiB resumed, got {}",
            outcome.resumed_bytes
        );
        assert_eq!(std::fs::read(dst.join("big.bin")).unwrap(), big);
        assert_eq!(std::fs::read(dst.join("small.bin")).unwrap(), small);
        assert!(!stage_path.exists(), "stage must be deleted on completion");
        assert!(
            db.load_staging_leases_for_job(&job_id).unwrap().is_empty(),
            "staging lease must be removed on completion"
        );
        assert_eq!(
            db.get_item(&job_id, "big.bin").unwrap().unwrap().status,
            ITEM_STATUS_COMMITTED
        );

        // Explicit cancel on a resumable transfer MUST delete the stage & lease!
        let tag_cancel = new_stage_tag();
        let cancel = CancellationToken::new();
        let cancel_trigger = cancel.clone();
        let cfg_cancel = CopyResumeConfig {
            job_id: "job-cancel-resumable".into(),
            stage_tag: Some(tag_cancel.clone()),
            state_db: Some(Arc::clone(&db)),
            isolate_file_errors: false,
        };
        let req_cancel = CopyRequest {
            replace: true,
            ..req
        };
        let emit_cancel = Arc::new(move |_pct: u8, _f: String, _r: String| {
            cancel_trigger.cancel();
        });
        // Cancel immediately after first progress flush or pre-cancel during stream.
        cancel.cancel();
        let err_c = run_copy_resumable(
            &req_cancel,
            &Side::Remote {
                transport: &t_raw,
                windows: false,
            },
            &Side::Local,
            cancel,
            emit_cancel,
            Some(cfg_cancel),
        )
        .await
        .expect_err("explicit cancel must error");
        assert!(is_cancelled(&err_c));
        assert!(!dst.join(stage_dir_name(&tag_cancel)).exists());
        assert!(db
            .load_staging_leases_for_job("job-cancel-resumable")
            .unwrap()
            .is_empty());

        Box::new(t_raw).close().await.unwrap();
        let _ = std::fs::remove_dir_all(&dst);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn resumable_agent_v2_end_to_end_offset_resume_and_sha256_verified() {
        let base =
            std::env::temp_dir().join(format!("taildrop-agentv2-resume-{}", new_stage_tag()));
        let src = base.join("src");
        let dst = base.join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();

        let payload = vec![0x3Cu8; 1024 * 1024]; // 1 MiB
        std::fs::write(src.join("data.bin"), &payload).unwrap();
        let meta_fs = std::fs::metadata(src.join("data.bin")).unwrap();
        use std::os::unix::fs::MetadataExt as _;
        let mtime = meta_fs.mtime();

        let tag = new_stage_tag();
        let job_id = "job-agent-v2-resume".to_string();
        let txid = resumable_txid(&job_id, &tag);
        let db = Arc::new(StateDb::open_in_memory().unwrap());

        // Pre-seed a verified resumable stage with the first 256 KiB via AgentSink::open_v2
        // + disconnect_preserve_stage (simulating a mid-file network drop on attempt 1!).
        let t = crate::browser::agent::loopback::LoopTransport::new();
        let split = CHUNK;
        let prefix_sha = sha256_hex(&payload[..split]);
        {
            let mut s1 = crate::browser::agent::AgentSink::open_v2(
                &t,
                dst.to_str().unwrap(),
                &tag,
                false,
                AgentRecvOptions {
                    v2: true,
                    resumable_txid: Some(txid.clone()),
                    stream_acks: true,
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
            let fm = FileMeta {
                size: payload.len() as u64,
                mode: 0o644,
                mtime,
            };
            s1.file_begin("data.bin", &fm).await.unwrap();
            s1.file_chunk(&payload[..split]).await.unwrap();
            // Simulate transient disconnect: close stdin WITHOUT sending X.
            s1.disconnect_preserve_stage().await.unwrap();
        }

        let stage_dir = dst.join(stage_dir_name(&tag));
        assert!(
            stage_dir.is_dir(),
            "agent.pl must preserve resumable stage on EOF"
        );
        assert!(stage_dir.join(TXID_MARKER_NAME).is_file());

        // Record the checkpoint in StateDb for attempt 2.
        let req = CopyRequest {
            src_target: "local".into(),
            src_user: None,
            src_dir: src.to_str().unwrap().into(),
            dst_target: "peer".into(),
            dst_user: Some("alice".into()),
            dst_dir: dst.to_str().unwrap().into(),
            names: vec!["data.bin".into()],
            replace: false,
            replace_names: None,
        };
        ensure_state_db_job_row(&db, &job_id, &req, payload.len() as u64, &tag);
        db.upsert_item_checkpoint(&TransferItemRow {
            job_id: job_id.clone(),
            rel_path: "data.bin".into(),
            item_kind: "file".into(),
            size: payload.len() as u64,
            mtime,
            bytes_committed: split as u64,
            prefix_hash: Some(prefix_sha),
            final_sha256: None,
            status: ITEM_STATUS_IN_PROGRESS.into(),
            error: None,
            error_kind: None,
            updated_at_ms: now_ms(),
        })
        .unwrap();

        // Attempt 2 via run_copy_resumable: reopens stage via Agent v2, sends `R`
        // offset-resume with prefix SHA-256, streams tail, verifies `H <sha256>`,
        // receives `O` ACK, places atomically, and deletes stage!
        let cfg = CopyResumeConfig {
            job_id: job_id.clone(),
            stage_tag: Some(tag.clone()),
            state_db: Some(Arc::clone(&db)),
            isolate_file_errors: false,
        };
        let outcome = run_copy_resumable(
            &req,
            &Side::Local,
            &Side::Remote {
                transport: &t,
                windows: false,
            },
            CancellationToken::new(),
            Arc::new(|_, _, _| {}),
            Some(cfg),
        )
        .await
        .expect("Agent v2 resumable retry must succeed");

        assert_eq!(outcome.verified.as_deref(), Some(VERIFIED_END_TO_END));
        assert_eq!(outcome.resumed_bytes, split as u64);
        assert_eq!(std::fs::read(dst.join("data.bin")).unwrap(), payload);
        assert!(!stage_dir.exists(), "stage cleaned on completion");
        assert!(!dst.join(TXID_MARKER_NAME).exists());
        let _ = std::fs::remove_dir_all(&base);
    }
}
