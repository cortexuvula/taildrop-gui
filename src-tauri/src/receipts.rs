//! TD-05: durable transfer receipts.
//!
//! A receipt is a fact, not a view: once a receive completes (or terminally
//! fails) the record survives every subsequent empty inbox poll. The store is
//! process-global (single-app process; tests reset it) so platform code deep
//! in `tailscale.rs` can record without plumbing an app handle through every
//! call. A broadcast channel forwards each new receipt to the lib.rs emitter
//! task, which emits `transfer-receipt` to the webview.
//!
//! Contract: docs/td05-receipt-contract.md (seq cursor, hasMore paging,
//! reset-on-retention, inbox/staging/none recovery split).

use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::{Arc, LazyLock, Mutex};
use tokio::sync::broadcast;

use crate::state_db::{self, PendingInboxAckRow, ReceiptRow, StateDb};

/// Receipts older than this are pruned (contract: 24h, session-scoped v1).
const RETENTION_MS: u64 = 24 * 60 * 60 * 1000;
/// Hard cap on retained receipts in memory so error/retry storms cannot grow
/// the store unboundedly within the 24h retention window.
const MAX_RETAINED_RECEIPTS: usize = 5_000;

/// Recovery discriminator for failed receipts (contract: RecoveryInfo).
/// `None` is part of the wire contract but not yet constructed by the
/// backend (every current failure classifies as Inbox or Staging); it must
/// stay in the enum so the frontend can deserialize it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum Recovery {
    /// Daemon inbox still lists the file; retry = existing accept_file.
    Inbox,
    /// Bytes preserved in a staging dir; recover via recover_staging_files.
    Staging { staging_path: String },
    /// No recovery action available; show error detail only.
    #[allow(dead_code)]
    None,
}

/// One completed or terminally-failed receive. Field names serialize
/// camelCase to match the frontend contract types exactly.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TransferReceipt {
    pub seq: u64,
    pub id: String,
    pub filename: String,
    pub saved_name: String,
    pub saved_path: String,
    pub size: u64,
    pub peer_name: Option<String>,
    pub direction: &'static str, // always "received" in v1
    pub status: &'static str,    // "saved" | "failed"
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub timestamp: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery: Option<Recovery>,
    /// Optional client-supplied receive correlation ID (Finding #5) passed to
    /// `accept_file` so TransferHistory reconciles temporary receive rows 1:1
    /// with durable receipts instead of concatenating duplicates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receive_id: Option<String>,
    /// Optional explicit landing identity assigned to CLI-drained incoming
    /// items so `accept_file` only acknowledges that exact landing and never
    /// mistakes a fresh daemon-listed arrival for an older collateral drain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub landing_id: Option<String>,
}

/// Response shape for `get_recent_receipts` (contract: ReceiptPage).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReceiptPage {
    pub receipts: Vec<TransferReceipt>,
    pub next_since_seq: u64,
    pub has_more: bool,
    pub reset: bool,
}

/// A preserved staging directory discovered at startup.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StagingDir {
    pub path: String,
    pub files: Vec<StagingFile>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StagingFile {
    pub name: String,
    pub size: u64,
}

#[derive(Debug, Clone)]
pub(crate) struct ActiveInboxArrival {
    pub(crate) arrival_id: String,
    pub(crate) filename: String,
    pub(crate) size: u64,
}

/// Audit Bug #10: tracks a durably published local file whose Tailscale daemon
/// inbox `DELETE` acknowledgement failed. Kept separately from the saved
/// receipt so subsequent polls/accepts retry `DELETE` ONLY without
/// re-downloading or publishing duplicate collision files.
#[derive(Debug, Clone)]
pub(crate) struct PendingInboxAck {
    pub(crate) arrival_id: Option<String>,
    pub(crate) filename: String,
    pub(crate) size: u64,
    pub(crate) saved_path: String,
    pub(crate) receive_id: Option<String>,
}

struct Inner {
    receipts: VecDeque<TransferReceipt>,
    active_inbox_arrivals: Vec<ActiveInboxArrival>,
    pending_inbox_acks: Vec<PendingInboxAck>,
    next_seq: u64,
    id_counter: u64,
    /// Highest seq actually pruned (by TTL or capacity cap) — used to detect
    /// that a client's cursor predates pruned history without false `reset`
    /// triggers when an existing receipt is updated and moved to the back with
    /// a newer `seq`.
    highest_pruned_seq: u64,
    /// Optional durable SQLite WAL backing store (bound at startup via
    /// `hydrate_from_state_db` or injected in tests via `hydrate_from_db`).
    db: Option<Arc<StateDb>>,
    #[cfg(test)]
    detached_for_tests: bool,
}

pub struct ReceiptStore {
    inner: Mutex<Inner>,
    /// New-receipt notifications; the lib.rs emitter task is the receiver.
    /// Sending to zero receivers is a no-op (e.g. before app setup).
    events: broadcast::Sender<TransferReceipt>,
}

static STORE: LazyLock<ReceiptStore> = LazyLock::new(|| ReceiptStore {
    inner: Mutex::new(Inner {
        receipts: VecDeque::new(),
        active_inbox_arrivals: Vec::new(),
        pending_inbox_acks: Vec::new(),
        next_seq: 1,
        id_counter: 0,
        highest_pruned_seq: 0,
        db: None,
        #[cfg(test)]
        detached_for_tests: false,
    }),
    events: broadcast::channel(128).0,
});

/// Tests that (directly or via accept/drain code paths) touch the global
/// store must hold this lock: parallel resets or concurrent recordings break
/// count-based assertions. Shared across modules (tailscale tests exercise
/// receipt-recording paths too).
#[cfg(test)]
pub(crate) static TEST_STORE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn active_db(inner: &Inner) -> Option<Arc<StateDb>> {
    if let Some(ref db) = inner.db {
        return Some(Arc::clone(db));
    }
    #[cfg(test)]
    if inner.detached_for_tests {
        return None;
    }
    state_db::global_state_db()
}

fn receipt_to_row(r: &TransferReceipt) -> ReceiptRow {
    ReceiptRow {
        seq: r.seq,
        id: Some(r.id.clone()),
        name: r.filename.clone(),
        saved_name: Some(r.saved_name.clone()),
        saved_path: r.saved_path.clone(),
        size: r.size,
        peer_name: r.peer_name.clone(),
        direction: Some(r.direction.to_string()),
        status: r.status.to_string(),
        error: r.error.clone(),
        recovery: r
            .recovery
            .as_ref()
            .and_then(|rec| serde_json::to_string(rec).ok()),
        receive_id: r.receive_id.clone(),
        landing_id: r.landing_id.clone(),
        verified: None,
        timestamp_ms: i64::try_from(r.timestamp).unwrap_or(i64::MAX),
    }
}

fn static_receipt_direction(raw: Option<&str>) -> &'static str {
    match raw {
        Some("sent") => "sent",
        _ => "received",
    }
}

fn static_receipt_status(raw: &str) -> &'static str {
    match raw {
        "saved" => "saved",
        "salvaged" => "salvaged",
        _ => "failed",
    }
}

fn row_to_receipt(row: ReceiptRow) -> TransferReceipt {
    let timestamp = u64::try_from(row.timestamp_ms).unwrap_or(0);
    let saved_name = row.saved_name.unwrap_or_else(|| {
        std::path::Path::new(&row.saved_path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&row.name)
            .to_string()
    });
    let id = row
        .id
        .unwrap_or_else(|| format!("recv-{}-{:04x}", timestamp, row.seq));
    let recovery = row
        .recovery
        .as_deref()
        .and_then(|s| serde_json::from_str::<Recovery>(s).ok());
    TransferReceipt {
        seq: row.seq,
        id,
        filename: row.name,
        saved_name,
        saved_path: row.saved_path,
        size: row.size,
        peer_name: row.peer_name,
        direction: static_receipt_direction(row.direction.as_deref()),
        status: static_receipt_status(&row.status),
        error: row.error,
        timestamp,
        recovery,
        receive_id: row.receive_id,
        landing_id: row.landing_id,
    }
}

fn pending_ack_to_row(ack: &PendingInboxAck) -> PendingInboxAckRow {
    PendingInboxAckRow {
        safe_name: ack.filename.clone(),
        arrival_id: ack.arrival_id.clone().unwrap_or_default(),
        saved_path: ack.saved_path.clone(),
        size: ack.size,
        receive_id: ack.receive_id.clone(),
        created_at_ms: state_db::now_ms(),
    }
}

fn row_to_pending_ack(row: PendingInboxAckRow) -> PendingInboxAck {
    PendingInboxAck {
        arrival_id: if row.arrival_id.is_empty() {
            None
        } else {
            Some(row.arrival_id)
        },
        filename: row.safe_name,
        size: row.size,
        saved_path: row.saved_path,
        receive_id: row.receive_id,
    }
}

fn persist_receipt_mutation(
    db: Option<&Arc<StateDb>>,
    replaced_seq: Option<u64>,
    upserted: Option<&TransferReceipt>,
    pruned_seqs: &[u64],
    next_seq: u64,
    highest_pruned_seq: u64,
) {
    let Some(db) = db else {
        return;
    };
    let row = upserted.map(receipt_to_row);
    if let Err(e) = db.transaction(|tx| {
        if let Some(old_seq) = replaced_seq {
            let _ = tx.delete_receipt(old_seq)?;
        }
        if let Some(ref r) = row {
            tx.upsert_receipt(r)?;
        }
        for &seq in pruned_seqs {
            let _ = tx.delete_receipt(seq)?;
        }
        tx.set_receipt_cursors(next_seq, highest_pruned_seq)?;
        Ok(())
    }) {
        log::warn!("receipts: failed to persist receipt mutation to state_db: {e}");
    }
}

impl ReceiptStore {
    /// Hydrate the global [`ReceiptStore`] from the process-global [`StateDb`]
    /// at startup so durable receipts, `highest_pruned_seq`, and
    /// `PendingInboxAck` entries survive crashes and restarts.
    pub fn hydrate_from_state_db() {
        if let Some(db) = state_db::global_state_db() {
            Self::hydrate_from_db(db);
        }
    }

    /// Bind `db` to the global [`ReceiptStore`] and load persisted receipts,
    /// cursors, and `PendingInboxAck` rows into memory.
    pub(crate) fn hydrate_from_db(db: Arc<StateDb>) {
        let loaded_receipts = match db.load_all_receipts() {
            Ok(rows) => rows.into_iter().map(row_to_receipt).collect::<Vec<_>>(),
            Err(e) => {
                log::warn!("receipts: failed to load persisted receipts: {e}");
                Vec::new()
            }
        };
        let cursors = match db.get_receipt_cursors() {
            Ok(c) => c,
            Err(e) => {
                log::warn!("receipts: failed to load receipt cursors: {e}");
                state_db::ReceiptCursors {
                    next_seq: 1,
                    highest_pruned_seq: 0,
                }
            }
        };
        let loaded_acks = match db.load_pending_acks() {
            Ok(rows) => rows.into_iter().map(row_to_pending_ack).collect::<Vec<_>>(),
            Err(e) => {
                log::warn!("receipts: failed to load pending inbox acks: {e}");
                Vec::new()
            }
        };

        let mut inner = STORE.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.receipts = loaded_receipts.into_iter().collect();
        let max_seq = inner.receipts.iter().map(|r| r.seq).max().unwrap_or(0);
        inner.next_seq = cursors.next_seq.max(max_seq.saturating_add(1)).max(1);
        inner.highest_pruned_seq = cursors.highest_pruned_seq;
        inner.id_counter = inner.receipts.len() as u64;
        inner.active_inbox_arrivals.clear();
        for ack in &loaded_acks {
            if let Some(ref aid) = ack.arrival_id {
                if !inner
                    .active_inbox_arrivals
                    .iter()
                    .any(|a| a.arrival_id == *aid)
                {
                    inner.active_inbox_arrivals.push(ActiveInboxArrival {
                        arrival_id: aid.clone(),
                        filename: ack.filename.clone(),
                        size: ack.size,
                    });
                }
            }
        }
        inner.pending_inbox_acks = loaded_acks;
        inner.db = Some(Arc::clone(&db));
        #[cfg(test)]
        {
            inner.detached_for_tests = false;
        }
        let pruned = Self::prune_locked(&mut inner);
        if !pruned.is_empty() {
            persist_receipt_mutation(
                Some(&db),
                None,
                None,
                &pruned,
                inner.next_seq,
                inner.highest_pruned_seq,
            );
        }
    }

    /// Subscribe to new-receipt notifications from the global store (for
    /// the lib.rs emitter task).
    pub fn subscribe_global() -> broadcast::Receiver<TransferReceipt> {
        STORE.subscribe()
    }

    /// Subscribe to new-receipt notifications (for the emitter task).
    pub fn subscribe(&self) -> broadcast::Receiver<TransferReceipt> {
        self.events.subscribe()
    }

    fn prune_locked(inner: &mut Inner) -> Vec<u64> {
        let cutoff = now_ms().saturating_sub(RETENTION_MS);
        let mut highest_pruned = inner.highest_pruned_seq;
        let mut pruned_seqs = Vec::new();
        // Use `retain` rather than front-only popping because updating an older
        // receipt moves it to the back with a fresh `seq` while preserving its
        // original `timestamp`.
        inner.receipts.retain(|r| {
            if r.timestamp < cutoff {
                if r.seq > highest_pruned {
                    highest_pruned = r.seq;
                }
                pruned_seqs.push(r.seq);
                false
            } else {
                true
            }
        });
        while inner.receipts.len() > MAX_RETAINED_RECEIPTS {
            if let Some(evicted) = inner.receipts.pop_front() {
                if evicted.seq > highest_pruned {
                    highest_pruned = evicted.seq;
                }
                pruned_seqs.push(evicted.seq);
            }
        }
        inner.highest_pruned_seq = highest_pruned;
        pruned_seqs
    }

    #[allow(clippy::too_many_arguments)]
    fn record_locked(
        inner: &mut Inner,
        filename: String,
        saved_name: String,
        saved_path: String,
        size: u64,
        peer_name: Option<String>,
        status: &'static str,
        error: Option<String>,
        recovery: Option<Recovery>,
        timestamp: u64,
        receive_id: Option<String>,
        landing_id: Option<String>,
    ) -> TransferReceipt {
        let seq = inner.next_seq;
        inner.next_seq += 1;
        inner.id_counter += 1;
        let id = format!("recv-{}-{:04x}", timestamp, inner.id_counter);
        let receipt = TransferReceipt {
            seq,
            id,
            filename,
            saved_name,
            saved_path,
            size,
            peer_name,
            direction: "received",
            status,
            error,
            timestamp,
            recovery,
            receive_id,
            landing_id,
        };
        inner.receipts.push_back(receipt.clone());
        let pruned = Self::prune_locked(inner);
        let db = active_db(inner);
        let persisted_receipt = if pruned.contains(&receipt.seq) {
            None
        } else {
            Some(&receipt)
        };
        persist_receipt_mutation(
            db.as_ref(),
            None,
            persisted_receipt,
            &pruned,
            inner.next_seq,
            inner.highest_pruned_seq,
        );
        receipt
    }

    /// Record a successful receive. `saved_path` must be the actual
    /// collision-resolved landing path (never reconstructed from the name).
    #[cfg(test)]
    pub fn record_saved(
        filename: &str,
        saved_path: &str,
        size: u64,
        peer_name: Option<String>,
    ) -> TransferReceipt {
        Self::record_saved_with_landing(filename, saved_path, size, peer_name, None, None)
    }

    /// Record a successful receive with an optional client receive correlation ID.
    #[allow(dead_code)] // used on macOS/Linux receive paths and tests
    pub fn record_saved_with_receive_id(
        filename: &str,
        saved_path: &str,
        size: u64,
        peer_name: Option<String>,
        receive_id: Option<String>,
    ) -> TransferReceipt {
        Self::record_saved_with_landing(filename, saved_path, size, peer_name, receive_id, None)
    }

    /// Record a successful receive with optional client `receive_id` and
    /// explicit CLI-drain `landing_id` (Holistic Finding #4).
    pub fn record_saved_with_landing(
        filename: &str,
        saved_path: &str,
        size: u64,
        peer_name: Option<String>,
        receive_id: Option<String>,
        landing_id: Option<String>,
    ) -> TransferReceipt {
        Self::record_saved_with_landing_and_warning(
            filename, saved_path, size, peer_name, receive_id, landing_id, None,
        )
    }

    /// Record a successful durable receive with an optional non-fatal warning
    /// (Audit Bug #10: e.g. when local publication succeeded durably but
    /// daemon inbox `DELETE` cleanup failed and will be retried).
    pub fn record_saved_with_landing_and_warning(
        filename: &str,
        saved_path: &str,
        size: u64,
        peer_name: Option<String>,
        receive_id: Option<String>,
        landing_id: Option<String>,
        warning: Option<String>,
    ) -> TransferReceipt {
        Self::record_and_emit_with_timestamp(
            filename,
            saved_path,
            size,
            peer_name,
            "saved",
            warning,
            None,
            now_ms(),
            receive_id,
            landing_id,
        )
    }

    /// Assign the next monotonic sequence number, store the receipt, and
    /// broadcast it under the SAME lock critical section (Finding #16) so
    /// broadcast delivery order strictly matches `seq` order.
    #[allow(clippy::too_many_arguments)]
    fn record_and_emit_with_timestamp(
        filename: &str,
        saved_path: &str,
        size: u64,
        peer_name: Option<String>,
        status: &'static str,
        error: Option<String>,
        recovery: Option<Recovery>,
        timestamp: u64,
        receive_id: Option<String>,
        landing_id: Option<String>,
    ) -> TransferReceipt {
        let saved_name = std::path::Path::new(saved_path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(filename)
            .to_string();
        let mut inner = STORE.inner.lock().unwrap_or_else(|p| p.into_inner());
        let receipt = Self::record_locked(
            &mut inner,
            filename.to_string(),
            saved_name,
            saved_path.to_string(),
            size,
            peer_name,
            status,
            error,
            recovery,
            timestamp,
            receive_id,
            landing_id,
        );
        let _ = STORE.events.send(receipt.clone());
        receipt
    }

    /// Record a terminally-failed receive with its recovery discriminator.
    #[allow(dead_code)] // used on platform backends & tests
    pub fn record_failed(filename: &str, error: &str, recovery: Recovery) -> TransferReceipt {
        Self::record_failed_with_receive_id(filename, error, recovery, None)
    }

    /// Record a terminally-failed receive with an optional client correlation ID.
    #[allow(dead_code)] // used on tests & legacy callers
    pub fn record_failed_with_receive_id(
        filename: &str,
        error: &str,
        recovery: Recovery,
        receive_id: Option<String>,
    ) -> TransferReceipt {
        Self::record_failed_with_landing(filename, error, recovery, receive_id, None)
    }

    /// Record a terminally-failed receive carrying both optional `receive_id`
    /// and the original inbox arrival `landing_id` (Audit Bug #23 backend
    /// contract) so frontend retry buttons stay bound to the exact failed
    /// arrival and can never accept a newer same-name arrival.
    pub fn record_failed_with_landing(
        filename: &str,
        error: &str,
        recovery: Recovery,
        receive_id: Option<String>,
        landing_id: Option<String>,
    ) -> TransferReceipt {
        Self::record_and_emit_with_timestamp(
            filename,
            "",
            0,
            None,
            "failed",
            Some(error.to_string()),
            Some(recovery),
            now_ms(),
            receive_id,
            landing_id,
        )
    }

    /// Attach `receive_id` to the most recent recorded `"saved"` receipt for
    /// `(filename, saved_path)` (optionally scoped to `landing_id`) and emit an
    /// updated receipt event with a fresh `seq` under the same lock critical
    /// section (Finding #16) so the frontend reconciles it in strict seq order.
    #[allow(dead_code)] // used on macOS/Windows CLI ack fast path
    pub fn attach_receive_id_to_saved(filename: &str, saved_path: &str, receive_id: &str) {
        Self::attach_receive_id_to_saved_landing(filename, saved_path, receive_id, None);
    }

    #[allow(dead_code)] // used on macOS/Windows CLI ack fast path
    pub fn attach_receive_id_to_saved_landing(
        filename: &str,
        saved_path: &str,
        receive_id: &str,
        landing_id: Option<&str>,
    ) {
        let mut inner = STORE.inner.lock().unwrap_or_else(|p| p.into_inner());
        let mut found_idx = None;
        for (idx, r) in inner.receipts.iter().enumerate().rev() {
            if r.status == "saved"
                && r.filename == filename
                && r.saved_path == saved_path
                && r.receive_id.is_none()
                && (landing_id.is_none() || r.landing_id.as_deref() == landing_id)
            {
                found_idx = Some(idx);
                break;
            }
        }
        if let Some(idx) = found_idx {
            let seq = inner.next_seq;
            inner.next_seq += 1;
            let mut cloned = inner.receipts[idx].clone();
            let old_seq = cloned.seq;
            cloned.seq = seq;
            cloned.receive_id = Some(receive_id.to_string());
            inner.receipts.remove(idx);
            inner.receipts.push_back(cloned.clone());
            let pruned = Self::prune_locked(&mut inner);
            let db = active_db(&inner);
            let persisted = if pruned.contains(&cloned.seq) {
                None
            } else {
                Some(&cloned)
            };
            persist_receipt_mutation(
                db.as_ref(),
                Some(old_seq),
                persisted,
                &pruned,
                inner.next_seq,
                inner.highest_pruned_seq,
            );
            let _ = STORE.events.send(cloned);
        }
    }

    /// Clear any pending inbox-cleanup warning on the most recent `"saved"`
    /// receipt for `(filename, saved_path)` (optionally scoped to `landing_id`)
    /// and optionally update its `receive_id` so a retry attempt reconciles 1:1
    /// even when the original saved receipt already carried an earlier
    /// `receive_id`.
    pub fn resolve_saved_pending_ack(
        filename: &str,
        saved_path: &str,
        receive_id: Option<&str>,
        landing_id: Option<&str>,
    ) {
        let mut inner = STORE.inner.lock().unwrap_or_else(|p| p.into_inner());
        Self::resolve_saved_pending_ack_locked(
            &mut inner, filename, saved_path, receive_id, landing_id,
        );
    }

    fn resolve_saved_pending_ack_locked(
        inner: &mut Inner,
        filename: &str,
        saved_path: &str,
        receive_id: Option<&str>,
        landing_id: Option<&str>,
    ) {
        let mut found_idx = None;
        for (idx, r) in inner.receipts.iter().enumerate().rev() {
            if r.status == "saved"
                && r.filename == filename
                && r.saved_path == saved_path
                && (landing_id.is_none() || r.landing_id.as_deref() == landing_id)
            {
                found_idx = Some(idx);
                break;
            }
        }
        if let Some(idx) = found_idx {
            let existing = &inner.receipts[idx];
            let needs_warning_clear = existing.error.is_some();
            let needs_receive_id =
                receive_id.is_some() && existing.receive_id.as_deref() != receive_id;
            if !needs_warning_clear && !needs_receive_id {
                return;
            }
            let seq = inner.next_seq;
            inner.next_seq += 1;
            let mut cloned = existing.clone();
            let old_seq = cloned.seq;
            cloned.seq = seq;
            cloned.error = None;
            if let Some(rid) = receive_id {
                cloned.receive_id = Some(rid.to_string());
            }
            inner.receipts.remove(idx);
            inner.receipts.push_back(cloned.clone());
            let pruned = Self::prune_locked(inner);
            let db = active_db(inner);
            let persisted = if pruned.contains(&cloned.seq) {
                None
            } else {
                Some(&cloned)
            };
            persist_receipt_mutation(
                db.as_ref(),
                Some(old_seq),
                persisted,
                &pruned,
                inner.next_seq,
                inner.highest_pruned_seq,
            );
            let _ = STORE.events.send(cloned);
        }
    }

    /// Fetch receipts with `seq > since_seq`, ascending, up to `limit`.
    /// `has_more` is true when records remain beyond the page; the client
    /// must page to completion. `reset` is true when `since_seq` predates
    /// retained history (records were pruned the client hasn't seen).
    pub fn page(&self, since_seq: u64, limit: usize) -> ReceiptPage {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let pruned = Self::prune_locked(&mut inner);
        if !pruned.is_empty() {
            let db = active_db(&inner);
            persist_receipt_mutation(
                db.as_ref(),
                None,
                None,
                &pruned,
                inner.next_seq,
                inner.highest_pruned_seq,
            );
        }

        // Only signal `reset` when records at or after `since_seq + 1` were
        // genuinely pruned (by TTL or capacity cap). Re-sequencing an existing
        // receipt to the back creates a seq gap at the front without losing any
        // history and must not trigger a false reset.
        let reset = since_seq > 0 && inner.highest_pruned_seq > since_seq;

        let matching: Vec<TransferReceipt> = inner
            .receipts
            .iter()
            .filter(|r| r.seq > since_seq)
            .take(limit.max(1))
            .cloned()
            .collect();
        let next_since_seq = matching.last().map(|r| r.seq).unwrap_or(since_seq);
        let has_more = inner
            .receipts
            .back()
            .map(|last| last.seq > next_since_seq)
            .unwrap_or(false);
        ReceiptPage {
            receipts: matching,
            next_since_seq,
            has_more,
            reset,
        }
    }

    /// Record a salvaged receive: bytes recovered from a preserved staging
    /// directory (TD05-B). Salvage moves the data to safety but CANNOT prove
    /// the download completed before the CLI failed — a deliberately
    /// shortened file salvages just as successfully as a complete one. It
    /// must never be reported as an ordinary successful download.
    pub fn record_salvaged(filename: &str, saved_path: &str, size: u64) -> TransferReceipt {
        Self::record_and_emit_with_timestamp(
            filename,
            saved_path,
            size,
            None,
            "salvaged",
            None,
            None,
            now_ms(),
            None,
            None,
        )
    }

    /// Whether a saved receipt exists for this exact landing (filename AND
    /// path), regardless of age. This is the TD05-A correction: identity is
    /// per-completed-landing, not elapsed time.
    ///
    /// Two distinct roles, and the distinction is the fix:
    /// - **Acknowledgement** (no drain): time-unconditional. A delayed ack
    ///   must still find the recorded landing and return it — a window here
    ///   made old acks fall through to a redundant CLI drain.
    /// - **Recording suppression**: REMOVED from the drain/accept paths.
    ///   Every newly completed landing records its own receipt — receiving,
    ///   deleting, and receiving the same name again (inside any window)
    ///   produces two receipts, because they are two transfers. The only
    ///   remaining suppression is the existing-file FALLBACK in
    ///   `accept_file_inner`, which fires when the inbox delivered nothing
    ///   and must not re-record a landing that was already recorded.
    #[cfg(test)]
    pub fn saved_landing_recorded(filename: &str, saved_path: &str) -> bool {
        let inner = STORE.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner
            .receipts
            .iter()
            .any(|r| r.status == "saved" && r.filename == filename && r.saved_path == saved_path)
    }

    /// Retain a durable publication whose daemon inbox `DELETE` failed (Audit
    /// Bug #10). Preserves both the saved landing path and the arrival identity
    /// so later polls/accepts retry `DELETE` without re-downloading or creating
    /// a duplicate collision file.
    pub(crate) fn record_pending_inbox_ack(
        filename: &str,
        size: u64,
        saved_path: &str,
        receive_id: Option<String>,
        arrival_id: Option<String>,
    ) {
        let mut inner = STORE.inner.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(ref aid) = arrival_id {
            if !inner
                .active_inbox_arrivals
                .iter()
                .any(|a| a.arrival_id == *aid)
            {
                inner.active_inbox_arrivals.push(ActiveInboxArrival {
                    arrival_id: aid.clone(),
                    filename: filename.to_string(),
                    size,
                });
            }
        }
        // Avoid duplicating an identical pending-ack entry.
        let mut old_arrival_id_to_delete: Option<String> = None;
        let persisted_ack = if let Some(existing) = inner.pending_inbox_acks.iter_mut().find(|p| {
            p.filename == filename
                && (arrival_id.is_some() && p.arrival_id == arrival_id
                    || p.saved_path == saved_path)
        }) {
            existing.saved_path = saved_path.to_string();
            existing.size = size;
            if existing.receive_id.is_none() {
                existing.receive_id = receive_id;
            }
            if existing.arrival_id.is_none() && arrival_id.is_some() {
                old_arrival_id_to_delete = Some(String::new());
                existing.arrival_id = arrival_id;
            }
            existing.clone()
        } else {
            let entry = PendingInboxAck {
                arrival_id,
                filename: filename.to_string(),
                size,
                saved_path: saved_path.to_string(),
                receive_id,
            };
            inner.pending_inbox_acks.push(entry.clone());
            entry
        };
        if let Some(db) = active_db(&inner) {
            let row = pending_ack_to_row(&persisted_ack);
            if let Err(e) = db.transaction(|tx| {
                if let Some(ref old_aid) = old_arrival_id_to_delete {
                    let _ = tx.delete_pending_ack(&row.safe_name, old_aid)?;
                }
                tx.upsert_pending_ack(&row)
            }) {
                log::warn!("receipts: failed to persist pending inbox ack to state_db: {e}");
            }
        }
    }

    /// Look up a pending inbox acknowledgement for `(filename, landing_id)` so
    /// an accept or retry can execute `DELETE`-only instead of re-downloading
    /// and republishing already-durable bytes (Audit Bug #10).
    pub(crate) fn find_pending_inbox_ack(
        filename: &str,
        landing_id: Option<&str>,
    ) -> Option<PendingInboxAck> {
        let inner = STORE.inner.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(lid) = landing_id {
            if let Some(hit) = inner
                .pending_inbox_acks
                .iter()
                .rev()
                .find(|p| p.filename == filename && p.arrival_id.as_deref() == Some(lid))
            {
                return Some(hit.clone());
            }
        }
        // When the caller has no landing_id (or arrival_id was not assigned on
        // the first direct accept), match a pending ack for the same filename
        // whose saved file still exists on disk.
        inner
            .pending_inbox_acks
            .iter()
            .rev()
            .find(|p| {
                p.filename == filename
                    && (landing_id.is_none() || p.arrival_id.is_none())
                    && std::path::Path::new(&p.saved_path).is_file()
            })
            .cloned()
    }

    /// Remove a pending inbox acknowledgement (and its active arrival) once
    /// daemon `DELETE` succeeds (Audit Bug #10).
    pub(crate) fn clear_pending_inbox_ack(
        filename: &str,
        saved_path: &str,
        arrival_id: Option<&str>,
    ) {
        let mut inner = STORE.inner.lock().unwrap_or_else(|p| p.into_inner());
        let mut removed = Vec::new();
        inner.pending_inbox_acks.retain(|p| {
            let matches = p.filename == filename
                && (p.saved_path == saved_path
                    || (arrival_id.is_some() && p.arrival_id.as_deref() == arrival_id));
            if matches {
                removed.push((p.filename.clone(), p.arrival_id.clone().unwrap_or_default()));
            }
            !matches
        });
        if let Some(aid) = arrival_id {
            inner.active_inbox_arrivals.retain(|a| a.arrival_id != aid);
        }
        if let Some(db) = active_db(&inner) {
            if !removed.is_empty() {
                if let Err(e) = db.transaction(|tx| {
                    for (name, aid) in &removed {
                        let _ = tx.delete_pending_ack(name, aid)?;
                    }
                    Ok(())
                }) {
                    log::warn!("receipts: failed to delete pending inbox ack from state_db: {e}");
                }
            }
        }
    }

    /// Peek at an active arrival ID for `(filename, preferred_id)` without
    /// consuming it (used when recording failed receipts or checking pending
    /// acknowledgements).
    pub(crate) fn resolve_arrival_id_for_failure(
        filename: &str,
        preferred_id: Option<&str>,
    ) -> Option<String> {
        if let Some(pid) = preferred_id {
            if !pid.is_empty() {
                return Some(pid.to_string());
            }
        }
        let inner = STORE.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner
            .active_inbox_arrivals
            .iter()
            .rev()
            .find(|a| a.filename == filename)
            .map(|a| a.arrival_id.clone())
    }

    /// Snapshot all pending inbox acknowledgements for background retry logic
    /// and tests.
    pub(crate) fn snapshot_pending_inbox_acks() -> Vec<PendingInboxAck> {
        let inner = STORE.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.pending_inbox_acks.clone()
    }

    /// Snapshot all pending inbox acknowledgements (for tests).
    #[cfg(test)]
    pub(crate) fn pending_inbox_acks_for_tests() -> Vec<PendingInboxAck> {
        Self::snapshot_pending_inbox_acks()
    }

    /// Assign stable per-arrival `landing_id`s to live daemon-discovered
    /// `IncomingFile` entries and drop entries that disappeared from the
    /// daemon listing (Oracle R2 P1).
    ///
    /// - Items that already carry a `landing_id` (e.g. CLI-drained `"land-*"`)
    ///   keep their exact ID untouched.
    /// - Live daemon items (`landing_id == None`) reuse their existing
    ///   `arrival_id` (or pending-ack `arrival_id`) while `(name, size)`
    ///   remains continuously present across polls, and receive a fresh unique
    ///   `arrival_id` whenever a new arrival appears (including after an empty
    ///   listing cleared an older same-name arrival).
    pub fn reconcile_inbox_arrivals(items: &mut [crate::tailscale::IncomingFile]) {
        static ARRIVAL_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let mut inner = STORE.inner.lock().unwrap_or_else(|p| p.into_inner());
        // A lost DELETE response can leave pending state after the daemon
        // removed the file. Once an authoritative poll observes its absence
        // (or replacement), retire the DELETE permission along with its ID and
        // clear the pending-cleanup warning on the corresponding saved receipt.
        // Otherwise a later same-name/same-size arrival inherits the old ID
        // and can be deleted without ever downloading its new contents.
        let mut retired_acks = Vec::new();
        inner.pending_inbox_acks.retain(|pending| {
            let still_present = items.iter().any(|item| {
                item.name == pending.filename
                    && item.size == pending.size
                    && (item.landing_id.is_none() || item.landing_id == pending.arrival_id)
            });
            if !still_present {
                retired_acks.push(pending.clone());
            }
            still_present
        });
        if !retired_acks.is_empty() {
            if let Some(db) = active_db(&inner) {
                if let Err(e) = db.transaction(|tx| {
                    for retired in &retired_acks {
                        let _ = tx.delete_pending_ack(
                            &retired.filename,
                            retired.arrival_id.as_deref().unwrap_or(""),
                        )?;
                    }
                    Ok(())
                }) {
                    log::warn!("receipts: failed to retire pending inbox acks in state_db: {e}");
                }
            }
        }
        for retired in retired_acks {
            Self::resolve_saved_pending_ack_locked(
                &mut inner,
                &retired.filename,
                &retired.saved_path,
                None,
                retired.arrival_id.as_deref(),
            );
        }
        let mut prev = std::mem::take(&mut inner.active_inbox_arrivals);
        let mut next = Vec::new();
        for item in items.iter_mut() {
            if item.landing_id.is_some() {
                continue;
            }
            let arrival_id =
                if let Some(pos) = prev
                    .iter()
                    .position(|a| a.filename == item.name && a.size == item.size)
                {
                    prev.remove(pos).arrival_id
                } else if let Some(pending) = inner.pending_inbox_acks.iter().find(|p| {
                    p.filename == item.name && p.size == item.size && p.arrival_id.is_some()
                }) {
                    pending.arrival_id.clone().unwrap()
                } else {
                    let seq = ARRIVAL_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    format!("inbox-{}-{}-{}", std::process::id(), now_ms(), seq)
                };
            next.push(ActiveInboxArrival {
                arrival_id: arrival_id.clone(),
                filename: item.name.clone(),
                size: item.size,
            });
            item.landing_id = Some(arrival_id);
        }
        inner.active_inbox_arrivals = next;
    }

    /// Snapshot the currently active inbox arrivals before starting a CLI
    /// drain so a concurrent empty poll mid-drain cannot strip the arrival ID
    /// of a collateral file already being drained (Oracle R2 P1).
    pub(crate) fn snapshot_active_inbox_arrivals() -> Vec<ActiveInboxArrival> {
        let inner = STORE.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.active_inbox_arrivals.clone()
    }

    /// True if a `"saved"` receipt already exists with this exact `landing_id`.
    pub(crate) fn has_saved_landing_id(landing_id: &str) -> bool {
        let inner = STORE.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner
            .receipts
            .iter()
            .any(|r| r.status == "saved" && r.landing_id.as_deref() == Some(landing_id))
    }

    /// Consume and return the active inbox arrival identity for a file just
    /// drained/received (Oracle R2 P1). Matches `preferred_id` first when
    /// supplied by the caller; otherwise matches by `(filename, size)` among
    /// currently discovered live inbox arrivals so collateral drains inherit
    /// the exact arrival ID that discovery handed to queued accepts.
    pub fn take_active_inbox_arrival(
        filename: &str,
        size: u64,
        preferred_id: Option<&str>,
    ) -> Option<String> {
        let mut inner = STORE.inner.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(pid) = preferred_id {
            if let Some(pos) = inner
                .active_inbox_arrivals
                .iter()
                .position(|a| a.arrival_id == pid)
            {
                return Some(inner.active_inbox_arrivals.remove(pos).arrival_id);
            }
            return Some(pid.to_string());
        }
        let pos = inner
            .active_inbox_arrivals
            .iter()
            .position(|a| a.filename == filename && a.size == size)?;
        Some(inner.active_inbox_arrivals.remove(pos).arrival_id)
    }

    /// Resolve an acknowledgement through its recorded landing path.
    /// Holistic Finding #4 + Oracle R2 P1: permit acknowledgement ONLY when:
    /// - priority 0: `receive_id` matches a previously saved receipt (idempotent retry), OR
    /// - priority 1: `landing_id` matches a saved receipt (each `landing_id`
    ///   uniquely identifies one arrival/CLI landing, so a concurrent or retry
    ///   accept for that exact `landing_id` resolves cleanly without duplicate
    ///   downloads).
    ///
    /// Uncorrelated receipts are NEVER matched by filename heuristics alone.
    #[allow(dead_code)] // CLI & serialized LocalAPI acknowledgement
    pub fn saved_landing_to_ack(
        filename: &str,
        save_dir: &std::path::Path,
        receive_id: Option<&str>,
        landing_id: Option<&str>,
    ) -> Option<String> {
        let mut candidates: Vec<_> = {
            let inner = STORE.inner.lock().unwrap_or_else(|p| p.into_inner());
            inner
                .receipts
                .iter()
                .rev()
                .filter(|r| {
                    r.status == "saved"
                        && r.filename == filename
                        && saved_parent_matches_dir(&r.saved_path, save_dir)
                })
                .filter_map(|r| {
                    let priority = if receive_id.is_some() && r.receive_id.as_deref() == receive_id
                    {
                        0
                    } else if landing_id.is_some() && r.landing_id.as_deref() == landing_id {
                        1
                    } else {
                        return None;
                    };
                    Some((priority, r.saved_path.clone()))
                })
                .collect()
        };
        candidates.sort_by_key(|(priority, _)| *priority);
        candidates
            .into_iter()
            .find(|(_, path)| std::path::Path::new(path).is_file())
            .map(|(_, path)| path)
    }

    /// Classify a failed accept into its recovery kind from a structured
    /// optional staging path (Holistic Finding #10) without fragile string
    /// parsing. Prefer this over `classify_recovery` whenever a helper knows
    /// its staging path directly.
    pub fn recovery_from_staging(staging_path: Option<&str>) -> Recovery {
        match staging_path {
            Some(p) if !p.is_empty() => Recovery::Staging {
                staging_path: p.to_string(),
            },
            _ => Recovery::Inbox,
        }
    }

    /// Fallback string classifier for legacy/generic error strings. Uses
    /// `rfind('\'')` after the marker so paths containing apostrophes
    /// (e.g. `C:\Users\O'Brien\...`) are not truncated at the first quote.
    #[allow(dead_code)] // used on macOS/Linux socket paths and tests
    pub fn classify_recovery(error: &str) -> Recovery {
        const MARKER: &str = "preserved for recovery in '";
        if let Some(start) = error.find(MARKER) {
            let path_start = start + MARKER.len();
            if let Some(end) = error[path_start..].rfind('\'') {
                let path = &error[path_start..path_start + end];
                if !path.is_empty() {
                    return Recovery::Staging {
                        staging_path: path.to_string(),
                    };
                }
            }
        }
        Recovery::Inbox
    }

    #[cfg(test)]
    pub fn reset_for_tests() {
        let mut inner = STORE.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.receipts.clear();
        inner.active_inbox_arrivals.clear();
        inner.pending_inbox_acks.clear();
        inner.next_seq = 1;
        inner.id_counter = 0;
        inner.highest_pruned_seq = 0;
        inner.db = None;
        inner.detached_for_tests = true;
    }

    /// Test-only snapshot of recorded receipts in seq order.
    #[cfg(test)]
    pub fn snapshot_for_tests() -> Vec<TransferReceipt> {
        let inner = STORE.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.receipts.iter().cloned().collect()
    }

    #[cfg(test)]
    pub fn record_saved_at(filename: &str, saved_path: &str, timestamp: u64) -> TransferReceipt {
        Self::record_saved_at_with_landing(filename, saved_path, timestamp, None)
    }

    #[cfg(test)]
    pub fn record_saved_at_with_landing(
        filename: &str,
        saved_path: &str,
        timestamp: u64,
        landing_id: Option<String>,
    ) -> TransferReceipt {
        let saved_name = std::path::Path::new(saved_path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(filename)
            .to_string();
        let mut inner = STORE.inner.lock().unwrap_or_else(|p| p.into_inner());
        Self::record_locked(
            &mut inner,
            filename.to_string(),
            saved_name,
            saved_path.to_string(),
            1,
            None,
            "saved",
            None,
            None,
            timestamp,
            None,
            landing_id,
        )
    }
}

/// Page through the global store (what the `get_recent_receipts` command
/// calls). Free function so deep platform code and tests need no handle.
pub fn page_public(since_seq: u64, limit: usize) -> ReceiptPage {
    STORE.page(since_seq, limit)
}

/// Age past which an empty `taildrop-accept-*` dir is treated as the
/// leavings of an interrupted run and swept. Every accept/drain path is
/// now bounded (capped CLI child ≤110s under a 120s outer wrapper), so
/// 15 minutes vastly exceeds any live operation — but the age gate stays
/// a heuristic, NOT a liveness proof (clock skew, killed-but-unreaped
/// processes), and the sweep's safety comes from the removal primitive
/// (`remove_dir` fails if a file lands in the race), not from the gate;
/// the gate only keeps the scan from churning genuinely fresh dirs.
const EMPTY_STAGING_SWEEP_AGE: std::time::Duration = std::time::Duration::from_secs(15 * 60);

/// Decide whether an empty staging dir is stale (its owning accept/drain
/// process is dead) and safe to sweep. Pure and explicit about `now` so
/// the age gate is unit-testable everywhere without filesystem mtime
/// tricks. A missing/future-dated mtime reads as fresh — never sweep.
fn empty_dir_is_stale(modified: Option<std::time::SystemTime>, now: std::time::SystemTime) -> bool {
    modified
        .and_then(|t| now.duration_since(t).ok())
        .map(|age| age > EMPTY_STAGING_SWEEP_AGE)
        .unwrap_or(false)
}

/// Scan the staging root for preserved `taildrop-accept-*` staging
/// directories (TD-01 recovery data). Returns only directories containing
/// at least one regular file — an empty dir holds nothing recoverable.
///
/// Safe-by-construction (A1): a directory whose contents cannot be
/// enumerated (read_dir failure, per-entry iteration failure) is treated as
/// "contents unknown", never "empty" — it is preserved on disk and the sweep
/// is NOT attempted, and it is not offered as a recovery group whose files
/// we cannot describe. A directory holding ONLY nested/non-regular entries
/// is likewise never swept (its bytes may be the only copy) and stays off
/// the recovery list. Only a genuinely empty directory (successful
/// enumeration, zero entries) is sweepable.
///
/// Active-group exclusion (A3): a staging dir a live accept/drain currently
/// owns (`is_active_staging`) is never published — its contents are still in
/// motion and must not be offered to user operations.
///
/// Empty leftovers get swept when they are STALE (older than
/// [`EMPTY_STAGING_SWEEP_AGE`]): the accept paths clean up their own dirs
/// on success/failure, but a process killed between `create_dir_all` and
/// cleanup (SIGKILL, power loss, forced quit during a receive poll)
/// otherwise leaks the empty dir into the staging root forever — skipped
/// by the recovery UI and never removed by anything. The removal is
/// `remove_dir` (fails if anything landed in the race window), so the
/// sweep is non-destructive even when the age gate misjudges a live
/// drain. A FRESH empty dir is left untouched so a concurrent in-flight
/// drain that has not landed its first file yet is never disturbed.
/// Compare the parent directory of `saved_path` against `save_dir`, stripping
/// Windows `\\?\` verbatim prefixes so canonical and non-canonical Windows
/// paths still match cleanly.
fn saved_parent_matches_dir(saved_path: &str, save_dir: &std::path::Path) -> bool {
    if std::path::Path::new(saved_path).parent() == Some(save_dir) {
        return true;
    }
    let Some(dir_str) = save_dir.to_str() else {
        return false;
    };
    let simplified_saved = crate::simplify_windows_verbatim_str(saved_path);
    let simplified_dir = crate::simplify_windows_verbatim_str(dir_str);
    if !cfg!(windows) && simplified_saved == saved_path && simplified_dir == dir_str {
        return false;
    }
    let parent_trimmed = simplified_saved
        .rsplit_once(['/', '\\'])
        .map(|(p, _)| p.trim_end_matches(['/', '\\']))
        .unwrap_or("");
    let dir_trimmed = simplified_dir.trim_end_matches(['/', '\\']);
    !parent_trimmed.is_empty() && parent_trimmed == dir_trimmed
}

/// Verify that `meta` (from `symlink_metadata`) represents a real, non-symlink
/// directory owned by the current effective UID on Unix.
pub(crate) fn is_trusted_staging_dir_meta(meta: &std::fs::Metadata) -> bool {
    let real_dir = !meta.file_type().is_symlink() && meta.is_dir();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        real_dir && meta.uid() == unsafe { libc::geteuid() }
    }
    #[cfg(not(unix))]
    {
        real_dir
    }
}

/// Return the primary staging root plus any legacy staging roots (e.g.
/// `%TEMP%` on Windows after moving staging under `%LOCALAPPDATA%`), deduplicated.
fn all_staging_roots() -> Vec<std::path::PathBuf> {
    let mut roots = vec![crate::tailscale::staging_root()];
    for legacy in crate::tailscale::legacy_staging_roots() {
        let already = roots.iter().any(|existing| {
            existing == &legacy
                || existing.canonicalize().ok() == legacy.canonicalize().ok()
                    && existing.canonicalize().is_ok()
        });
        if !already {
            roots.push(legacy);
        }
    }
    roots
}

fn scan_staging_dirs_in_roots(roots: &[std::path::PathBuf]) -> Vec<StagingDir> {
    let mut dirs = Vec::new();
    let mut seen_paths = std::collections::HashSet::new();
    for root in roots {
        let entries = match std::fs::read_dir(root) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for entry in entries.filter_map(|e| e.ok()) {
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.starts_with("taildrop-accept-") {
                continue;
            }
            let path = entry.path();
            let path_key = path.to_string_lossy().to_string();
            if !seen_paths.insert(path_key.clone()) {
                continue;
            }
            // Never follow symlinks or touch directories owned by other users.
            let meta = match std::fs::symlink_metadata(&path) {
                Ok(m) if is_trusted_staging_dir_meta(&m) => m,
                _ => continue,
            };
            // A3: never offer a group the active writer still owns.
            if crate::tailscale::is_active_staging(&path) {
                continue;
            }
            let mut files = Vec::new();
            // A1: ANY entry — regular, hidden, nested, symlink — is "not empty".
            // A failure to enumerate is "contents unknown"; both must never be
            // swept (and unknown contents are not describable as recovery files).
            let mut any_entry: bool = false;
            match std::fs::read_dir(&path) {
                Ok(rd) => {
                    for f in rd {
                        match f {
                            Ok(e) => {
                                any_entry = true;
                                if e.file_type()
                                    .map(|t| t.is_file() && !t.is_symlink())
                                    .unwrap_or(false)
                                {
                                    files.push(StagingFile {
                                        name: e.file_name().to_string_lossy().to_string(),
                                        size: std::fs::symlink_metadata(e.path())
                                            .map(|m| m.len())
                                            .unwrap_or(0),
                                    });
                                }
                            }
                            // A1: an individual iteration failure means some
                            // contents went unseen — treat as unknown.
                            Err(_) => any_entry = true,
                        }
                    }
                }
                // A1: unreadable = contents unknown = preserved, never swept.
                Err(_) => any_entry = true,
            }
            if !any_entry {
                if empty_dir_is_stale(meta.modified().ok(), std::time::SystemTime::now()) {
                    match std::fs::remove_dir(&path) {
                        Ok(()) => log::debug!(
                            "scan_staging_dirs: swept empty staging dir left by interrupted run: '{}'",
                            path.display()
                        ),
                        Err(e) => log::warn!(
                            "scan_staging_dirs: failed to sweep empty staging dir '{}': {}",
                            path.display(),
                            e
                        ),
                    }
                }
                continue;
            }
            if !files.is_empty() {
                dirs.push(StagingDir {
                    path: path_key,
                    files,
                });
            }
        }
    }
    dirs
}

pub fn scan_staging_dirs() -> Vec<StagingDir> {
    scan_staging_dirs_in_roots(&all_staging_roots())
}

fn parent_matches_any_root(parent: Option<&std::path::Path>, roots: &[std::path::PathBuf]) -> bool {
    roots.iter().any(|root| {
        parent == Some(root.as_path())
            || parent == root.canonicalize().ok().as_deref()
            || parent
                .and_then(|par| par.to_str())
                .zip(root.to_str())
                .is_some_and(|(par, r)| {
                    crate::simplify_windows_verbatim_str(par)
                        == crate::simplify_windows_verbatim_str(r)
                })
    })
}

/// Validate that `path` is a real, non-symlink, user-owned, non-active
/// `taildrop-accept-*` directory directly under the staging root (or a legacy
/// staging root on Windows) — recovery and discard commands must never touch
/// arbitrary paths, symlinks, other users' directories, or active in-flight
/// staging groups.
pub fn validate_staging_path(path: &str) -> Result<std::path::PathBuf, String> {
    validate_staging_path_in_roots(path, &all_staging_roots())
}

fn validate_staging_path_in_roots(
    path: &str,
    roots: &[std::path::PathBuf],
) -> Result<std::path::PathBuf, String> {
    let p = std::path::Path::new(path);
    let name = p
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| "Invalid staging path".to_string())?;
    if !name.starts_with("taildrop-accept-") {
        return Err(format!("'{}' is not a preserved staging directory", path));
    }
    if !parent_matches_any_root(p.parent(), roots) {
        return Err(format!(
            "'{}' is not directly under the staging root directory",
            path
        ));
    }
    if crate::tailscale::is_active_staging(p) {
        return Err(format!(
            "'{}' is currently active and cannot be recovered or discarded while in use",
            path
        ));
    }
    match std::fs::symlink_metadata(p) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!("'{}' is a symlink, not a staging directory", path));
            }
            if !meta.is_dir() {
                return Err(format!("'{}' is not a staging directory", path));
            }
            if !is_trusted_staging_dir_meta(&meta) {
                return Err(format!("'{}' is not owned by the current user", path));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // Non-existent path under staging root is safe to pass through to
            // callers, which report their specific missing-dir error.
        }
        Err(e) => {
            return Err(format!(
                "Cannot inspect staging directory '{}': {}",
                path, e
            ));
        }
    }
    Ok(p.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oracle_pending_ack_does_not_revive_a_disappeared_arrival() {
        let _g = TEST_STORE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        fresh();
        let mut original = vec![crate::tailscale::IncomingFile {
            name: "report.txt".into(),
            size: 5,
            peer_name: None,
            landing_id: None,
        }];
        ReceiptStore::reconcile_inbox_arrivals(&mut original);
        let old_id = original[0].landing_id.clone().unwrap();
        ReceiptStore::record_pending_inbox_ack(
            "report.txt",
            5,
            "/saved/report.txt",
            None,
            Some(old_id.clone()),
        );
        // DELETE reached the daemon but its response was lost. A subsequent
        // authoritative empty poll proves that this pending arrival is gone.
        ReceiptStore::reconcile_inbox_arrivals(&mut []);
        let mut replacement = vec![crate::tailscale::IncomingFile {
            name: "report.txt".into(),
            size: 5,
            peer_name: None,
            landing_id: None,
        }];
        ReceiptStore::reconcile_inbox_arrivals(&mut replacement);
        assert_ne!(
            replacement[0].landing_id.as_ref(),
            Some(&old_id),
            "a fresh same-name/same-size file must not inherit a pending DELETE"
        );
        assert!(
            ReceiptStore::pending_inbox_acks_for_tests().is_empty(),
            "a disappeared arrival must never remain eligible for DELETE-only retry"
        );
    }

    // Receipts-module tests use the SHARED TEST_STORE_LOCK: tailscale-module
    // tests also record into the global store, and a separate lock here let
    // the two groups reset/record over each other (real flakes caught by
    // repeated full-suite runs).

    fn fresh() {
        ReceiptStore::reset_for_tests();
    }

    #[test]
    fn seq_is_strictly_increasing_and_ids_unique_same_ms() {
        let _g = TEST_STORE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        fresh();
        let a = ReceiptStore::record_saved("a.txt", "/tmp/a.txt", 1, None);
        let b = ReceiptStore::record_saved("b.txt", "/tmp/b.txt", 1, None);
        assert_eq!(a.seq + 1, b.seq, "seq must be strictly increasing");
        assert_ne!(a.id, b.id, "same-millisecond receipts need distinct ids");
        assert_eq!(a.direction, "received");
        assert_eq!(a.status, "saved");
    }

    #[test]
    fn pagination_never_skips_backlog() {
        let _g = TEST_STORE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        fresh();
        for i in 0..125 {
            ReceiptStore::record_saved(&format!("f{}.txt", i), "/tmp/f.txt", 1, None);
        }
        let mut seen = 0usize;
        let mut since = 0;
        let mut pages = 0;
        let mut has_more = true;
        while has_more {
            let page = page_public(since, 50);
            seen += page.receipts.len();
            since = page.next_since_seq;
            pages += 1;
            has_more = page.has_more;
        }
        assert_eq!(seen, 125, "all records delivered across pages");
        assert_eq!(pages, 3);
        assert!(!has_more);
    }

    #[test]
    fn reset_flag_when_history_pruned() {
        let _g = TEST_STORE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        fresh();
        let now = now_ms();
        // Two "old" receipts (beyond retention) then fresh ones.
        ReceiptStore::record_saved_at("old1.txt", "/tmp/old1.txt", now - RETENTION_MS - 5000);
        ReceiptStore::record_saved_at("old2.txt", "/tmp/old2.txt", now - RETENTION_MS - 4000);
        let kept = ReceiptStore::record_saved("new.txt", "/tmp/new.txt", 1, None);

        // Cursor from before the pruned pair → reset must be true.
        let page = page_public(0, 10);
        // since_seq 0 means "from the beginning": pruning still applies, but
        // reset is defined as "cursor predates retained history" — seq 0 is
        // the session start, not a stale cursor; reset stays false.
        assert!(!page.reset);
        assert!(page.receipts.iter().all(|r| r.seq >= kept.seq));

        // A cursor pointing at the first pruned receipt → reset true.
        let page = page_public(1, 10);
        assert!(page.reset, "cursor predating retained history must reset");
        assert_eq!(page.receipts.len(), 1);

        // Cursor exactly at the last seen receipt → no reset, no skips.
        let page = page_public(kept.seq - 1, 10);
        assert!(!page.reset);
        assert_eq!(page.receipts.first().map(|r| r.seq), Some(kept.seq));
    }

    #[test]
    fn salvaged_receipts_are_distinct_from_saved() {
        let _g = TEST_STORE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        ReceiptStore::reset_for_tests();
        // TD05-B: a deliberately SHORTENED staged file, "recovered" — the
        // move succeeds, but it must never emerge as a verified download.
        ReceiptStore::record_salvaged("half-file.bin", "/tmp/save/half-file.bin", 512);
        let page = page_public(0, 10);
        assert_eq!(page.receipts.len(), 1);
        assert_eq!(page.receipts[0].status, "salvaged");
        // Salvaged is not "saved": verified-history checks skip it.
        assert!(!ReceiptStore::saved_landing_recorded(
            "half-file.bin",
            "/tmp/save/half-file.bin"
        ));
    }

    #[test]
    fn classify_recovery_parses_staging_path() {
        let _g = TEST_STORE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let r = ReceiptStore::classify_recovery(
            "tailscale file get failed: x. 1 file(s) it had already downloaded are preserved for recovery in '/var/folders/taildrop-accept-1a0e'",
        );
        assert_eq!(
            r,
            Recovery::Staging {
                staging_path: "/var/folders/taildrop-accept-1a0e".to_string()
            }
        );
        assert_eq!(
            ReceiptStore::classify_recovery("Tailscale API error (500): boom"),
            Recovery::Inbox
        );
    }

    #[test]
    fn validate_staging_path_rejects_escaping_paths() {
        let _g = TEST_STORE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        assert!(validate_staging_path("/etc").is_err());
        assert!(validate_staging_path("/tmp/whatever").is_err());
        let inside = crate::tailscale::staging_root().join("taildrop-accept-deadbeef");
        let s = inside.to_string_lossy().to_string();
        // Path construction is valid even if the dir doesn't exist.
        assert!(validate_staging_path(&s).is_ok());
    }

    #[test]
    fn scan_finds_only_staging_dirs_with_files() {
        let _g = TEST_STORE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        // RA-01: use an isolated staging root (RAII guard) so test fixtures
        // never pollute the application's recovery namespace, and the
        // override is cleared even if an assertion panics mid-test.
        let _iso = crate::tailscale::staging_guard::StagingRootGuard::new("scan_only_with_files");
        let base = crate::tailscale::staging_root();

        let with_files = base.join("taildrop-accept-scan1");
        let empty = base.join("taildrop-accept-scan2");
        let _ = std::fs::remove_dir_all(&with_files);
        let _ = std::fs::remove_dir_all(&empty);
        std::fs::create_dir_all(&with_files).unwrap();
        std::fs::create_dir_all(&empty).unwrap();
        std::fs::write(with_files.join("data.bin"), b"payload").unwrap();

        let dirs = scan_staging_dirs();
        let found = dirs
            .iter()
            .find(|d| d.path == with_files.to_string_lossy())
            .expect("dir with files must be discovered");
        assert_eq!(found.files.len(), 1);
        assert_eq!(found.files[0].name, "data.bin");
        assert!(
            !dirs.iter().any(|d| d.path == empty.to_string_lossy()),
            "empty staging dirs are not recovery data"
        );
    }

    #[test]
    fn empty_dir_sweep_decision_is_age_gated() {
        // Pure gate: an empty dir older than the sweep age is stale
        // (its owning process cannot be alive); fresh or future-dated
        // dirs are never swept — a concurrent in-flight drain may not
        // have landed its first file yet.
        let now = std::time::SystemTime::now();
        let old = now
            .checked_sub(std::time::Duration::from_secs(16 * 60))
            .unwrap();
        let fresh = now.checked_sub(std::time::Duration::from_secs(60)).unwrap();
        let future = now
            .checked_add(std::time::Duration::from_secs(120))
            .unwrap();
        assert!(empty_dir_is_stale(Some(old), now), "> 15 min → stale");
        assert!(!empty_dir_is_stale(Some(fresh), now), "fresh → untouched");
        assert!(
            !empty_dir_is_stale(Some(future), now),
            "future-dated (clock skew) → never sweep"
        );
        assert!(!empty_dir_is_stale(None, now), "unstat-able → never sweep");
    }

    /// Real-filesystem sweep: needs to backdate a dir's mtime, which
    /// `File::open` on a directory only supports on Unix (Windows would
    /// need FILE_FLAG_BACKUP_SEMANTICS). The decision gate itself is
    /// covered cross-platform by `empty_dir_sweep_decision_is_age_gated`.
    #[cfg(unix)]
    #[test]
    fn scan_sweeps_stale_empty_dir_keeps_fresh() {
        let _g = TEST_STORE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let _iso = crate::tailscale::staging_guard::StagingRootGuard::new("sweep_stale");
        let base = crate::tailscale::staging_root();

        let stale = base.join("taildrop-accept-stale");
        let fresh_empty = base.join("taildrop-accept-fresh");
        let with_files = base.join("taildrop-accept-withfiles");
        for d in [&stale, &fresh_empty, &with_files] {
            let _ = std::fs::remove_dir_all(d);
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(with_files.join("data.bin"), b"payload").unwrap();
        // Backdate the stale dir one hour — simulating a crashed accept
        // run that created the dir and never returned to clean it up.
        let f = std::fs::File::open(&stale).unwrap();
        f.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600))
            .unwrap();

        let dirs = scan_staging_dirs();
        assert!(dirs.iter().any(|d| d.path == with_files.to_string_lossy()));
        assert!(
            !dirs.iter().any(|d| d.path == stale.to_string_lossy()),
            "stale empty dir swept before return"
        );
        assert!(
            !stale.exists(),
            "stale empty dir physically removed (leak closed)"
        );
        assert!(
            fresh_empty.exists(),
            "fresh empty dir untouched (concurrent in-flight protection)"
        );
    }

    #[test]
    fn sweep_removal_fails_non_destructively_on_landed_file() {
        // The property that makes the sweep safe against an orphaned
        // drain landing a file in the check-then-remove race: `remove_dir`
        // (unlike `remove_dir_all`) refuses to delete a dir that gained a
        // file — the dir survives with its file as recovery data instead
        // of silently deleting user bytes.
        let _g = TEST_STORE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let _iso = crate::tailscale::staging_guard::StagingRootGuard::new("sweep_race");
        let base = crate::tailscale::staging_root();
        let d = base.join("taildrop-accept-race");
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        // The dir is empty at "check" time; the file lands before removal.
        std::fs::write(d.join("late.bin"), b"payload").unwrap();

        assert!(
            std::fs::remove_dir(&d).is_err(),
            "refuses to remove non-empty dir"
        );
        assert!(d.join("late.bin").exists(), "landed file survives");
        assert!(d.exists(), "dir survives as recovery data");
    }

    // --- A3 (TAILDROP-FIXES-20261104): no active-group exposure ---

    /// A3: a staging dir a live accept/drain still owns must never be
    /// published by the recovery scan; once the writer finishes (guard
    /// dropped) the same dir becomes a normal recovery group.
    #[test]
    fn scan_excludes_active_staging_dirs_until_released() {
        let _g = TEST_STORE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let _iso = crate::tailscale::staging_guard::StagingRootGuard::new("active_exclude");
        let base = crate::tailscale::staging_root();
        let active = base.join("taildrop-accept-active1");
        let inactive = base.join("taildrop-accept-idle1");
        for d in [&active, &inactive] {
            let _ = std::fs::remove_dir_all(d);
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(active.join("in-flight.bin"), b"writing").unwrap();
        std::fs::write(inactive.join("whole.bin"), b"payload").unwrap();

        // Guard-disable control: WITHOUT the active registration (baseline
        // semantics), the live dir would be published — the scan only skips
        // it because the writer registered it.
        let guard = crate::tailscale::ActiveStagingGuard::new(&active);
        let dirs = scan_staging_dirs();
        assert!(
            dirs.iter().any(|d| d.path == inactive.to_string_lossy()),
            "idle recovery group must be published"
        );
        assert!(
            !dirs.iter().any(|d| d.path == active.to_string_lossy()),
            "active in-flight group must NOT be exposed: {:?}",
            dirs
        );
        drop(guard);
        let dirs = scan_staging_dirs();
        assert!(
            dirs.iter().any(|d| d.path == active.to_string_lossy()),
            "after the writer finishes, the preserved group becomes recoverable"
        );
    }

    /// A1: a staging dir whose contents cannot be enumerated (mode 000) is
    /// never swept — "contents unknown" is not "empty". Unix-only; Windows
    /// ACL tricks are not portable and the decision gate is covered by the
    /// portable tests above.
    #[cfg(unix)]
    #[test]
    fn scan_never_sweeps_unreadable_staging() {
        use std::os::unix::fs::PermissionsExt;
        let _g = TEST_STORE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let _iso = crate::tailscale::staging_guard::StagingRootGuard::new("scan_unreadable");
        let base = crate::tailscale::staging_root();
        let d = base.join("taildrop-accept-unreadable");
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("hidden.bin"), b"only copy").unwrap();
        // Backdate so the sweep gate would consider it stale, then revoke
        // read permission so enumeration fails.
        let f = std::fs::File::open(&d).unwrap();
        f.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600))
            .unwrap();
        drop(f);
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o000)).unwrap();

        let dirs = scan_staging_dirs();
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o755)).unwrap();

        assert!(
            d.exists(),
            "unreadable staging dir must be preserved, never swept"
        );
        assert!(
            d.join("hidden.bin").exists(),
            "bytes inside the unreadable dir must be intact"
        );
        assert!(
            !dirs.iter().any(|x| x.path == d.to_string_lossy()),
            "unreadable contents are not describable as recovery files"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A1: a staging dir holding ONLY nested/non-regular entries is never
    /// swept (remove_dir refuses non-empty dirs and the scan must not even
    /// attempt it) and is not listed as an empty-file recovery group.
    #[test]
    fn scan_keeps_nested_only_staging_never_listed() {
        let _g = TEST_STORE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let _iso = crate::tailscale::staging_guard::StagingRootGuard::new("scan_nested_only");
        let base = crate::tailscale::staging_root();
        let d = base.join("taildrop-accept-nestedonly");
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("sub")).unwrap();
        std::fs::write(d.join("sub/only-copy.bin"), b"bytes").unwrap();

        let dirs = scan_staging_dirs();
        assert!(
            d.join("sub/only-copy.bin").exists(),
            "nested-only staging must be preserved"
        );
        assert!(
            !dirs.iter().any(|x| x.path == d.to_string_lossy()),
            "nested-only contents are not listed as an empty-file group"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Finding #5: receipts carry optional `receiveId` for 1-to-1 correlation
    /// with frontend receive attempts, omit it when unset, and support
    /// attaching `receiveId` on the CLI ack fast path.
    #[test]
    fn receive_id_serialization_and_fast_path_attachment() {
        let _g = TEST_STORE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        ReceiptStore::reset_for_tests();

        let plain = ReceiptStore::record_saved("plain.txt", "/tmp/plain.txt", 10, None);
        let plain_json = serde_json::to_value(&plain).unwrap();
        assert!(
            plain_json.get("receiveId").is_none(),
            "receiveId must be omitted when unset"
        );

        let correlated = ReceiptStore::record_saved_with_receive_id(
            "corr.txt",
            "/tmp/corr.txt",
            20,
            None,
            Some("recv-42".into()),
        );
        let corr_json = serde_json::to_value(&correlated).unwrap();
        assert_eq!(
            corr_json.get("receiveId").and_then(|v| v.as_str()),
            Some("recv-42")
        );

        let failed = ReceiptStore::record_failed_with_receive_id(
            "bad.txt",
            "boom",
            Recovery::Inbox,
            Some("recv-err-7".into()),
        );
        assert_eq!(failed.receive_id.as_deref(), Some("recv-err-7"));

        // Attach receive_id to `plain` via the ack fast path: seq must advance.
        ReceiptStore::attach_receive_id_to_saved("plain.txt", "/tmp/plain.txt", "recv-ack-9");
        let page = STORE.page(0, 50);
        let updated = page
            .receipts
            .iter()
            .find(|r| r.id == plain.id)
            .expect("plain receipt still present");
        assert_eq!(updated.receive_id.as_deref(), Some("recv-ack-9"));
        assert!(
            updated.seq > plain.seq,
            "attaching receive_id must advance seq so incremental cursors observe it"
        );
    }

    /// Finding #5: `saved_landing_to_ack` must exclude receipts already bound
    /// to a different `receive_id` instead of returning an old file for a new
    /// receive attempt with the same filename.
    #[test]
    fn u1_f5_saved_landing_to_ack_excludes_other_receive_ids() {
        let _g = TEST_STORE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        ReceiptStore::reset_for_tests();
        let dir = std::env::temp_dir().join(format!(
            "taildrop-u1-f5-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let saved = dir.join("report.txt");
        std::fs::write(&saved, b"old attempt").unwrap();

        ReceiptStore::record_saved_with_receive_id(
            "report.txt",
            &saved.to_string_lossy(),
            11,
            None,
            Some("old-attempt".into()),
        );

        // Different receive_id MUST NOT match the old attempt's receipt.
        assert_eq!(
            ReceiptStore::saved_landing_to_ack("report.txt", &dir, Some("new-attempt"), None),
            None,
            "new receive attempt must not acknowledge another attempt's saved receipt"
        );
        // Same receive_id still matches (idempotent retry).
        assert_eq!(
            ReceiptStore::saved_landing_to_ack("report.txt", &dir, Some("old-attempt"), None),
            Some(saved.to_string_lossy().into_owned())
        );
        // Uncorrelated caller (None, None) also must not steal another attempt's receipt.
        assert_eq!(
            ReceiptStore::saved_landing_to_ack("report.txt", &dir, None, None),
            None
        );

        // Holistic #4: an uncorrelated collateral receipt (receive_id=None, landing_id=None)
        // must NEVER satisfy a fresh daemon-listed arrival with the same filename, while an
        // explicit CLI-drained landing_id DOES match only when that landing_id is supplied.
        let collateral = dir.join("b.txt");
        std::fs::write(&collateral, b"old collateral b").unwrap();
        ReceiptStore::record_saved("b.txt", &collateral.to_string_lossy(), 16, None);
        assert_eq!(
            ReceiptStore::saved_landing_to_ack("b.txt", &dir, Some("fresh-daemon-b"), None),
            None,
            "fresh daemon-listed arrival must not acknowledge uncorrelated collateral receipt"
        );

        let drained = dir.join("c.txt");
        std::fs::write(&drained, b"cli drained c").unwrap();
        ReceiptStore::record_saved_with_landing(
            "c.txt",
            &drained.to_string_lossy(),
            13,
            None,
            None,
            Some("land-001".into()),
        );
        assert_eq!(
            ReceiptStore::saved_landing_to_ack("c.txt", &dir, Some("fresh-c"), None),
            None,
            "daemon arrival without landing_id must not match CLI-drained landing"
        );
        assert_eq!(
            ReceiptStore::saved_landing_to_ack("c.txt", &dir, Some("ack-c"), Some("land-001")),
            Some(drained.to_string_lossy().into_owned()),
            "matching landing_id must acknowledge its CLI-drained landing"
        );

        // Holistic #10: paths with apostrophes (e.g. O'Brien) survive both structured and fallback recovery.
        let obrien = r"C:\Users\O'Brien\AppData\Local\Temp\taildrop-accept-1234";
        assert_eq!(
            ReceiptStore::recovery_from_staging(Some(obrien)),
            Recovery::Staging {
                staging_path: obrien.to_string()
            }
        );
        let msg = format!(
            "Failed to move received file(s): boom. The file(s) are preserved for recovery in '{}'",
            obrien
        );
        assert_eq!(
            ReceiptStore::classify_recovery(&msg),
            Recovery::Staging {
                staging_path: obrien.to_string()
            }
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Finding #16 (backend): receipt sequence assignment and broadcast
    /// emission share the same lock so concurrent writers always emit strictly
    /// ascending `seq` values.
    #[test]
    fn u1_f16_receipt_broadcast_matches_monotonic_seq_order() {
        let _g = TEST_STORE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        ReceiptStore::reset_for_tests();
        let mut rx = ReceiptStore::subscribe_global();

        let mut handles = Vec::new();
        for t in 0..4 {
            handles.push(std::thread::spawn(move || {
                for i in 0..10 {
                    let name = format!("f-{t}-{i}.txt");
                    let path = format!("/tmp/{name}");
                    ReceiptStore::record_saved_with_receive_id(&name, &path, 1, None, None);
                    ReceiptStore::attach_receive_id_to_saved(&name, &path, &format!("rid-{t}-{i}"));
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }

        let mut prev_seq = 0u64;
        let mut received = 0usize;
        while let Ok(ev) = rx.try_recv() {
            assert!(
                ev.seq > prev_seq,
                "out-of-order broadcast event: {} after {}",
                ev.seq,
                prev_seq
            );
            prev_seq = ev.seq;
            received += 1;
        }
        assert_eq!(
            received, 80,
            "all 40 saves + 40 attaches must be observed in order"
        );
    }

    /// Bug #6: `scan_staging_dirs` and `validate_staging_path` must reject
    /// symlinks under the staging root so a planted symlink can never escape
    /// into arbitrary user directories.
    #[cfg(unix)]
    #[test]
    fn audit_bug6_scan_and_validate_reject_staging_symlinks() {
        let _g = TEST_STORE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let _iso = crate::tailscale::staging_guard::StagingRootGuard::new("bug6_symlink");
        let base = crate::tailscale::staging_root();

        let victim = std::env::temp_dir().join(format!("taildrop_victim_{}", now_ms()));
        std::fs::create_dir_all(&victim).unwrap();
        std::fs::write(victim.join("secret.key"), b"private").unwrap();

        let evil_link = base.join("taildrop-accept-evil");
        std::os::unix::fs::symlink(&victim, &evil_link).unwrap();

        let dirs = scan_staging_dirs();
        assert!(
            !dirs.iter().any(|d| d.path == evil_link.to_string_lossy()),
            "symlinked staging dir must never be offered by scan_staging_dirs"
        );
        let err = validate_staging_path(&evil_link.to_string_lossy())
            .expect_err("validate_staging_path must reject symlink");
        assert!(
            err.contains("symlink"),
            "expected symlink rejection, got: {err}"
        );
        let _ = std::fs::remove_dir_all(&victim);
    }

    /// Bug #6: `validate_staging_path` must reject currently active staging
    /// directories so recover/discard cannot race an in-flight transfer.
    #[test]
    fn audit_bug6_validate_rejects_active_staging_dir() {
        let _g = TEST_STORE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let _iso = crate::tailscale::staging_guard::StagingRootGuard::new("bug6_active");
        let base = crate::tailscale::staging_root();
        let active = base.join("taildrop-accept-inuse");
        std::fs::create_dir_all(&active).unwrap();

        let guard = crate::tailscale::ActiveStagingGuard::new(&active);
        let err = validate_staging_path(&active.to_string_lossy())
            .expect_err("active staging dir must be rejected");
        assert!(err.contains("currently active"), "unexpected error: {err}");

        drop(guard);
        assert!(
            validate_staging_path(&active.to_string_lossy()).is_ok(),
            "released staging dir must validate cleanly"
        );
    }

    /// Bug #25: `resolve_saved_pending_ack` clears the cleanup warning and
    /// attaches the retry `receive_id` even when the original saved receipt
    /// already carried an earlier `receive_id`; `reconcile_inbox_arrivals` also
    /// clears warnings when a pending ack's inbox item disappears.
    #[test]
    fn audit_bug25_resolve_saved_pending_ack_clears_warning_and_updates_receive_id() {
        let _g = TEST_STORE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        ReceiptStore::reset_for_tests();

        let saved = ReceiptStore::record_saved_with_landing_and_warning(
            "doc.pdf",
            "/save/doc.pdf",
            100,
            None,
            Some("recv-initial".into()),
            Some("inbox-1".into()),
            Some("Saved locally, but Tailscale inbox cleanup failed (will retry): err".into()),
        );
        assert!(saved.error.is_some());

        ReceiptStore::resolve_saved_pending_ack(
            "doc.pdf",
            "/save/doc.pdf",
            Some("recv-retry"),
            Some("inbox-1"),
        );
        let snap = ReceiptStore::snapshot_for_tests();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].error, None, "warning must be cleared on retry");
        assert_eq!(
            snap[0].receive_id.as_deref(),
            Some("recv-retry"),
            "retry receive_id must be reconciled"
        );
        assert!(snap[0].seq > saved.seq, "seq must advance");

        // Also test auto-clearing warning when an authoritative empty poll
        // retires a PendingInboxAck whose DELETE response was lost.
        ReceiptStore::reset_for_tests();
        let mut items = vec![crate::tailscale::IncomingFile {
            name: "gone.bin".into(),
            size: 42,
            peer_name: None,
            landing_id: None,
        }];
        ReceiptStore::reconcile_inbox_arrivals(&mut items);
        let lid = items[0].landing_id.clone().unwrap();
        ReceiptStore::record_pending_inbox_ack(
            "gone.bin",
            42,
            "/save/gone.bin",
            Some("r1".into()),
            Some(lid.clone()),
        );
        ReceiptStore::record_saved_with_landing_and_warning(
            "gone.bin",
            "/save/gone.bin",
            42,
            None,
            Some("r1".into()),
            Some(lid),
            Some("Saved locally, but Tailscale inbox cleanup failed (will retry): lost".into()),
        );
        ReceiptStore::reconcile_inbox_arrivals(&mut []);
        let snap2 = ReceiptStore::snapshot_for_tests();
        assert_eq!(
            snap2[0].error, None,
            "disappeared inbox item must clear stale pending-ack warning"
        );
    }

    /// Bug #27: parent matching strips Windows `\\?\` verbatim prefixes so
    /// canonical and non-canonical Windows save paths still match.
    #[test]
    fn audit_bug27_saved_parent_matches_across_windows_verbatim_prefix() {
        assert!(saved_parent_matches_dir(
            r"\\?\C:\Users\Alice\Downloads\file.txt",
            std::path::Path::new(r"C:\Users\Alice\Downloads"),
        ));
        assert!(saved_parent_matches_dir(
            r"C:\Users\Alice\Downloads\file.txt",
            std::path::Path::new(r"\\?\C:\Users\Alice\Downloads"),
        ));
    }

    /// Bug #28: updating receipts via `attach_receive_id_to_saved_landing` must
    /// never trigger a false `reset: true`, must still prune expired receipts
    /// that were moved behind fresher ones, and must enforce `MAX_RETAINED_RECEIPTS`.
    #[test]
    fn audit_bug28_no_false_reset_prunes_moved_expired_and_caps_memory() {
        let _g = TEST_STORE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        ReceiptStore::reset_for_tests();

        let r1 = ReceiptStore::record_saved("a.txt", "/tmp/a.txt", 1, None);
        let r2 = ReceiptStore::record_saved("b.txt", "/tmp/b.txt", 1, None);
        let r3 = ReceiptStore::record_saved("c.txt", "/tmp/c.txt", 1, None);
        assert_eq!((r1.seq, r2.seq, r3.seq), (1, 2, 3));

        // Update front receipts r1 and r2 -> moved to back with seq 4, 5.
        ReceiptStore::attach_receive_id_to_saved("a.txt", "/tmp/a.txt", "rid-1");
        ReceiptStore::attach_receive_id_to_saved("b.txt", "/tmp/b.txt", "rid-2");

        // Nothing was pruned; client at since_seq=1 must NOT get reset=true!
        let page = page_public(1, 10);
        assert!(
            !page.reset,
            "re-sequencing existing receipts must not trigger false reset"
        );
        let seqs: Vec<u64> = page.receipts.iter().map(|r| r.seq).collect();
        assert_eq!(seqs, vec![3, 4, 5]);

        // Expired receipt moved behind a fresh receipt must still be pruned.
        ReceiptStore::reset_for_tests();
        let now = now_ms();
        ReceiptStore::record_saved_at("almost.txt", "/tmp/almost.txt", now - RETENTION_MS + 100);
        ReceiptStore::record_saved("fresh.txt", "/tmp/fresh.txt", 1, None);
        ReceiptStore::attach_receive_id_to_saved("almost.txt", "/tmp/almost.txt", "rid-old");
        // Manually backdate the moved entry past RETENTION_MS and verify retain prunes it.
        {
            let mut inner = STORE.inner.lock().unwrap_or_else(|p| p.into_inner());
            inner.receipts.back_mut().unwrap().timestamp = now - RETENTION_MS - 10_000;
        }
        let page = page_public(0, 10);
        assert_eq!(page.receipts.len(), 1);
        assert_eq!(
            page.receipts[0].filename, "fresh.txt",
            "expired receipt moved behind fresh entry must be pruned"
        );

        // Hard capacity cap prevents unbounded memory growth.
        ReceiptStore::reset_for_tests();
        for i in 0..(MAX_RETAINED_RECEIPTS + 50) {
            ReceiptStore::record_saved(&format!("f-{i}.txt"), "/tmp/f.txt", 1, None);
        }
        let snap = ReceiptStore::snapshot_for_tests();
        assert_eq!(
            snap.len(),
            MAX_RETAINED_RECEIPTS,
            "store must enforce MAX_RETAINED_RECEIPTS cap"
        );
        let stale_page = page_public(10, 10);
        assert!(
            stale_page.reset,
            "cursor predating capacity-evicted receipts must signal reset"
        );
    }

    #[test]
    fn state_db_wal_crash_reopen_preserves_receipts_cursors_and_pending_acks() {
        let _g = TEST_STORE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        ReceiptStore::reset_for_tests();

        let nonce: u64 = rand::Rng::random(&mut rand::rng());
        let dir = std::env::temp_dir().join(format!(
            "taildrop-receipts-wal-{}-{nonce:016x}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("state.db");
        let saved_file = dir.join("invoice.pdf");
        std::fs::write(&saved_file, b"pdf-bytes").unwrap();

        {
            let db = Arc::new(StateDb::open_at(&db_path).unwrap());
            assert_eq!(db.journal_mode().unwrap().to_ascii_lowercase(), "wal");
            ReceiptStore::hydrate_from_db(Arc::clone(&db));

            // Record two expired receipts (seq 1 and seq 2) so highest_pruned_seq == 2
            // advances in WAL, making a client cursor at since_seq=1 stale (reset=true).
            let now = now_ms();
            let expired1 = ReceiptStore::record_saved_at(
                "expired1.txt",
                "/tmp/expired1.txt",
                now.saturating_sub(RETENTION_MS + 10_000),
            );
            let expired2 = ReceiptStore::record_saved_at(
                "expired2.txt",
                "/tmp/expired2.txt",
                now.saturating_sub(RETENTION_MS + 9_000),
            );
            assert_eq!((expired1.seq, expired2.seq), (1, 2));

            // Record a live saved receipt with warning + a failed receipt with Recovery::Staging.
            let saved = ReceiptStore::record_saved_with_landing_and_warning(
                "invoice.pdf",
                &saved_file.to_string_lossy(),
                9,
                Some("laptop".into()),
                Some("recv-100".into()),
                Some("inbox-arrival-1".into()),
                Some("cleanup pending".into()),
            );
            assert_eq!(saved.seq, 3);

            let failed = ReceiptStore::record_failed_with_landing(
                "broken.bin",
                "disk full",
                Recovery::Staging {
                    staging_path: "/tmp/taildrop-accept-xyz".into(),
                },
                Some("recv-101".into()),
                Some("inbox-arrival-2".into()),
            );
            assert_eq!(failed.seq, 4);

            // Persist a PendingInboxAck whose daemon DELETE has not yet succeeded.
            ReceiptStore::record_pending_inbox_ack(
                "invoice.pdf",
                9,
                &saved_file.to_string_lossy(),
                Some("recv-100".into()),
                Some("inbox-arrival-1".into()),
            );
            // Drop DB without manual checkpoint to simulate abrupt crash.
        }

        // Wipe RAM completely to simulate fresh process relaunch.
        ReceiptStore::reset_for_tests();
        assert!(ReceiptStore::snapshot_for_tests().is_empty());
        assert!(ReceiptStore::pending_inbox_acks_for_tests().is_empty());

        // Reopen WAL DB and hydrate.
        let reopened = Arc::new(StateDb::open_at(&db_path).unwrap());
        ReceiptStore::hydrate_from_db(Arc::clone(&reopened));

        let page_stale = page_public(1, 10);
        assert!(
            page_stale.reset,
            "highest_pruned_seq must survive crash/reopen and trigger reset for stale cursors"
        );
        assert_eq!(page_stale.receipts.len(), 2);
        assert_eq!(page_stale.receipts[0].filename, "invoice.pdf");
        assert_eq!(page_stale.receipts[0].status, "saved");
        assert_eq!(
            page_stale.receipts[0].landing_id.as_deref(),
            Some("inbox-arrival-1")
        );
        assert_eq!(page_stale.receipts[1].filename, "broken.bin");
        assert_eq!(
            page_stale.receipts[1].recovery,
            Some(Recovery::Staging {
                staging_path: "/tmp/taildrop-accept-xyz".into()
            })
        );

        // PendingInboxAck MUST survive crash/reopen and keep its exact arrival_id.
        let ack = ReceiptStore::find_pending_inbox_ack("invoice.pdf", Some("inbox-arrival-1"))
            .expect("PendingInboxAck must survive crash and relaunch");
        assert_eq!(ack.saved_path, saved_file.to_string_lossy());
        assert_eq!(ack.size, 9);

        // Next poll listing the still-present inbox item must preserve arrival_id (no duplicate download).
        let mut live_items = vec![crate::tailscale::IncomingFile {
            name: "invoice.pdf".into(),
            size: 9,
            peer_name: Some("laptop".into()),
            landing_id: None,
        }];
        ReceiptStore::reconcile_inbox_arrivals(&mut live_items);
        assert_eq!(
            live_items[0].landing_id.as_deref(),
            Some("inbox-arrival-1"),
            "reconcile after relaunch must bind the inbox item to the persisted pending ack"
        );

        // Next seq continues strictly monotonically past persisted max seq (4).
        let next = ReceiptStore::record_saved("after.txt", "/tmp/after.txt", 1, None);
        assert!(
            next.seq > 4,
            "next seq must advance monotonically after reopen"
        );

        // Clearing PendingInboxAck removes it durably from SQLite so a second restart won't revive it.
        ReceiptStore::clear_pending_inbox_ack(
            "invoice.pdf",
            &saved_file.to_string_lossy(),
            Some("inbox-arrival-1"),
        );
        ReceiptStore::reset_for_tests();
        let reopened2 = Arc::new(StateDb::open_at(&db_path).unwrap());
        ReceiptStore::hydrate_from_db(reopened2);
        assert!(
            ReceiptStore::pending_inbox_acks_for_tests().is_empty(),
            "cleared PendingInboxAck must stay cleared across restart"
        );

        ReceiptStore::reset_for_tests();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn multi_root_staging_scan_and_validation_discovers_legacy_root() {
        let _g = TEST_STORE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let nonce: u64 = rand::Rng::random(&mut rand::rng());
        let base = std::env::temp_dir().join(format!(
            "taildrop-legacy-roots-{}-{nonce:016x}",
            std::process::id()
        ));
        let primary = base.join("primary");
        let legacy = base.join("legacy-temp");
        let primary_stage = primary.join("taildrop-accept-primary1");
        let legacy_stage = legacy.join("taildrop-accept-legacy1");
        std::fs::create_dir_all(&primary_stage).unwrap();
        std::fs::create_dir_all(&legacy_stage).unwrap();
        std::fs::write(primary_stage.join("new.bin"), b"1234").unwrap();
        std::fs::write(legacy_stage.join("old.bin"), b"56789").unwrap();

        let roots = vec![primary.clone(), legacy.clone(), legacy.clone()];
        let found = scan_staging_dirs_in_roots(&roots);
        assert_eq!(
            found.len(),
            2,
            "must discover both primary and legacy roots without dupes"
        );
        assert!(found
            .iter()
            .any(|d| d.path == primary_stage.to_string_lossy()));
        assert!(found
            .iter()
            .any(|d| d.path == legacy_stage.to_string_lossy()));

        assert!(
            validate_staging_path_in_roots(&legacy_stage.to_string_lossy(), &roots).is_ok(),
            "legacy staging dir must validate for recovery/discard"
        );
        assert!(
            validate_staging_path_in_roots(
                &base.join("taildrop-accept-outside").to_string_lossy(),
                &roots
            )
            .is_err(),
            "dir outside configured roots must still be rejected"
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
