pub mod browser;
mod debug_log;
mod receipts;
pub mod state_db;
mod tailscale;

pub use tailscale::send_file_to_peer;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime};

use tauri::{Emitter, Manager};

/// Snapshot emitted via `update-drain-status` and returned by
/// `get_update_drain_status` so the frontend can show live active work count
/// while draining before applying an update or relaunching (Finding #3).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateDrainStatus {
    pub draining: bool,
    pub active_count: usize,
}

const UPDATE_DRAIN_STATUS_EVENT: &str = "update-drain-status";
const UPDATE_DRAIN_REFUSED_MSG: &str =
    "App update in progress — wait for update or cancel before starting new transfers";

#[derive(Default)]
struct DrainGateState {
    draining: bool,
    drain_gen: u64,
    active: usize,
}

/// Process-wide admission & drain gate for update installation / relaunch
/// (Finding #3). Every transfer, receive, staging recovery/discard, and browser
/// copy/mutation entry point acquires a [`DrainPermit`] before mutating state
/// or starting work. `begin_drain` closes admission and awaits `active == 0`
/// (with cancellation via `cancel_drain`).
pub struct UpdateDrainGate {
    state: Mutex<DrainGateState>,
    notify: tokio::sync::Notify,
}

/// RAII permit representing one in-flight backend operation or queued/running
/// browser copy job. Dropping it unconditionally decrements `active` and wakes
/// any waiting update drain.
pub struct DrainPermit {
    gate: Arc<UpdateDrainGate>,
}

impl Drop for DrainPermit {
    fn drop(&mut self) {
        let mut st = self.gate.state.lock().unwrap_or_else(|p| p.into_inner());
        st.active = st.active.saturating_sub(1);
        drop(st);
        self.gate.notify.notify_waiters();
    }
}

impl UpdateDrainGate {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(DrainGateState::default()),
            notify: tokio::sync::Notify::new(),
        })
    }

    pub fn try_admit(self: &Arc<Self>) -> Result<DrainPermit, String> {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if st.draining {
            return Err(UPDATE_DRAIN_REFUSED_MSG.to_string());
        }
        st.active = st.active.saturating_add(1);
        Ok(DrainPermit {
            gate: Arc::clone(self),
        })
    }

    pub fn status(&self) -> UpdateDrainStatus {
        let st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        UpdateDrainStatus {
            draining: st.draining,
            active_count: st.active,
        }
    }

    /// Close admission for new work and wait until all active permits drop to 0.
    /// Returns `true` when drained cleanly (`draining` remains `true` so no new
    /// work starts before `update.install()` / `relaunch()`), or `false` if
    /// cancelled/superseded by [`Self::cancel_drain`] or a newer `begin_drain`.
    pub async fn begin_drain(&self, mut on_progress: impl FnMut(UpdateDrainStatus)) -> bool {
        let (my_gen, mut last_active) = {
            let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
            st.draining = true;
            st.drain_gen = st.drain_gen.wrapping_add(1);
            let gen = st.drain_gen;
            let active = st.active;
            (gen, active)
        };
        // Wake any superseded `begin_drain` waiter so it observes the bumped
        // `drain_gen` and exits promptly instead of remaining parked.
        self.notify.notify_waiters();
        on_progress(UpdateDrainStatus {
            draining: true,
            active_count: last_active,
        });
        loop {
            // Pin and register the waiter BEFORE locking `self.state` so any
            // `DrainPermit::drop`, `cancel_drain`, or superseding `begin_drain`
            // occurring after releasing the mutex (including during synchronous
            // `on_progress` IPC) cannot lose its wakeup.
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let active = {
                let st = self.state.lock().unwrap_or_else(|p| p.into_inner());
                if !st.draining || st.drain_gen != my_gen {
                    return false;
                }
                st.active
            };
            if active != last_active {
                last_active = active;
                on_progress(UpdateDrainStatus {
                    draining: true,
                    active_count: active,
                });
            }
            if active == 0 {
                return true;
            }
            notified.await;
        }
    }

    /// Cancel an active or completed drain and re-open admission for new work.
    pub fn cancel_drain(&self) -> UpdateDrainStatus {
        let status = {
            let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
            st.draining = false;
            st.drain_gen = st.drain_gen.wrapping_add(1);
            UpdateDrainStatus {
                draining: false,
                active_count: st.active,
            }
        };
        self.notify.notify_waiters();
        status
    }
}

static UPDATE_DRAIN_GATE: LazyLock<Arc<UpdateDrainGate>> = LazyLock::new(UpdateDrainGate::new);

pub(crate) fn update_drain_gate() -> &'static Arc<UpdateDrainGate> {
    &UPDATE_DRAIN_GATE
}

#[tauri::command]
async fn begin_update_drain(app: tauri::AppHandle) -> Result<bool, String> {
    let drained = update_drain_gate()
        .begin_drain(|status| {
            let _ = app.emit(UPDATE_DRAIN_STATUS_EVENT, &status);
        })
        .await;
    Ok(drained)
}

#[tauri::command]
fn cancel_update_drain(app: tauri::AppHandle) -> UpdateDrainStatus {
    let status = update_drain_gate().cancel_drain();
    let _ = app.emit(UPDATE_DRAIN_STATUS_EVENT, &status);
    status
}

#[tauri::command]
fn get_update_drain_status() -> UpdateDrainStatus {
    update_drain_gate().status()
}

/// Shared receive settings: written by the `set_receive_settings` IPC
/// command, read by the background receive task on every iteration.
struct ReceiveSettings {
    save_dir: String,
    /// When true, `receive_loop` auto-accepts incoming Taildrop files directly
    /// in Rust (serialized via `ACCEPT_SERIALIZER` and deduplicated against
    /// `PendingInboxAck` so minimized/suspended WKWebView never stalls receives).
    auto_accept: bool,
    /// Finding #17: explicit validation error when the latest configured
    /// `save_dir` failed validation. While `Some(err)`, destructive receives,
    /// catch-up polls, and staging recovery MUST refuse to run instead of
    /// silently creating or draining into a rejected path.
    validation_error: Option<String>,
    /// Audit Bug #6: monotonic generation incremented ONLY when a settings
    /// snapshot is actually committed under the write lock (distinct from the
    /// request-admission counter `SETTINGS_REVISION`). `revalidate_shared_save_dir`
    /// compares this generation so a pending settings request that commits
    /// mid-revalidation cannot be clobbered or shadowed by an older snapshot.
    committed_generation: u64,
}

impl ReceiveSettings {
    fn new(save_dir: String, auto_accept: bool, validation_error: Option<String>) -> Self {
        Self {
            save_dir,
            auto_accept,
            validation_error,
            committed_generation: 0,
        }
    }

    fn commit_validated(
        &mut self,
        raw_dir: &str,
        auto_accept: bool,
        validation: &Result<String, String>,
    ) {
        match validation {
            Ok(canonical) => {
                self.save_dir = canonical.clone();
                self.validation_error = None;
            }
            Err(err) => {
                self.save_dir = raw_dir.to_string();
                self.validation_error = Some(err.clone());
            }
        }
        self.auto_accept = auto_accept;
        self.committed_generation = self.committed_generation.wrapping_add(1);
    }
}

type SharedReceiveSettings = RwLock<ReceiveSettings>;

/// TD-03: the receive loop must not run a single destructive iteration until
/// the frontend has hydrated persisted settings and pushed them via
/// `set_receive_settings`. The initial `ReceiveSettings` holds the *default*
/// download directory; on CLI-fallback platforms `fetch_incoming_files` IS
/// the download, so an ungated first poll can drain pending inbox files into
/// Downloads before the user's persisted custom destination arrives over
/// IPC. Set once, never cleared.
static RECEIVE_READY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Shared flag tracking whether an `incoming-files-error` event has been
/// emitted by either `set_receive_settings` or `receive_loop`. Ensures that
/// fixing an invalid `save_dir` always causes the next healthy poll to emit
/// `incoming-files-changed` (even when the inbox list is unchanged/empty) so
/// the frontend clears `pollError` cleanly.
static INCOMING_ERROR_EMITTED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Wakes `receive_loop` immediately from its idle sleep when settings recover
/// from an error state so `pollError` clears promptly without waiting 8s.
static RECEIVE_WAKE: LazyLock<tokio::sync::Notify> = LazyLock::new(tokio::sync::Notify::new);

/// Idle interval for the background receive loop when nothing changed.
const RECEIVE_IDLE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(8);
/// Interval used for a few iterations after the incoming list changed, so an
/// active transfer burst is picked up quickly (mirrors the old frontend poll).
const RECEIVE_ACTIVE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);
/// How many iterations stay fast after a change.
const RECEIVE_FAST_ITERATIONS: u32 = 5;
/// Consecutive fetch failures before `incoming-files-error` is emitted — a
/// dead daemon must not masquerade as "no incoming files".
const RECEIVE_FAILURE_THRESHOLD: u32 = 3;

/// Maximum automatic attempts for outbound Taildrop sends (1 initial + 2 retries).
const SEND_MAX_ATTEMPTS: u32 = 3;
/// Base backoff delays (ms) for transient outbound Taildrop send retries.
const SEND_RETRY_BASE_DELAYS_MS: [u64; 2] = [1_500, 4_000];
/// Bounded backoff schedule (s) for transient Rust-side auto-accept retries.
const AUTO_ACCEPT_BACKOFF_SECS: [u64; 3] = [5, 15, 45];
/// Wall-clock vs monotonic jump threshold indicating OS sleep/wake (>10s).
const SLEEP_JUMP_THRESHOLD: Duration = Duration::from_secs(10);

/// Thread-safe registry of active cooperative cancellation tokens keyed by ID
/// (`transfer_id` for sends, `receive_id` for accepts). Uses `Arc::ptr_eq` on
/// unregister so a superseded attempt settling late can never remove a newer
/// retry registered under the same ID.
pub(crate) struct CancelTokenRegistry {
    tokens: Mutex<HashMap<String, Arc<AtomicBool>>>,
}

impl CancelTokenRegistry {
    pub(crate) fn new() -> Self {
        Self {
            tokens: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn register(&self, id: &str) -> Arc<AtomicBool> {
        let token = Arc::new(AtomicBool::new(false));
        let mut map = self.tokens.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(prev) = map.insert(id.to_string(), Arc::clone(&token)) {
            prev.store(true, Ordering::SeqCst);
        }
        token
    }

    pub(crate) fn cancel(&self, id: &str) -> bool {
        let map = self.tokens.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(token) = map.get(id) {
            token.store(true, Ordering::SeqCst);
            true
        } else {
            false
        }
    }

    pub(crate) fn unregister(&self, id: &str, token: &Arc<AtomicBool>) {
        let mut map = self.tokens.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(current) = map.get(id) {
            if Arc::ptr_eq(current, token) {
                map.remove(id);
            }
        }
    }

    pub(crate) fn cancel_all(&self) -> usize {
        let map = self.tokens.lock().unwrap_or_else(|p| p.into_inner());
        for token in map.values() {
            token.store(true, Ordering::SeqCst);
        }
        map.len()
    }

    #[cfg(test)]
    pub(crate) fn active_count(&self) -> usize {
        self.tokens.lock().unwrap_or_else(|p| p.into_inner()).len()
    }
}

struct CancelTokenGuard<'a> {
    registry: &'a CancelTokenRegistry,
    id: String,
    token: Arc<AtomicBool>,
}

impl<'a> CancelTokenGuard<'a> {
    fn register(registry: &'a CancelTokenRegistry, id: String) -> Self {
        let token = registry.register(&id);
        Self {
            registry,
            id,
            token,
        }
    }

    fn token(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.token)
    }
}

impl Drop for CancelTokenGuard<'_> {
    fn drop(&mut self) {
        self.registry.unregister(&self.id, &self.token);
    }
}

static SEND_REGISTRY: LazyLock<CancelTokenRegistry> = LazyLock::new(CancelTokenRegistry::new);
static ACCEPT_REGISTRY: LazyLock<CancelTokenRegistry> = LazyLock::new(CancelTokenRegistry::new);

/// Jittered backoff delay in ms for outbound Taildrop send retries.
fn send_retry_backoff_ms(retry_index: u32, jitter_unit: f64) -> u64 {
    let idx = (retry_index as usize).min(SEND_RETRY_BASE_DELAYS_MS.len() - 1);
    let base = SEND_RETRY_BASE_DELAYS_MS[idx] as f64;
    let factor = 0.8 + jitter_unit.clamp(0.0, 1.0) * 0.4;
    (base * factor).round().max(250.0) as u64
}

/// Sleep up to `total` while polling `cancel` every 50ms so cancellation
/// interrupts retry backoff promptly. Returns `true` if cancelled.
async fn sleep_cancellable(total: Duration, cancel: &AtomicBool) -> bool {
    let deadline = Instant::now() + total;
    loop {
        if cancel.load(Ordering::SeqCst) {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        let step = (deadline - now).min(Duration::from_millis(50));
        tokio::time::sleep(step).await;
    }
}

/// Core retry loop for outbound Taildrop sends (injectable for deterministic tests).
async fn send_file_with_retries_core<F, Fut>(
    cancel: Arc<AtomicBool>,
    max_attempts: u32,
    mut delay_fn: impl FnMut(u32) -> Duration,
    mut on_retry: impl FnMut(u32, i64, &str),
    mut attempt_fn: F,
) -> Result<String, String>
where
    F: FnMut(u32, Arc<AtomicBool>) -> Fut,
    Fut: std::future::Future<Output = Result<String, String>>,
{
    let attempts = max_attempts.max(1);
    for attempt in 1..=attempts {
        if cancel.load(Ordering::SeqCst) {
            return Err("Transfer cancelled".to_string());
        }
        match attempt_fn(attempt, Arc::clone(&cancel)).await {
            Ok(msg) => return Ok(msg),
            Err(err) => {
                if cancel.load(Ordering::SeqCst) {
                    return Err("Transfer cancelled".to_string());
                }
                if attempt < attempts && tailscale::is_transient_taildrop_error(&err) {
                    let delay = delay_fn(attempt - 1);
                    let next_retry_at_ms =
                        state_db::now_ms().saturating_add(delay.as_millis() as i64);
                    on_retry(attempt, next_retry_at_ms, &err);
                    if sleep_cancellable(delay, &cancel).await {
                        return Err("Transfer cancelled".to_string());
                    }
                    continue;
                }
                return Err(err);
            }
        }
    }
    Err("Transfer failed".to_string())
}

struct TaildropSendJobUpdate<'a> {
    id: &'a str,
    peer_id: &'a str,
    peer_name: &'a str,
    file_path: &'a str,
    status: &'a str,
    attempt: u32,
    next_retry_at_ms: Option<i64>,
    bytes_done: u64,
    bytes_total: u64,
    error: Option<&'a str>,
    created_at_ms: i64,
}

fn persist_taildrop_send_row(update: TaildropSendJobUpdate<'_>) {
    let Some(db) = state_db::global_state_db() else {
        return;
    };
    let request_json = serde_json::json!({
        "peerId": update.peer_id,
        "peerName": update.peer_name,
        "filePath": update.file_path,
    })
    .to_string();
    let row = state_db::TransferJobRow {
        id: update.id.to_string(),
        kind: state_db::JOB_KIND_TAILDROP_SEND.to_string(),
        request_json,
        status: update.status.to_string(),
        attempt: update.attempt,
        max_attempts: SEND_MAX_ATTEMPTS,
        next_retry_at_ms: update.next_retry_at_ms,
        bytes_done: update.bytes_done,
        bytes_total: update.bytes_total,
        resumed_bytes: 0,
        stage_tag: None,
        destination_changed: update.status == state_db::JOB_STATUS_DONE,
        verified: (update.status == state_db::JOB_STATUS_DONE)
            .then(|| state_db::VERIFIED_TRANSPORT_ONLY.to_string()),
        error: update.error.map(|s| s.to_string()),
        error_kind: None,
        created_at_ms: update.created_at_ms,
        updated_at_ms: state_db::now_ms(),
    };
    if let Err(e) = db.upsert_job(&row) {
        log::debug!(
            "send_file: failed to persist send job {} in state_db: {e}",
            update.id
        );
    }
}

#[tauri::command]
fn cancel_send(transfer_id: String) -> bool {
    SEND_REGISTRY.cancel(&transfer_id)
}

#[tauri::command]
fn cancel_accept(receive_id: String) -> bool {
    ACCEPT_REGISTRY.cancel(&receive_id)
}

#[tauri::command]
async fn get_tailscale_status() -> Result<Vec<tailscale::Peer>, String> {
    log::debug!("get_tailscale_status: invoking fetch_status...");
    match tailscale::fetch_status().await {
        Ok(peers) => {
            log::info!(
                "get_tailscale_status: OK — {} peers (self={}, online={})",
                peers.len(),
                peers.iter().filter(|p| p.is_self).count(),
                peers.iter().filter(|p| p.online && !p.is_self).count()
            );
            Ok(peers)
        }
        Err(e) => {
            log::error!("get_tailscale_status: ERROR — {}", e);
            Err(e)
        }
    }
}

#[tauri::command]
async fn send_file(
    app: tauri::AppHandle,
    peer_id: String,
    peer_name: String,
    file_path: String,
    transfer_id: Option<String>,
) -> Result<String, String> {
    let _drain_permit = update_drain_gate().try_admit()?;
    let tid = transfer_id
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("send-{}", timestamp_probe_tag()));
    let guard = CancelTokenGuard::register(&SEND_REGISTRY, tid.clone());
    let cancel = guard.token();
    let created_at_ms = state_db::now_ms();
    let known_total = tokio::fs::metadata(&file_path)
        .await
        .map(|m| m.len())
        .unwrap_or(0);
    let last_total = Arc::new(std::sync::atomic::AtomicU64::new(known_total));

    persist_taildrop_send_row(TaildropSendJobUpdate {
        id: &tid,
        peer_id: &peer_id,
        peer_name: &peer_name,
        file_path: &file_path,
        status: state_db::JOB_STATUS_RUNNING,
        attempt: 1,
        next_retry_at_ms: None,
        bytes_done: 0,
        bytes_total: known_total,
        error: None,
        created_at_ms,
    });

    let last_attempt = Arc::new(std::sync::atomic::AtomicU32::new(1));
    let res = send_file_with_retries_core(
        Arc::clone(&cancel),
        SEND_MAX_ATTEMPTS,
        |retry_idx| {
            let jitter: f64 = rand::Rng::random::<f64>(&mut rand::rng());
            Duration::from_millis(send_retry_backoff_ms(retry_idx, jitter))
        },
        |attempt, next_retry_at_ms, err| {
            log::warn!(
                "send_file: transient failure on attempt {attempt}/{SEND_MAX_ATTEMPTS} for {tid}: {err} — retrying"
            );
            persist_taildrop_send_row(TaildropSendJobUpdate {
                id: &tid,
                peer_id: &peer_id,
                peer_name: &peer_name,
                file_path: &file_path,
                status: state_db::JOB_STATUS_WAITING_RETRY,
                attempt,
                next_retry_at_ms: Some(next_retry_at_ms),
                bytes_done: 0,
                bytes_total: last_total.load(Ordering::Relaxed),
                error: Some(err),
                created_at_ms,
            });
        },
        |attempt, attempt_cancel| {
            last_attempt.store(attempt, Ordering::Relaxed);
            let app = app.clone();
            let tid = tid.clone();
            let peer_id = peer_id.clone();
            let peer_name = peer_name.clone();
            let file_path = file_path.clone();
            let last_total = Arc::clone(&last_total);
            async move {
                let last_emit = Arc::new(Mutex::new((Instant::now() - Duration::from_secs(1), 0u8)));
                let cb_app = app.clone();
                let cb_tid = tid.clone();
                let cb_cancel = Arc::clone(&attempt_cancel);
                let cb_total = Arc::clone(&last_total);
                let on_progress: tailscale::SendProgressCallback =
                    Arc::new(move |bytes_sent: u64, total_bytes: u64| {
                        if cb_cancel.load(Ordering::Relaxed) {
                            return;
                        }
                        if total_bytes > 0 {
                            cb_total.store(total_bytes, Ordering::Relaxed);
                        }
                        let pct: u8 = bytes_sent
                            .min(total_bytes)
                            .saturating_mul(100)
                            .checked_div(total_bytes)
                            .map_or(100, |p| p.min(100)) as u8;
                        let should_emit = {
                            let mut st = last_emit.lock().unwrap_or_else(|p| p.into_inner());
                            let now = Instant::now();
                            if pct == 100
                                || pct != st.1 && now.duration_since(st.0) >= Duration::from_millis(80)
                                || now.duration_since(st.0) >= Duration::from_millis(250)
                            {
                                *st = (now, pct);
                                true
                            } else {
                                false
                            }
                        };
                        if should_emit {
                            let _ = cb_app.emit(
                                "send-progress",
                                serde_json::json!({
                                    "transferId": cb_tid,
                                    "bytesSent": bytes_sent,
                                    "totalBytes": total_bytes,
                                    "progress": pct,
                                }),
                            );
                        }
                    });
                tailscale::send_file_to_peer_with_progress(
                    &peer_id,
                    &peer_name,
                    &file_path,
                    Some(attempt_cancel),
                    Some(on_progress),
                )
                .await
            }
        },
    )
    .await;

    let final_total = last_total.load(Ordering::Relaxed);
    let final_attempt = last_attempt.load(Ordering::Relaxed);
    match &res {
        Ok(_) => {
            let _ = app.emit(
                "send-progress",
                serde_json::json!({
                    "transferId": tid,
                    "bytesSent": final_total,
                    "totalBytes": final_total,
                    "progress": 100u8,
                }),
            );
            persist_taildrop_send_row(TaildropSendJobUpdate {
                id: &tid,
                peer_id: &peer_id,
                peer_name: &peer_name,
                file_path: &file_path,
                status: state_db::JOB_STATUS_DONE,
                attempt: final_attempt,
                next_retry_at_ms: None,
                bytes_done: final_total,
                bytes_total: final_total,
                error: None,
                created_at_ms,
            });
        }
        Err(err) => {
            let status = if cancel.load(Ordering::SeqCst) {
                state_db::JOB_STATUS_CANCELLED
            } else {
                state_db::JOB_STATUS_FAILED
            };
            persist_taildrop_send_row(TaildropSendJobUpdate {
                id: &tid,
                peer_id: &peer_id,
                peer_name: &peer_name,
                file_path: &file_path,
                status,
                attempt: final_attempt,
                next_retry_at_ms: None,
                bytes_done: 0,
                bytes_total: final_total,
                error: Some(err),
                created_at_ms,
            });
        }
    }
    res
}

/// Resolve and validate a save directory before any receive/drain/accept/recovery
/// entry point executes (Finding #17 & Holistic Finding #8). Always revalidates
/// the configured path so a temporarily disconnected external volume recovers
/// automatically when reconnected, without creating missing directories.
async fn require_valid_save_dir(
    save_dir: &str,
    _cached_error: Option<&str>,
) -> Result<String, String> {
    validate_save_dir_path(save_dir).await
}

/// Revalidate the current shared receive save directory for the background
/// poll loop without creating/deleting `.taildrop-write-probe-*` files on every
/// tick: when the stored save directory is already validated healthy
/// (`validation_error.is_none()`), performs a read-only `is_dir()` +
/// canonicalization check; only runs the write-probe when recovering from a
/// prior `validation_error` (e.g. a remounted drive or restored permissions).
async fn revalidate_shared_save_dir_for_poll(
    state: &SharedReceiveSettings,
) -> Result<String, String> {
    const MAX_RETRIES: usize = 8;
    for _ in 0..MAX_RETRIES {
        let (raw_save_dir, had_error, snapshot_gen) = {
            let settings = state
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (
                settings.save_dir.clone(),
                settings.validation_error.is_some(),
                settings.committed_generation,
            )
        };
        let result = if had_error {
            validate_save_dir_path(&raw_save_dir).await
        } else {
            validate_save_dir_path_readonly(&raw_save_dir).await
        };
        let mut settings = state
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if settings.committed_generation == snapshot_gen {
            match &result {
                Ok(canonical) => {
                    settings.save_dir = canonical.clone();
                    settings.validation_error = None;
                }
                Err(err) => {
                    settings.validation_error = Some(err.clone());
                }
            }
            return result;
        }
    }
    Err("Receive settings changed concurrently during validation; please retry".to_string())
}

/// Revalidate the current shared receive save directory and update
/// `SharedReceiveSettings` (`validation_error` + canonical `save_dir`) ONLY if
/// `committed_generation` has not changed since the read snapshot (Audit Bug #6).
/// If a newer settings snapshot commits while async validation is in flight,
/// retries against the newly committed snapshot instead of returning or storing
/// the stale directory.
async fn revalidate_shared_save_dir(state: &SharedReceiveSettings) -> Result<String, String> {
    revalidate_shared_save_dir_with_validator(state, |dir| async move {
        validate_save_dir_path(&dir).await
    })
    .await
}

async fn revalidate_shared_save_dir_with_validator<F, Fut>(
    state: &SharedReceiveSettings,
    mut validate: F,
) -> Result<String, String>
where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = Result<String, String>>,
{
    const MAX_RETRIES: usize = 8;
    for _ in 0..MAX_RETRIES {
        let (raw_save_dir, snapshot_gen) = {
            let settings = state
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (settings.save_dir.clone(), settings.committed_generation)
        };
        let result = validate(raw_save_dir).await;
        let mut settings = state
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if settings.committed_generation == snapshot_gen {
            match &result {
                Ok(canonical) => {
                    settings.save_dir = canonical.clone();
                    settings.validation_error = None;
                }
                Err(err) => {
                    settings.validation_error = Some(err.clone());
                }
            }
            return result;
        }
        // A newer settings snapshot committed while we validated the older one;
        // drop the stale validation result and retry against the current snapshot.
    }
    Err("Receive settings changed concurrently during validation; please retry".to_string())
}

#[tauri::command]
async fn get_incoming_files(save_dir: String) -> Result<Vec<tailscale::IncomingFile>, String> {
    let _drain_permit = update_drain_gate().try_admit()?;
    let dir = require_valid_save_dir(&save_dir, None).await?;
    tailscale::fetch_incoming_files(&dir).await
}

#[tauri::command]
async fn accept_file(
    name: String,
    save_dir: String,
    receive_id: Option<String>,
    landing_id: Option<String>,
) -> Result<String, String> {
    let _drain_permit = update_drain_gate().try_admit()?;
    let reg_id = receive_id
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| format!("accept-{}", timestamp_probe_tag()));
    let guard = CancelTokenGuard::register(&ACCEPT_REGISTRY, reg_id);
    let cancel = guard.token();
    if cancel.load(Ordering::SeqCst) {
        return Err("Receive cancelled".to_string());
    }
    let dir = require_valid_save_dir(&save_dir, None)
        .await
        .map_err(|message| {
            tailscale::record_inbox_receive_error(
                &name,
                message,
                receive_id.as_deref(),
                landing_id.as_deref(),
            )
        })?;
    if cancel.load(Ordering::SeqCst) {
        return Err("Receive cancelled".to_string());
    }
    tailscale::accept_incoming_file_with_ids(
        &name,
        &dir,
        receive_id.as_deref(),
        landing_id.as_deref(),
    )
    .await
}

#[tauri::command]
fn get_default_download_dir() -> String {
    default_download_dir().to_string_lossy().to_string()
}

/// Default save directory: the OS download dir, falling back to the home
/// directory, then the working directory.
fn default_download_dir() -> std::path::PathBuf {
    dirs::download_dir()
        .unwrap_or_else(|| dirs::home_dir().unwrap_or_else(|| std::path::PathBuf::from(".")))
}

/// Resolve the effective save directory: the given directory, or the default
/// download dir when empty (same fallback the accept/poll commands use).
fn effective_save_dir(save_dir: &str) -> std::path::PathBuf {
    let save_dir = save_dir.trim();
    if save_dir.is_empty() {
        default_download_dir()
    } else {
        std::path::PathBuf::from(save_dir)
    }
}

/// Validate the save directory before it is used: must be absolute, must
/// already exist (accept creates missing dirs on demand — validation is the
/// UI's early warning, not a mutation), and must be writable. Returns the
/// canonical path on success so callers can normalize what they display.
#[tauri::command]
async fn validate_save_dir(save_dir: String) -> Result<String, String> {
    validate_save_dir_path(&save_dir).await
}

/// Strip Windows `\\?\` (and `\\?\UNC\`) verbatim prefixes returned by
/// `canonicalize` when the simplified path fits within legacy Win32 `MAX_PATH`
/// and has no trailing space/dot path components (matching `dunce::simplified`
/// without extra crate dependencies).
pub(crate) fn simplify_windows_verbatim_str(s: &str) -> String {
    let stripped = if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{}", rest)
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        let bytes = rest.as_bytes();
        if bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes[2] == b'\\' || bytes[2] == b'/')
        {
            rest.to_string()
        } else {
            return s.to_string();
        }
    } else {
        return s.to_string();
    };
    if stripped.encode_utf16().count() >= 248 {
        return s.to_string();
    }
    for comp in stripped.split(['\\', '/']).filter(|c| !c.is_empty()) {
        if comp.ends_with(' ') || comp.ends_with('.') {
            return s.to_string();
        }
    }
    stripped
}

/// Normalize a canonicalized path so Windows `\\?\` verbatim prefixes do not
/// leak into settings, receipts, parent comparisons, or Win32 dialogs.
pub(crate) fn simplify_canonical_path(path: std::path::PathBuf) -> std::path::PathBuf {
    #[cfg(windows)]
    {
        if let Some(s) = path.to_str() {
            return std::path::PathBuf::from(simplify_windows_verbatim_str(s));
        }
    }
    path
}

/// Read-only save directory validation (no filesystem writes): must be
/// absolute, must already exist as a directory, and must canonicalize cleanly.
async fn validate_save_dir_path_readonly(save_dir: &str) -> Result<String, String> {
    let path = effective_save_dir(save_dir);
    if !path.is_absolute() {
        return Err(format!(
            "'{}' is not an absolute path — pick a folder via Browse",
            path.display()
        ));
    }
    if !tokio::fs::metadata(&path)
        .await
        .map(|m| m.is_dir())
        .unwrap_or(false)
    {
        return Err(format!("Directory '{}' does not exist", path.display()));
    }
    let canonical = tokio::fs::canonicalize(&path)
        .await
        .map_err(|e| format!("Cannot resolve '{}': {}", path.display(), e))?;
    let simplified = simplify_canonical_path(canonical);
    Ok(simplified.to_string_lossy().to_string())
}

/// Body of [`validate_save_dir`], shared with `set_receive_settings` and
/// write-performing entry points. Performs read-only checks plus a one-shot
/// writability probe.
async fn validate_save_dir_path(save_dir: &str) -> Result<String, String> {
    let canonical_str = validate_save_dir_path_readonly(save_dir).await?;
    let canonical = std::path::PathBuf::from(&canonical_str);
    // Writability probe: create and remove a uniquely-named temp file.
    let probe = canonical.join(format!(".taildrop-write-probe-{}", timestamp_probe_tag()));
    match tokio::fs::File::create(&probe).await {
        Ok(_) => {
            let _ = tokio::fs::remove_file(&probe).await;
        }
        Err(e) => {
            return Err(format!(
                "Directory '{}' is not writable: {}",
                canonical.display(),
                e
            ));
        }
    }
    Ok(canonical_str)
}

/// Short unique tag for the writability probe filename (ms clock + counter).
fn timestamp_probe_tag() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    (ms << 20) | (n & 0xFFFFF)
}

/// Monotonic submission counter for `set_receive_settings` (A2). Each IPC
/// request takes a value at SUBMISSION; only the newest submitted revision
/// may apply its values or emit its validation error, so an older request
/// whose filesystem validation finishes later can never clobber a newer
/// destination / auto-accept setting, nor surface an obsolete error.
/// Submission order is whatever order the invocations reach this process —
/// never inferred from validation completion.
///
/// ADMISSION is synchronized with the commit phase (see
/// [`admit_receive_settings_revision`]): the reservation is made under the
/// same settings write lock that the commit's freshness re-check and
/// error/readiness effects take, so admission and publication linearize
/// together and a commit never publishes effects while a newer request is
/// already admitted with its validation in flight.
static SETTINGS_REVISION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

// R2: test-only scheduler seam. The
// terminal's exact-writer probe (and the maintained commit-phase tests
// below) pause the production settings writer right after the lock is
// released and before the commit re-check — exactly the interleaving window
// through which the old frozen-outcome code let a stale error or an early
// readiness flip escape. Production builds never read it.
#[cfg(test)]
thread_local! {
    static TERMINAL_AFTER_SETTINGS_WRITE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        std::cell::RefCell::new(None);
}

/// R2 (TAILDROP-TERMINAL-REWORK-1518): the writer-phase check — was this
/// request still the LATEST submission when its values were stored inside
/// the critical section? A stale request stores nothing. Returns `true`
/// (applied) or `false` (superseded before the store).
///
/// The STILL_CURRENT decision (which guards error emission, readiness and
/// the return value) MOVED to the commit phase: after the settings lock is
/// released and the terminal-supplied test hook fires, the commit closure
/// re-acquires the lock, reloads the revision and atomically applies only
/// the effects belonging to the then-current submission. No frozen boolean
/// crosses the lock boundary.
fn settings_revision_outcome(
    current: &std::sync::atomic::AtomicU64,
    submitted_revision: u64,
) -> bool {
    current.load(std::sync::atomic::Ordering::SeqCst) == submitted_revision + 1
}

/// A2 (TAILDROP-OWNER-A2-ONE-EXTRA-20261104): REVISION ADMISSION shares the
/// settings write lock with the commit phase's freshness load and
/// error/readiness effects.
///
/// The terminal-1526 counterexample: with an unsynchronized `fetch_add`, a
/// NEWER request could be admitted (and reach its held async validation)
/// between an OLDER request's commit freshness load and that older commit's
/// effects — so the obsolete request opened initial readiness / emitted its
/// error while a newer admitted request's validation was still held.
///
/// Admission now reserves the monotonic revision under the SAME lock that
/// the commit re-check and effects take, i.e. admission and commit
/// linearize together: while a request's commit holds the lock, no newer
/// request can be admitted (nor enter validation), and a commit only ever
/// publishes effects while its request is still the newest admitted one at
/// that point. The admission critical section is synchronous (no await) —
/// filesystem validation remains entirely outside the lock.
///
/// Production passes the real static counter; tests pass an isolated
/// counter with the same lock so the test harness exercises the exact
/// production admission mechanism.
fn admit_receive_settings_revision(
    state: &SharedReceiveSettings,
    counter: &std::sync::atomic::AtomicU64,
) -> u64 {
    let _settings = state
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
}

/// A2 ordering core for `set_receive_settings` (kept injectable so the real
/// submission/validation/application ordering contract is testable without a
/// Tauri runtime; production calls it with the real validation future, state
/// writer, error emitter and readiness gate).
///
/// Contract:
/// - Await the validation BEFORE any state write (a destination the receive
///   loop drains into must never be installed unjudged).
/// - The APPLIED decision is atomic with the state write: the writer
///   closure must run the revision check inside its own critical section
///   (the shared settings lock in production) and return `true` when the
///   values were stored. A newer submission can interleave only BEFORE
///   the check — never between the check and the stored values.
/// - The COMMIT phase performs the error emission and readiness effects
///   under a LOCK (the same lock in production) after a LIVE re-check of
///   the submission revision. A request whose revision is stale at commit
///   time is a silent no-op — no error, no readiness flip.
/// - `commit` receives the validation result and may emit the validation
///   error, flip readiness, and decide the return value. Its body runs
///   under the commit lock so all effects are atomic with the re-check.
/// - A superseded request is a silent no-op, including its return value.
#[allow(clippy::too_many_arguments)]
async fn apply_receive_settings_ordered_with_validation<Fut, F, W, C>(
    save_dir: String,
    auto_accept: bool,
    validate: F,
    write: W,
    commit: C,
) -> Result<(), String>
where
    Fut: std::future::Future<Output = Result<String, String>>,
    F: FnOnce() -> Fut,
    W: FnOnce(&str, bool, &Result<String, String>) -> bool,
    C: FnOnce(Result<String, String>) -> Result<(), String>,
{
    let validation = validate().await;
    // R1: check + store happen inside the writer's critical section — the
    // stored values and the freshness decision cannot be torn apart by a
    // newer submission between them.
    let applied = write(&save_dir, auto_accept, &validation);
    // R2: test hook — the terminal inserts a thread-local scheduler pause
    // here to validate the commit-phase re-check semantics. MUST remain
    // immediately after `write()` returns, before the commit call.
    #[cfg(test)]
    if let Some(f) = crate::TERMINAL_AFTER_SETTINGS_WRITE.with(|hook| hook.borrow_mut().take()) {
        f();
    }
    if !applied {
        // Superseded before the store: silent no-op on every axis (values,
        // error, return value, readiness).
        return Ok(());
    }
    // R2: commit phase — re-check currency under the commit lock, then
    // apply error/readiness effects and decide the return value only if
    // the request is STILL the latest submission at this linearization
    // point. A newer submission that landed since the writer lock was
    // released (or the test hook paused) suppresses all effects.
    commit(validation)
}

#[allow(clippy::too_many_arguments)]
#[cfg_attr(not(test), allow(dead_code))]
async fn apply_receive_settings_ordered<Fut, F, W, C>(
    save_dir: String,
    auto_accept: bool,
    validate: F,
    write: W,
    commit: C,
) -> Result<(), String>
where
    Fut: std::future::Future<Output = Result<String, String>>,
    F: FnOnce() -> Fut,
    W: FnOnce(&str, bool) -> bool,
    C: FnOnce(Result<String, String>) -> Result<(), String>,
{
    apply_receive_settings_ordered_with_validation(
        save_dir,
        auto_accept,
        validate,
        |dir, aa, _| write(dir, aa),
        commit,
    )
    .await
}

/// Update the shared receive settings the background receive task reads.
/// Ordering (A2): admit (revision, under the settings lock) → validate →
/// (still latest?) → store → emit-on-failure → gate. Requests are ordered
/// by SUBMISSION, never by validation completion, so a slow older request
/// can never overwrite a newer destination. The save
/// dir is validated before any state write or gate flip so the receive loop
/// can never drain into a path validation has not yet judged. On failure the
/// validation error is emitted here directly via `APP_HANDLE` — the loop's
/// own emit only fires after [`RECEIVE_FAILURE_THRESHOLD`] consecutive fetch
/// failures. `RECEIVE_READY` is then set unconditionally: it is
/// set-once-never-cleared, and leaving it unset on a bad dir would deadlock
/// the loop; instead, Finding #17 records the explicit `validation_error`
/// alongside `save_dir` so the receive loop and recovery commands refuse to
/// drain or create rejected directories until a valid destination is stored.
#[tauri::command]
async fn set_receive_settings(
    state: tauri::State<'_, SharedReceiveSettings>,
    save_dir: String,
    auto_accept: bool,
) -> Result<(), String> {
    // A2: ADMIT the request BEFORE the async validation — the revision is
    // reserved under the settings write lock shared with the commit phase,
    // so submission and commit effects linearize together (a newer request
    // cannot be admitted while an older request's commit publishes). An
    // older request finishing later is then recognized as stale by the
    // commit re-check under the same lock.
    let revision = admit_receive_settings_revision(&state, &SETTINGS_REVISION);
    let validate_dir = save_dir.clone();
    apply_receive_settings_ordered_with_validation(
        save_dir,
        auto_accept,
        || validate_save_dir_path(&validate_dir),
        |dir, aa, validation| {
            // R1: the ATOMIC writer section — the revision check and the
            // state write share ONE lock acquisition, so no other request's
            // check/store can interleave between them. Finding #17: store the
            // canonical path when valid and clear `validation_error`, or
            // record the explicit `validation_error` when rejected so no
            // receive/recovery path can act on the rejected path.
            let mut settings = state
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let applied = settings_revision_outcome(&SETTINGS_REVISION, revision);
            if applied {
                settings.commit_validated(dir, aa, validation);
            }
            applied
        },
        |validation| {
            // R2: the COMMIT phase — re-check the revision under the SAME
            // settings lock, then atomically apply the terminal effects
            // (validation-error emission, receive-gate flip, return value).
            // No frozen boolean crosses the lock boundary, so a newer
            // submission that landed between the writer section and this
            // commit linearizes here: the obsolete request is a silent
            // no-op on every axis and never opens the gate.
            let _settings = state
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let still_current =
                SETTINGS_REVISION.load(std::sync::atomic::Ordering::SeqCst) == revision + 1;
            if !still_current {
                return Ok(());
            }
            match &validation {
                Err(msg) => {
                    // Record shared error state so `receive_loop` knows an error
                    // was surfaced even if the user fixes `save_dir` before the
                    // loop's current sleep finishes.
                    INCOMING_ERROR_EMITTED.store(true, std::sync::atomic::Ordering::Release);
                    // The loop's threshold-gated emit may never fire if the
                    // (created) dir polls as an empty inbox, so surface the
                    // error immediately.
                    let app = APP_HANDLE
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .clone()
                        .expect("set_receive_settings called before app setup");
                    if let Err(e) = app.emit("incoming-files-error", msg.to_string()) {
                        log::debug!(
                            "set_receive_settings: emit incoming-files-error failed: {}",
                            e
                        );
                    }
                }
                Ok(_) => {
                    // Wake `receive_loop` immediately when recovering from an
                    // error state OR when `auto_accept` is enabled so waiting
                    // arrivals are processed promptly without waiting 8s.
                    if INCOMING_ERROR_EMITTED.load(std::sync::atomic::Ordering::Acquire)
                        || auto_accept
                    {
                        RECEIVE_WAKE.notify_one();
                    }
                }
            }
            // TD-03: the receive gate opens on the LATEST request's commit,
            // on BOTH validation paths — gating on success would deadlock
            // the receive loop for an unusable dir. Set-once; a superseded
            // request never flips it.
            RECEIVE_READY.store(true, std::sync::atomic::Ordering::Release);
            validation.map(|_| ())
        },
    )
    .await
}

/// TD-03: readiness probe for the frontend/tests — true once the receive
/// loop is permitted to poll. Purely informational; the loop enforces the
/// gate itself.
#[tauri::command]
fn receive_ready() -> bool {
    RECEIVE_READY.load(std::sync::atomic::Ordering::Acquire)
}

// ============================================================
// TD-05: transfer receipts
// ============================================================

/// Page through the receipt store (contract: get_recent_receipts).
#[tauri::command]
fn get_recent_receipts(since_seq: u64, limit: usize) -> receipts::ReceiptPage {
    receipts::page_public(since_seq, limit)
}

/// Blocking filesystem core for [`recover_staging_files`]. Runs on a Tokio
/// blocking worker so directory enumeration, cross-device fallback copies,
/// metadata reads, and cleanup never stall async executor threads.
fn recover_staging_files_blocking(
    staging: &std::path::Path,
    save_dir: &std::path::Path,
) -> Result<Vec<String>, String> {
    if tailscale::is_active_staging(staging) {
        return Err(format!(
            "'{}' is currently active and cannot be recovered while in use",
            staging.display()
        ));
    }
    match std::fs::symlink_metadata(staging) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "'{}' is a symlink, not a staging directory",
                    staging.display()
                ));
            }
            if !meta.is_dir() {
                return Err(format!(
                    "'{}' is not a staging directory",
                    staging.display()
                ));
            }
            if !receipts::is_trusted_staging_dir_meta(&meta) {
                return Err(format!(
                    "'{}' is not owned by the current user",
                    staging.display()
                ));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // Preserve the exact `Cannot read staging dir` error below.
        }
        Err(e) => {
            return Err(format!(
                "Cannot read staging dir '{}': {}",
                staging.display(),
                e
            ));
        }
    }
    let mut landed = Vec::new();
    let entries: Vec<_> = std::fs::read_dir(staging)
        .map_err(|e| format!("Cannot read staging dir '{}': {}", staging.display(), e))?
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_type()
                .map(|t| t.is_file() && !t.is_symlink())
                .unwrap_or(false)
        })
        .map(|e| e.path())
        .collect();
    for file_path in entries {
        let name = file_path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| "Invalid filename in staging".to_string())?
            .to_string();
        let dest = tailscale::move_file_for_recovery(&file_path, save_dir, &name)?;
        let size = std::fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
        // TD05-B: salvage is NOT a verified download. These bytes were
        // preserved from a FAILED batch — moving them to safety proves
        // nothing about download completeness (a deliberately shortened file
        // moves just as well). Record an explicit "salvaged" status, never an
        // ordinary successful-download receipt.
        receipts::ReceiptStore::record_salvaged(&name, &dest.to_string_lossy(), size);
        landed.push(dest.to_string_lossy().to_string());
    }
    // A1: remove the staging dir only when provably empty — a successful
    // enumeration yielding zero entries, removed with the NON-RECURSIVE
    // primitive. Any file that landed meanwhile, any nested/non-regular
    // entry, or an unreadable directory survives; the preserved dir keeps
    // being offered by the recovery scan.
    match tailscale::staging_is_known_empty(staging) {
        Ok(true) => {
            let _ = std::fs::remove_dir(staging);
        }
        _ => log::warn!(
            "recover_staging_files: preserving non-empty/unknown staging '{}'",
            staging.display()
        ),
    }
    Ok(landed)
}

/// Recover preserved staging files into the current save dir (contract:
/// recover_staging_files). Moves reuse move_file_into_dir guarantees —
/// exclusive-create, never overwrites, collision-resolved names — and the
/// staging dir is removed only once verifiably empty. Each landed file
/// records a "salvaged" receipt with its actual landing path.
#[tauri::command]
async fn recover_staging_files(path: String) -> Result<Vec<String>, String> {
    let staging = receipts::validate_staging_path(&path)?;
    let _drain_permit = update_drain_gate().try_admit()?;
    let app = APP_HANDLE
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
        .expect("recover_staging_files called before app setup");
    let valid_dir = revalidate_shared_save_dir(&app.state::<SharedReceiveSettings>()).await?;
    tokio::task::spawn_blocking(move || {
        recover_staging_files_blocking(&staging, std::path::Path::new(&valid_dir))
    })
    .await
    .map_err(|e| format!("Failed to recover staging files: {}", e))?
}

/// Blocking filesystem core for [`discard_staging_dir`].
fn discard_staging_dir_blocking(path: &str) -> Result<(), String> {
    let staging = receipts::validate_staging_path(path)?;
    std::fs::remove_dir_all(&staging).map_err(|e| {
        format!(
            "Failed to discard staging dir '{}': {}",
            staging.display(),
            e
        )
    })
}

/// Explicitly discard a preserved staging directory (contract:
/// discard_staging_dir — user action only, never automatic).
#[tauri::command]
async fn discard_staging_dir(path: String) -> Result<(), String> {
    let _drain_permit = update_drain_gate().try_admit()?;
    tokio::task::spawn_blocking(move || discard_staging_dir_blocking(&path))
        .await
        .map_err(|e| format!("Failed to discard staging dir: {}", e))?
}

/// Re-scan for preserved staging dirs on demand (contract:
/// staging_recovery_found event; the same scan runs at startup).
///
/// Payload shape (reopen-finding fix): returns `{ dirs: [...] }` — matching
/// the emitted event AND the frontend's `StagingRecoveryFoundEvent` type.
/// The previous bare-array return made `result.dirs.length` read undefined
/// and fall into the catch handler, so the recovery banner never populated
/// through the scan route.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct StagingRecoveryFound {
    dirs: Vec<receipts::StagingDir>,
}

#[tauri::command]
fn staging_recovery_scan() -> StagingRecoveryFound {
    StagingRecoveryFound {
        dirs: receipts::scan_staging_dirs(),
    }
}

/// Forward receipt-store broadcasts to the webview as `transfer-receipt`
/// events (contract). Laggy/absent receivers are fine — the frontend
/// re-syncs via get_recent_receipts.
async fn receipt_emitter(app: tauri::AppHandle) {
    let mut rx = receipts::ReceiptStore::subscribe_global();
    loop {
        match rx.recv().await {
            Ok(receipt) => {
                if let Err(e) = app.emit("transfer-receipt", &receipt) {
                    log::debug!("receipt emitter: emit failed: {}", e);
                }
            }
            Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                log::warn!("receipt emitter lagged, skipped {}", skipped);
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
        }
    }
}

/// Global app handle for commands that need state outside their Tauri
/// injection (set once at setup; the receipt recovery path reads receive
/// settings).
static APP_HANDLE: std::sync::Mutex<Option<tauri::AppHandle>> = std::sync::Mutex::new(None);

/// Lightweight OS sleep/wake detector comparing wall-clock progression against
/// monotonic clock progression (and expected sleep duration on platforms whose
/// monotonic clock advances across suspend).
pub(crate) struct SleepJumpDetector {
    last_wall: SystemTime,
    last_mono: Instant,
    threshold: Duration,
}

impl SleepJumpDetector {
    pub(crate) fn new(threshold: Duration) -> Self {
        Self {
            last_wall: SystemTime::now(),
            last_mono: Instant::now(),
            threshold,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_baseline(wall: SystemTime, mono: Instant, threshold: Duration) -> Self {
        Self {
            last_wall: wall,
            last_mono: mono,
            threshold,
        }
    }

    pub(crate) fn check_after_sleep(
        &mut self,
        expected_sleep: Duration,
        now_wall: SystemTime,
        now_mono: Instant,
    ) -> Option<Duration> {
        let wall_elapsed = now_wall.duration_since(self.last_wall).unwrap_or_default();
        let mono_elapsed = now_mono.saturating_duration_since(self.last_mono);
        self.last_wall = now_wall;
        self.last_mono = now_mono;
        let wall_vs_mono_jump = wall_elapsed.saturating_sub(mono_elapsed);
        let sleep_overrun = mono_elapsed.saturating_sub(expected_sleep);
        let jump = wall_vs_mono_jump.max(sleep_overrun);
        if jump > self.threshold {
            Some(jump)
        } else {
            None
        }
    }
}

/// Bounded per-arrival retry backoff state for Rust-hosted Taildrop auto-accept.
#[derive(Default)]
struct AutoAcceptBackoffState {
    entries: HashMap<(String, u64, Option<String>), AutoAcceptEntry>,
}

struct AutoAcceptEntry {
    failures: u32,
    next_retry_at: Option<Instant>,
}

impl AutoAcceptBackoffState {
    fn key(file: &tailscale::IncomingFile) -> (String, u64, Option<String>) {
        (file.name.clone(), file.size, file.landing_id.clone())
    }

    fn retain_live(&mut self, files: &[tailscale::IncomingFile]) {
        self.entries.retain(|k, _| {
            files
                .iter()
                .any(|f| f.name == k.0 && f.size == k.1 && f.landing_id == k.2)
        });
    }

    fn clear_all(&mut self) {
        self.entries.clear();
    }

    fn reset_transient_cooldowns(&mut self, now: Instant) {
        for entry in self.entries.values_mut() {
            if entry.next_retry_at.is_some() {
                entry.next_retry_at = Some(now);
            }
        }
    }

    fn is_eligible(&self, file: &tailscale::IncomingFile, now: Instant) -> bool {
        match self.entries.get(&Self::key(file)) {
            None => true,
            Some(entry) => entry.next_retry_at.is_some_and(|at| now >= at),
        }
    }

    fn record_success(&mut self, file: &tailscale::IncomingFile) {
        self.entries.remove(&Self::key(file));
    }

    fn record_failure(&mut self, file: &tailscale::IncomingFile, err: &str, now: Instant) {
        let key = Self::key(file);
        if tailscale::is_transient_taildrop_error(err) {
            let failures = self
                .entries
                .get(&key)
                .map(|e| e.failures.saturating_add(1))
                .unwrap_or(1);
            let next_retry_at = AUTO_ACCEPT_BACKOFF_SECS
                .get((failures - 1) as usize)
                .map(|&secs| now + Duration::from_secs(secs));
            self.entries.insert(
                key,
                AutoAcceptEntry {
                    failures,
                    next_retry_at,
                },
            );
        } else {
            self.entries.insert(
                key,
                AutoAcceptEntry {
                    failures: AUTO_ACCEPT_BACKOFF_SECS.len() as u32 + 1,
                    next_retry_at: None,
                },
            );
        }
    }
}

/// Background receive loop. On macOS/Windows without a Tailscale socket,
/// `fetch_incoming_files` IS the download (it runs `tailscale file get` into
/// the save dir), so running it from Rust keeps incoming files flowing while
/// the webview — and with it the old JS poll — is suspended in a minimized
/// window. When `settings.auto_accept` is enabled, Rust also drives bounded
/// auto-accept directly (serialized via `ACCEPT_SERIALIZER` and deduplicated
/// against `PendingInboxAck` so minimized/suspended WKWebView never stalls
/// incoming files).
async fn receive_loop(app: tauri::AppHandle) {
    let mut prev_files: Vec<tailscale::IncomingFile> = Vec::new();
    let mut consecutive_failures: u32 = 0;
    let mut error_emitted = false;
    let mut fast_iterations: u32 = 0;
    // A3: signature of the last-published staging recovery groups — a
    // one-off CLI failure (or failed move) that preserved bytes publishes
    // exactly once, even across subsequent successful empty polls.
    let mut last_recovery_sig: String = String::new();
    let mut auto_backoff = AutoAcceptBackoffState::default();
    let mut last_settings_gen: Option<u64> = None;
    let mut sleep_detector = SleepJumpDetector::new(SLEEP_JUMP_THRESHOLD);

    loop {
        // TD-03: block until the frontend has pushed hydrated settings.
        // Sleep in short intervals rather than awaiting a notify so a crash
        // before the first set_receive_settings can't spin the CPU.
        while !RECEIVE_READY.load(std::sync::atomic::Ordering::Acquire) {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        // Finding #3: pause destructive background receives while an update
        // drain is active, and hold a permit across each poll tick so
        // `begin_update_drain` awaits any in-flight CLI/socket download.
        let Ok(_drain_permit) = update_drain_gate().try_admit() else {
            tokio::time::sleep(RECEIVE_ACTIVE_INTERVAL).await;
            continue;
        };

        let validated_dir = match revalidate_shared_save_dir_for_poll(
            &app.state::<SharedReceiveSettings>(),
        )
        .await
        {
            Ok(dir) => dir,
            Err(msg) => {
                // Finding #17: block destructive background polls when the
                // configured save directory is invalid; surface the error
                // immediately without creating directories or draining the inbox.
                if !error_emitted {
                    error_emitted = true;
                    INCOMING_ERROR_EMITTED.store(true, std::sync::atomic::Ordering::Release);
                    if let Err(e) = app.emit("incoming-files-error", msg) {
                        log::debug!("receive loop: emit incoming-files-error failed: {}", e);
                    }
                }
                drop(_drain_permit);
                tokio::select! {
                    _ = tokio::time::sleep(RECEIVE_IDLE_INTERVAL) => {}
                    _ = RECEIVE_WAKE.notified() => {}
                }
                continue;
            }
        };

        let (auto_accept_enabled, settings_gen) = {
            let shared = app.state::<SharedReceiveSettings>();
            let settings = shared.read().unwrap_or_else(|p| p.into_inner());
            (settings.auto_accept, settings.committed_generation)
        };
        if last_settings_gen != Some(settings_gen) {
            last_settings_gen = Some(settings_gen);
            auto_backoff.clear_all();
        }

        match tailscale::fetch_incoming_files(&validated_dir).await {
            Ok(mut files) => {
                // Retry any pending daemon inbox DELETE acknowledgements
                // (DELETE-only, never re-downloading) for files already saved
                // locally, and drop cleared items from the emitted list.
                let cleared = tailscale::retry_pending_inbox_acks(&files).await;
                if !cleared.is_empty() {
                    files.retain(|item| {
                        !cleared.iter().any(|(name, aid)| {
                            item.name == *name
                                && (aid.is_none() || item.landing_id.as_deref() == aid.as_deref())
                        })
                    });
                }

                auto_backoff.retain_live(&files);

                // Rust-hosted background auto-accept: runs even while WKWebView
                // is minimized/suspended. Serialized inside `tailscale.rs` via
                // `ACCEPT_SERIALIZER` and deduplicated via `PendingInboxAck` &
                // `saved_landing_to_ack` so concurrent frontend triggers never
                // double-download.
                if auto_accept_enabled && !files.is_empty() {
                    let mut accepted_keys = Vec::new();
                    let snapshot = files.clone();
                    for item in &snapshot {
                        let now = Instant::now();
                        if !auto_backoff.is_eligible(item, now) {
                            continue;
                        }
                        if item
                            .landing_id
                            .as_deref()
                            .is_some_and(receipts::ReceiptStore::has_saved_landing_id)
                        {
                            auto_backoff.record_success(item);
                            accepted_keys.push((item.name.clone(), item.landing_id.clone()));
                            continue;
                        }
                        // Finding #3 / Wave 2 review #94: re-check UpdateDrainGate
                        // admission before starting each auto-accept download so an
                        // active update drain stops subsequent items immediately.
                        let Ok(_accept_permit) = update_drain_gate().try_admit() else {
                            break;
                        };
                        match tailscale::accept_incoming_file_with_ids(
                            &item.name,
                            &validated_dir,
                            None,
                            item.landing_id.as_deref(),
                        )
                        .await
                        {
                            Ok(saved_path) => {
                                log::info!(
                                    "receive loop: auto-accepted '{}' -> '{}'",
                                    item.name,
                                    saved_path
                                );
                                auto_backoff.record_success(item);
                                accepted_keys.push((item.name.clone(), item.landing_id.clone()));
                            }
                            Err(err) => {
                                log::warn!(
                                    "receive loop: auto-accept failed for '{}': {}",
                                    item.name,
                                    err
                                );
                                auto_backoff.record_failure(item, &err, Instant::now());
                            }
                        }
                    }
                    if !accepted_keys.is_empty() {
                        files.retain(|item| {
                            !accepted_keys
                                .iter()
                                .any(|(name, lid)| item.name == *name && item.landing_id == *lid)
                        });
                    }
                }

                let changed = incoming_lists_differ(&prev_files, &files);
                let had_error = error_emitted
                    || INCOMING_ERROR_EMITTED.swap(false, std::sync::atomic::Ordering::AcqRel);
                if changed || had_error {
                    if let Err(e) = app.emit("incoming-files-changed", &files) {
                        log::debug!("receive loop: emit incoming-files-changed failed: {}", e);
                    }
                }
                if changed {
                    log::debug!(
                        "receive loop: incoming list changed ({} file(s)), event emitted",
                        files.len()
                    );
                    fast_iterations = RECEIVE_FAST_ITERATIONS;
                }
                prev_files = files;
                consecutive_failures = 0;
                error_emitted = false;
            }
            Err(msg) => {
                consecutive_failures = consecutive_failures.saturating_add(1);
                // A3: a single failed poll may have preserved recovery bytes
                // (a CLI drain that staged files before failing, or a failed
                // move) — publish them to the recovery UI immediately, not
                // only after the three-strike error threshold or a restart.
                reconcile_staging_after_failure(
                    &mut last_recovery_sig,
                    &|| receipts::scan_staging_dirs(),
                    &|dirs| {
                        if let Err(e) = app.emit(
                            "staging-recovery-found",
                            &StagingRecoveryFound {
                                dirs: dirs.to_vec(),
                            },
                        ) {
                            log::debug!("receive loop: emit staging-recovery-found failed: {}", e);
                        }
                    },
                );
                log::debug!(
                    "receive loop: fetch failed ({}): {}",
                    consecutive_failures,
                    msg
                );
                if consecutive_failures >= RECEIVE_FAILURE_THRESHOLD {
                    error_emitted = true;
                    INCOMING_ERROR_EMITTED.store(true, std::sync::atomic::Ordering::Release);
                    if let Err(e) = app.emit("incoming-files-error", msg) {
                        log::debug!("receive loop: emit incoming-files-error failed: {}", e);
                    }
                }
            }
        }

        // Release the drain permit BEFORE sleeping so `get_update_drain_status`
        // reports `activeCount: 0` while idle and `begin_update_drain` does not
        // stall up to 8s waiting on a sleeping poll loop.
        drop(_drain_permit);

        let interval = if fast_iterations > 0 {
            fast_iterations -= 1;
            RECEIVE_ACTIVE_INTERVAL
        } else {
            RECEIVE_IDLE_INTERVAL
        };
        // Reset sleep detector baseline right before waiting so only true sleep
        // jumps during the idle wait (not slow file downloads) trigger wake logic.
        let _ = sleep_detector.check_after_sleep(Duration::MAX, SystemTime::now(), Instant::now());
        tokio::select! {
            _ = tokio::time::sleep(interval) => {}
            _ = RECEIVE_WAKE.notified() => {}
        }
        if let Some(jump) =
            sleep_detector.check_after_sleep(interval, SystemTime::now(), Instant::now())
        {
            log::info!(
                "receive loop: detected OS sleep/wake jump ({:.1}s) — waking inbox & stalled browser transfers",
                jump.as_secs_f64()
            );
            auto_backoff.reset_transient_cooldowns(Instant::now());
            fast_iterations = RECEIVE_FAST_ITERATIONS;
            if let Some(browser_state) = app.try_state::<Arc<browser::commands::BrowserState>>() {
                let woken = browser_state.resume_stalled(&app);
                if woken > 0 {
                    log::info!(
                        "receive loop: woke {woken} stalled/retrying browser transfer(s) after sleep/wake"
                    );
                }
            }
        }
    }
}

/// Compare incoming-file lists by `(name, size, landing_id)` (Holistic #4).
/// Order-insensitive so a daemon-side reshuffle doesn't spam
/// `incoming-files-changed` events, while a fresh same-name daemon arrival
/// (`landing_id: None`) is distinct from an earlier CLI-drained landing
/// (`landing_id: Some(...)`).
fn incoming_lists_differ(a: &[tailscale::IncomingFile], b: &[tailscale::IncomingFile]) -> bool {
    fn sorted_keys(files: &[tailscale::IncomingFile]) -> Vec<(&str, u64, Option<&str>)> {
        let mut keys: Vec<(&str, u64, Option<&str>)> = files
            .iter()
            .map(|f| (f.name.as_str(), f.size, f.landing_id.as_deref()))
            .collect();
        keys.sort_unstable();
        keys
    }
    sorted_keys(a) != sorted_keys(b)
}

/// A3: publish newly preserved staging groups to the recovery UI immediately
/// after a receive failure — including ONE-off failures (not only the
/// three-strike error threshold) and failed moves, and WITHOUT requiring an
/// app restart or refocus. The primary disclosure path is the backend's own
/// emit; the frontend refocus scan is the fallback.
///
/// De-duplication: `last` holds the signature of the last-published group
/// set, so repeated failures (or a successful empty poll in between) do not
/// re-emit the same groups; a genuinely new or changed set emits once. An
/// empty scan clears the signature so a later, distinct preservation group
/// re-publishes. (`scan` and `emit` are injectable seams for tests;
/// production scans the staging root and emits `staging-recovery-found`.)
fn reconcile_staging_after_failure(
    last: &mut String,
    scan: &dyn Fn() -> Vec<receipts::StagingDir>,
    emit: &dyn Fn(&[receipts::StagingDir]),
) {
    let dirs = scan();
    let sig = staging_dir_signature(&dirs);
    if sig.is_empty() {
        *last = String::new();
        return;
    }
    if sig == *last {
        return;
    }
    *last = sig;
    emit(&dirs);
}

/// Signature of a set of recovery groups (sorted staging paths) — used to
/// publish each distinct group set exactly once.
fn staging_dir_signature(dirs: &[receipts::StagingDir]) -> String {
    let mut paths: Vec<&str> = dirs.iter().map(|d| d.path.as_str()).collect();
    paths.sort_unstable();
    paths.join("\u{1f}")
}

#[tauri::command]
fn get_debug_logs() -> Vec<debug_log::LogEntry> {
    debug_log::snapshot()
}

#[tauri::command]
fn get_env_info() -> String {
    format!("{} {}", std::env::consts::OS, std::env::consts::ARCH)
}

/// Validate that `path` exists and canonicalize it before passing it to any
/// OS file-manager launcher. Preserves the `"File not found: <path>"` error
/// contract for missing, empty, or broken-symlink targets.
fn resolve_show_in_folder_path(path: &str) -> Result<std::path::PathBuf, String> {
    if path.is_empty() {
        return Err(format!("File not found: {}", path));
    }
    std::fs::canonicalize(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory => {
            format!("File not found: {}", path)
        }
        _ => format!("Cannot resolve '{}': {}", path, e),
    })
}

/// Build the argument vector for macOS `open` (`open -R -- <canonical>`).
/// Kept `#[cfg]`-free so the `--` option-terminator contract is unit-tested on
/// every platform in CI.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn macos_show_in_folder_args(canonical: &std::path::Path) -> Vec<std::ffi::OsString> {
    vec![
        std::ffi::OsString::from("-R"),
        std::ffi::OsString::from("--"),
        canonical.as_os_str().to_os_string(),
    ]
}

/// Resolve the directory passed to `xdg-open` on non-macOS Unix.
/// Kept `#[cfg]`-free so the non-empty parent fallback is unit-tested on every
/// platform in CI.
#[cfg_attr(not(all(unix, not(target_os = "macos"))), allow(dead_code))]
fn unix_show_in_folder_dir(canonical: &std::path::Path) -> &std::path::Path {
    canonical
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(canonical)
}

/// Bounded supervision grace period for Unix file-manager launchers (`open -R`
/// on macOS, `xdg-open` on Linux). Immediate failures (missing binary, bad
/// display/handler, rejected AppleEvent) exit quickly and are surfaced with
/// stderr; a launcher that stays alive (e.g. a detached file manager) returns
/// `Ok(())` once the grace window elapses (Finding #49).
#[cfg(unix)]
const REVEAL_SUPERVISE_GRACE: std::time::Duration = std::time::Duration::from_millis(750);

/// Spawn a Unix launcher command and supervise it for up to `grace` so
/// immediate non-zero exits surface actionable errors instead of succeeding on
/// `spawn()`. Stderr is captured via an immediately-unlinked temp file so
/// detached processes can never hit SIGPIPE or leak temp files.
#[cfg(unix)]
pub(crate) fn spawn_and_supervise(
    mut cmd: std::process::Command,
    label: &str,
    grace: std::time::Duration,
) -> Result<(), String> {
    use std::io::{Read, Seek, SeekFrom};
    use std::process::Stdio;

    let err_path = std::env::temp_dir().join(format!(
        ".taildrop-reveal-stderr-{}-{}",
        std::process::id(),
        timestamp_probe_tag()
    ));
    let mut err_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&err_path)
        .ok();
    let _ = std::fs::remove_file(&err_path);

    cmd.stdin(Stdio::null()).stdout(Stdio::null());
    if let Some(ref f) = err_file {
        if let Ok(dup) = f.try_clone() {
            cmd.stderr(Stdio::from(dup));
        } else {
            cmd.stderr(Stdio::null());
        }
    } else {
        cmd.stderr(Stdio::null());
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to open {label}: {e}"))?;

    let deadline = std::time::Instant::now() + grace;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    return Ok(());
                }
                let mut detail = String::new();
                if let Some(ref mut f) = err_file {
                    if f.seek(SeekFrom::Start(0)).is_ok() {
                        let mut buf = Vec::new();
                        let _ = f.take(1024).read_to_end(&mut buf);
                        detail = String::from_utf8_lossy(&buf).trim().to_string();
                    }
                }
                let code = status
                    .code()
                    .map(|c| format!("exit {c}"))
                    .unwrap_or_else(|| "terminated by signal".to_string());
                return Err(if detail.is_empty() {
                    format!("Failed to open {label} ({code})")
                } else {
                    format!("Failed to open {label} ({code}): {detail}")
                });
            }
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    // Dropping Child does not reap it on Unix. Keep the UI
                    // wait bounded while a detached waiter collects its exit.
                    std::thread::spawn(move || {
                        let _ = child.wait();
                    });
                    return Ok(());
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Err(e) => {
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
                return Err(format!("Failed to monitor {label}: {e}"));
            }
        }
    }
}

/// Blocking core for [`show_in_folder`].
fn show_in_folder_blocking(path: &str) -> Result<(), String> {
    let canonical = resolve_show_in_folder_path(path)?;

    #[cfg(target_os = "macos")]
    {
        let mut cmd = std::process::Command::new("open");
        cmd.args(macos_show_in_folder_args(&canonical));
        spawn_and_supervise(cmd, "Finder", REVEAL_SUPERVISE_GRACE)?;
    }

    #[cfg(target_os = "windows")]
    {
        // tauri-plugin-opener strips `\\?\` verbatim prefixes via `dunce` and
        // invokes Win32 `SHOpenFolderAndSelectItems` (with `ShellExecuteExW`
        // fallback), avoiding `explorer.exe`'s `/select,` argument-splitting
        // and quoting pitfalls.
        tauri_plugin_opener::reveal_item_in_dir(&canonical)
            .map_err(|e| format!("Failed to open Explorer: {}", e))?;
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        // Linux: `xdg-open` works across minimal Wayland/X11 WMs even when
        // D-Bus `org.freedesktop.FileManager1` is unavailable; using the
        // canonicalized parent guarantees a non-empty absolute path.
        let parent = unix_show_in_folder_dir(&canonical);
        let mut cmd = std::process::Command::new("xdg-open");
        cmd.arg(parent);
        spawn_and_supervise(cmd, "file manager", REVEAL_SUPERVISE_GRACE)?;
    }

    Ok(())
}

/// TD-05: Reveal a saved file in the system file manager (Finder/Explorer/Files).
/// Platform-specific: macOS uses `open -R -- <canonical>`, Windows uses
/// `tauri_plugin_opener::reveal_item_in_dir` (Win32 `SHOpenFolderAndSelectItems`),
/// Linux uses `xdg-open` on the canonicalized parent directory.
#[tauri::command]
async fn show_in_folder(path: String) -> Result<(), String> {
    tokio::task::spawn_blocking(move || show_in_folder_blocking(&path))
        .await
        .map_err(|e| format!("Failed to reveal file in folder: {}", e))?
}

/// Self-heal the known WebKitGTK-on-Wayland crash in our AppImage builds
/// (observed: TailDrop 0.14.0 on Omarchy/Hyprland, Mesa 26.2.2 Intel —
/// WebKitWebProcess aborts during GPU init with
/// "Could not create default EGL display: EGL_BAD_PARAMETER").
///
/// The AppImage bundles the ubuntu-24.04 build runner's WebKit but not the
/// EGL/GL stack, so the bundled web process initializes against the host's
/// Mesa; that mismatch is a well-known Tauri/WebKitGTK AppImage failure
/// mode. Setting these variables before `tauri::Builder` (hence before any
/// WebKitWebProcess spawns) forces software rendering, which sidesteps EGL
/// display creation entirely.
///
/// Semantics: only ever SET — never overwrite — so a user who deliberately
/// configures compositing keeps their value, and logging both the pre-set
/// and applied state leaves a trace in debug logs. Linux-only by design:
/// WKWebView on macOS/Windows is a different engine and these variables are
/// meaningless there.
#[cfg(target_os = "linux")]
fn apply_webkit_linux_env_workarounds() {
    for key in [
        "WEBKIT_DISABLE_DMABUF_RENDERER",
        "WEBKIT_DISABLE_COMPOSITING_MODE",
    ] {
        match webkit_env_decision(std::env::var(key).ok().as_deref()) {
            Some(value) => {
                // SAFETY: single-threaded startup, before any threads spawn.
                unsafe { std::env::set_var(key, value) };
                log::info!("{key} was unset; set to {value:?} (WebKitGTK Wayland EGL workaround)");
            }
            None => {
                log::debug!("{key} already set by user; leaving untouched");
            }
        }
    }
}

/// Pure decision core for [`apply_webkit_linux_env_workarounds`], kept
/// `#[cfg]`-free so its never-overwrite contract is tested on every
/// platform's CI (same portability rule as the closure-injected CLI tests).
/// Off-Linux the only caller is the test suite, hence the targeted allow.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn webkit_env_decision(existing: Option<&str>) -> Option<&'static str> {
    match existing {
        Some(_) => None,
        None => Some("1"),
    }
}

#[cfg(not(target_os = "linux"))]
fn apply_webkit_linux_env_workarounds() {}

/// Pause/checkpoint active transfers into `StateDb` and flush the SQLite WAL
/// before window close or application exit so active work survives restarts.
fn checkpoint_and_pause_for_shutdown(app: &tauri::AppHandle) {
    if let Some(browser_state) = app.try_state::<Arc<browser::commands::BrowserState>>() {
        let paused = browser_state.pause_all_for_shutdown();
        if paused > 0 {
            log::info!(
                "shutdown: paused and checkpointed {paused} active browser transfer(s) to state.db"
            );
        }
    }
    let cancelled_sends = SEND_REGISTRY.cancel_all();
    if cancelled_sends > 0 {
        log::info!("shutdown: signalled cancellation to {cancelled_sends} active Taildrop send(s)");
    }
    if let Some(db) = state_db::global_state_db() {
        if let Err(e) = db.checkpoint_wal() {
            log::warn!("shutdown: SQLite WAL checkpoint failed: {e}");
        }
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Logger first: the workaround's log lines land only after a logger is
    // installed (log's global max level is Off until then) — review finding.
    // Env vars are still set well before tauri::Builder / any web process.
    debug_log::init();
    apply_webkit_linux_env_workarounds();

    let app = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_opener::init())
        .manage(RwLock::new(ReceiveSettings::new(
            default_download_dir().to_string_lossy().to_string(),
            false,
            None,
        )))
        .on_window_event(|window, event| {
            if matches!(event, tauri::WindowEvent::CloseRequested { .. }) {
                checkpoint_and_pause_for_shutdown(window.app_handle());
            }
        })
        .setup(|app| {
            // Initialize durable SQLite WAL state store (`<app_data_dir>/state.db`),
            // gracefully falling back to in-memory SQLite in restricted sandboxes/tests.
            let data_dir = app
                .path()
                .app_data_dir()
                .or_else(|_| app.path().app_config_dir())
                .unwrap_or_else(|_| std::env::temp_dir().join("taildrop-gui"));
            let db_path = state_db::default_state_db_path(&data_dir);
            if let Err(e) = state_db::init_global_state_db(&db_path) {
                log::warn!(
                    "startup: failed to open durable state_db at '{}': {e} — falling back to in-memory SQLite",
                    db_path.display()
                );
                if let Err(mem_err) = state_db::init_global_state_db(":memory:") {
                    log::warn!("startup: failed to open in-memory state_db fallback: {mem_err}");
                }
            }
            // Hydrate durable receipts, cursors, and PendingInboxAck rows BEFORE
            // starting the background receive loop or receipt emitter.
            receipts::ReceiptStore::hydrate_from_state_db();

            // The receive loop must live in Rust: WKWebView suspends DOM
            // timers in a minimized window, which used to stop the JS poll
            // that drives the CLI download on socket-less macOS/Windows.
            let handle = app.handle().clone();
            tauri::async_runtime::spawn(receive_loop(handle));
            // TD-05: forward receipt-store broadcasts to the webview.
            let handle = app.handle().clone();
            tauri::async_runtime::spawn(receipt_emitter(handle));
            // Browser (M1/Wave 2): manage shared state, hydrate persisted jobs,
            // run safe expired local staging lease GC, and start the per-destination
            // copy queue dispatcher.
            let config_dir = app
                .path()
                .app_config_dir()
                .unwrap_or_else(|_| std::env::temp_dir().join("taildrop-gui"));
            let browser_state =
                std::sync::Arc::new(browser::commands::BrowserState::new_with_drain_gate(
                    config_dir,
                    Arc::clone(update_drain_gate()),
                ));
            browser_state.hydrate_from_state_db();
            browser_state.spawn_startup_staging_gc();
            browser_state.start_pump(app.handle().clone());
            app.manage(browser_state);
            // TD-05: global handle for commands reading shared state outside
            // Tauri injection (staging recovery needs the save dir).
            *APP_HANDLE.lock().unwrap_or_else(|p| p.into_inner()) = Some(app.handle().clone());
            // TD-05: discover preserved staging dirs from a previous crashed
            // run and notify (discover-and-notify — never auto-delete).
            // Wrapped as { dirs: [...] } to match the frontend event guard
            // (reopen-finding fix — the bare array was rejected).
            let dirs = receipts::scan_staging_dirs();
            if !dirs.is_empty() {
                log::warn!(
                    "startup: {} preserved staging dir(s) found — emitting staging-recovery-found",
                    dirs.len()
                );
                let _ = app.emit("staging-recovery-found", &StagingRecoveryFound { dirs });
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_tailscale_status,
            send_file,
            cancel_send,
            get_incoming_files,
            accept_file,
            cancel_accept,
            get_default_download_dir,
            validate_save_dir,
            set_receive_settings,
            receive_ready,
            get_recent_receipts,
            recover_staging_files,
            discard_staging_dir,
            staging_recovery_scan,
            show_in_folder,
            begin_update_drain,
            cancel_update_drain,
            get_update_drain_status,
            get_debug_logs,
            get_env_info,
            browser::commands::browser_peers,
            browser::commands::browser_probe,
            browser::commands::browser_ls,
            browser::commands::browser_copy,
            browser::commands::browser_cancel_copy,
            browser::commands::browser_copy_jobs,
            browser::commands::browser_copy_retry,
            browser::commands::browser_copy_pause,
            browser::commands::browser_copy_resume,
            browser::commands::browser_resume_stalled,
            browser::commands::browser_mkdir,
            browser::commands::browser_rename,
            browser::commands::browser_delete,
            browser::commands::browser_open,
            browser::commands::browser_set_user,
            browser::commands::browser_set_last,
            browser::commands::browser_set_finish_notifications,
            browser::commands::browser_config,
            browser::commands::browser_known_hosts,
            browser::commands::browser_forget_host_key,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application");

    app.run(|app_handle, event| {
        if matches!(
            event,
            tauri::RunEvent::ExitRequested { .. } | tauri::RunEvent::Exit
        ) {
            checkpoint_and_pause_for_shutdown(app_handle);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression for the TailDrop 0.14.0-on-Omarchy crash
    /// ("Could not create default EGL display: EGL_BAD_PARAMETER" abort in
    /// WebKitWebProcess): the in-process workaround must apply when the
    /// variables are unset and must NEVER overwrite a user-set value —
    /// clobbering a deliberate `WEBKIT_DISABLE_DMABUF_RENDERER=0` (or any
    /// tuning like `=1`-vs-empty) would silently change a working setup.
    #[test]
    fn webkit_env_workaround_sets_when_unset_never_overwrites() {
        assert_eq!(webkit_env_decision(None), Some("1"));
        assert_eq!(webkit_env_decision(Some("0")), None);
        assert_eq!(webkit_env_decision(Some("1")), None);
        assert_eq!(webkit_env_decision(Some("")), None);
    }

    /// Reopen-finding regression: the staging-recovery payload (command AND
    /// event use this shape) must serialize as `{ dirs: [...] }` with
    /// camelCase fields — the exact shape the frontend's
    /// `isStagingRecoveryEvent` guard and `result.dirs.length` access expect.
    /// A bare array previously made both routes fail silently.
    #[test]
    fn staging_recovery_payload_matches_frontend_contract() {
        let payload = StagingRecoveryFound {
            dirs: vec![receipts::StagingDir {
                path: "/tmp/taildrop-accept-abc".to_string(),
                files: vec![receipts::StagingFile {
                    name: "photo.jpg".to_string(),
                    size: 42,
                }],
            }],
        };
        let json = serde_json::to_value(&payload).unwrap();
        assert!(
            json.get("dirs").is_some_and(|d| d.is_array()),
            "payload must be an object with a dirs array, got: {}",
            json
        );
        let dir0 = &json["dirs"][0];
        assert_eq!(dir0["path"], "/tmp/taildrop-accept-abc");
        assert_eq!(dir0["files"][0]["name"], "photo.jpg");
        assert_eq!(dir0["files"][0]["size"], 42);
        // A bare array is exactly the regression — assert the object form.
        assert!(json.is_object(), "must not serialize as a bare array");
    }

    fn file(name: &str, size: u64) -> tailscale::IncomingFile {
        tailscale::IncomingFile {
            name: name.to_string(),
            size,
            peer_name: None,
            landing_id: None,
        }
    }

    #[test]
    fn lists_differ_detects_landing_id_change() {
        let mut drained = file("b.txt", 10);
        drained.landing_id = Some("land-1".to_string());
        let fresh_daemon = file("b.txt", 10);
        assert!(
            incoming_lists_differ(&[drained], &[fresh_daemon]),
            "fresh daemon arrival with same name/size must differ from prior CLI landing"
        );
    }

    #[test]
    fn lists_differ_detects_new_and_removed_files() {
        let a = [file("a.txt", 10)];
        assert!(incoming_lists_differ(
            &a,
            &[file("a.txt", 10), file("b.txt", 5)]
        ));
        assert!(incoming_lists_differ(
            &[file("a.txt", 10), file("b.txt", 5)],
            &a
        ));
    }

    #[test]
    fn lists_differ_detects_size_change() {
        assert!(incoming_lists_differ(
            &[file("a.txt", 10)],
            &[file("a.txt", 11)]
        ));
    }

    #[test]
    fn lists_differ_ignores_order_and_peer_name() {
        let a = [file("a.txt", 10), file("b.txt", 5)];
        let mut b = [file("b.txt", 5), file("a.txt", 10)];
        b[1].peer_name = Some("peer".to_string());
        assert!(!incoming_lists_differ(&a, &b));
    }

    #[test]
    fn lists_differ_counts_duplicates() {
        assert!(incoming_lists_differ(
            &[file("a.txt", 10)],
            &[file("a.txt", 10), file("a.txt", 10)]
        ));
    }

    // ============================================================
    // A2 (TAILDROP-FIXES-20261104): latest receive-settings request wins
    // ============================================================

    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
    use std::sync::{Arc, Mutex};

    type WriteLog = Arc<Mutex<Vec<(String, bool)>>>;
    type ErrorLog = Arc<Mutex<Vec<String>>>;

    fn recording_hooks() -> (WriteLog, ErrorLog, Arc<AtomicU64>) {
        (
            Arc::new(Mutex::new(Vec::new())),
            Arc::new(Mutex::new(Vec::new())),
            Arc::new(AtomicU64::new(0)),
        )
    }

    /// R2 production-shaped writer: performs the revision check inside its
    /// (simulated) critical section and stores values only when the request
    /// is still the latest submission. Returns `true` if the values were
    /// stored (writer-phase applied); the separate commit closure decides
    /// whether error/readiness/return effects are applied.
    fn checked_write(
        counter: &Arc<AtomicU64>,
        submitted_revision: u64,
        log: &WriteLog,
    ) -> impl FnOnce(&str, bool) -> bool + 'static {
        let counter = counter.clone();
        let log = log.clone();
        move |dir, aa| {
            let applied = settings_revision_outcome(&counter, submitted_revision);
            if applied {
                log.lock().unwrap().push((dir.to_string(), aa));
            }
            applied
        }
    }

    /// Guard-disabled writer: every request looks latest and stores
    /// unconditionally, reproducing the BASELINE no-ordering behavior for
    /// the semantic guard-disable controls.
    fn unchecked_write(log: &WriteLog) -> impl FnOnce(&str, bool) -> bool + 'static {
        let log = log.clone();
        move |dir, aa| {
            log.lock().unwrap().push((dir.to_string(), aa));
            true // applied: always
        }
    }

    /// R2 commit shorthand for tests that always accept the validation
    /// result (no re-check — used in tests where the writer already
    /// controls the ordering and the commit just relays).
    fn current_commit(
        counter: &Arc<AtomicU64>,
        submitted_revision: u64,
        errors: &ErrorLog,
        readies: &Arc<AtomicU64>,
    ) -> impl FnOnce(Result<String, String>) -> Result<(), String> + 'static {
        let counter = counter.clone();
        let errors = errors.clone();
        let readies = readies.clone();
        move |validation| {
            let still_current = counter.load(AtomicOrdering::SeqCst) == submitted_revision + 1;
            if !still_current {
                return Ok(());
            }
            if let Err(msg) = &validation {
                errors.lock().unwrap().push(msg.to_string());
            }
            readies.fetch_add(1, AtomicOrdering::SeqCst);
            validation.map(|_| ())
        }
    }

    /// Guard-disabled commit: every request appears still_current at commit
    /// time, reproducing the old stale-error/early-readiness behaviour.
    fn unchecked_commit(
        errors: &ErrorLog,
        readies: &Arc<AtomicU64>,
    ) -> impl FnOnce(Result<String, String>) -> Result<(), String> + 'static {
        let errors = errors.clone();
        let readies = readies.clone();
        move |validation| {
            if let Err(msg) = &validation {
                errors.lock().unwrap().push(msg.to_string());
            }
            readies.fetch_add(1, AtomicOrdering::SeqCst);
            validation.map(|_| ())
        }
    }

    /// A2 core: hold A's validation open, submit and finish B, then release
    /// A — B must stay authoritative (an older request whose validation
    /// finishes later must not overwrite a newer destination, and must not
    /// emit an obsolete validation error).
    #[tokio::test]
    async fn a2_stale_request_never_overwrites_newer() {
        let counter = Arc::new(AtomicU64::new(0));
        let (writes, errors, readies) = recording_hooks();
        // Shared settings lock: submission uses the REAL synchronized
        // production admission helper (same mechanism as set_receive_settings).
        let state = Arc::new(RwLock::new(ReceiveSettings::new(
            String::new(),
            false,
            None,
        )));

        let (hold_tx, hold_rx) = tokio::sync::oneshot::channel::<()>();
        let rev_a = admit_receive_settings_revision(&state, &counter); // 0
        let fut_a = apply_receive_settings_ordered(
            "/dir/A".to_string(),
            false,
            move || async move {
                hold_rx.await.map_err(|e| e.to_string())?;
                Ok("canonical-A".to_string())
            },
            checked_write(&counter, rev_a, &writes),
            current_commit(&counter, rev_a, &errors, &readies),
        );

        // B submits while A's validation is still in flight, and completes.
        let rev_b = admit_receive_settings_revision(&state, &counter); // 1
        let result_b = apply_receive_settings_ordered(
            "/dir/B".to_string(),
            true,
            || async { Ok("canonical-B".to_string()) },
            checked_write(&counter, rev_b, &writes),
            current_commit(&counter, rev_b, &errors, &readies),
        )
        .await;
        assert_eq!(result_b, Ok(()));

        // Now A's validation completes (late). It must be a no-op.
        assert!(hold_tx.send(()).is_ok());
        assert_eq!(fut_a.await, Ok(()));

        // B stays authoritative on every axis: values, auto-accept, error.
        assert_eq!(
            *writes.lock().unwrap(),
            vec![("/dir/B".to_string(), true)],
            "the NEWER request's values must be the lasting ones"
        );
        assert!(
            errors.lock().unwrap().is_empty(),
            "an obsolete validation outcome must never emit an error"
        );
        assert_eq!(
            readies.load(AtomicOrdering::SeqCst),
            1,
            "the readiness gate opens exactly once, for the latest request"
        );
    }

    /// A2: older-invalid / newer-valid — the stale request's error message
    /// must never surface after the newer valid request applied.
    #[tokio::test]
    async fn a2_older_invalid_never_emits_after_newer_valid() {
        let counter = Arc::new(AtomicU64::new(0));
        let (writes, errors, readies) = recording_hooks();
        // Shared settings lock: submission uses the REAL synchronized
        // production admission helper (same mechanism as set_receive_settings).
        let state = Arc::new(RwLock::new(ReceiveSettings::new(
            String::new(),
            false,
            None,
        )));

        let (hold_tx, hold_rx) = tokio::sync::oneshot::channel::<()>();
        let rev_a = admit_receive_settings_revision(&state, &counter);
        let fut_a = apply_receive_settings_ordered(
            "/dir/A".to_string(),
            false,
            move || async move {
                hold_rx.await.map_err(|e| e.to_string())?;
                Err("Directory '/dir/A' does not exist".to_string())
            },
            checked_write(&counter, rev_a, &writes),
            current_commit(&counter, rev_a, &errors, &readies),
        );

        let rev_b = admit_receive_settings_revision(&state, &counter);
        let result_b = apply_receive_settings_ordered(
            "/dir/B".to_string(),
            true,
            || async { Ok("canonical-B".to_string()) },
            checked_write(&counter, rev_b, &writes),
            current_commit(&counter, rev_b, &errors, &readies),
        )
        .await;
        assert_eq!(result_b, Ok(()));

        assert!(hold_tx.send(()).is_ok());
        // The STALE request's own return value is suppressed too.
        assert_eq!(fut_a.await, Ok(()), "stale outcome must be a silent no-op");

        assert_eq!(*writes.lock().unwrap(), vec![("/dir/B".to_string(), true)]);
        assert!(
            errors.lock().unwrap().is_empty(),
            "no obsolete invalid-directory error may be emitted"
        );
        assert_eq!(readies.load(AtomicOrdering::SeqCst), 1);
    }

    /// A2: older-valid / newer-INVALID — the newer request still applies its
    /// values (invalid-directory semantics: values stored so the loop's
    /// persistent error can surface) and emits ITS error; the stale older
    /// request contributes nothing.
    #[tokio::test]
    async fn a2_newer_invalid_applies_values_and_emits_its_own_error() {
        let counter = Arc::new(AtomicU64::new(0));
        let (writes, errors, readies) = recording_hooks();
        // Shared settings lock: submission uses the REAL synchronized
        // production admission helper (same mechanism as set_receive_settings).
        let state = Arc::new(RwLock::new(ReceiveSettings::new(
            String::new(),
            false,
            None,
        )));

        let (hold_tx, hold_rx) = tokio::sync::oneshot::channel::<()>();
        let rev_a = admit_receive_settings_revision(&state, &counter);
        let fut_a = apply_receive_settings_ordered(
            "/dir/A".to_string(),
            false,
            move || async move {
                hold_rx.await.map_err(|e| e.to_string())?;
                Ok("canonical-A".to_string())
            },
            checked_write(&counter, rev_a, &writes),
            current_commit(&counter, rev_a, &errors, &readies),
        );

        let rev_b = admit_receive_settings_revision(&state, &counter);
        let result_b = apply_receive_settings_ordered(
            "/dir/B".to_string(),
            false,
            || async { Err("Directory '/dir/B' does not exist".to_string()) },
            checked_write(&counter, rev_b, &writes),
            current_commit(&counter, rev_b, &errors, &readies),
        )
        .await;
        assert_eq!(
            result_b,
            Err("Directory '/dir/B' does not exist".to_string())
        );

        assert!(hold_tx.send(()).is_ok());
        assert_eq!(fut_a.await, Ok(()));

        // The newer (invalid) request's values are the lasting ones — exactly
        // the established invalid-directory semantics (persistent error
        // surfacing), and its OWN error is the one emitted.
        assert_eq!(*writes.lock().unwrap(), vec![("/dir/B".to_string(), false)]);
        assert_eq!(
            *errors.lock().unwrap(),
            vec!["Directory '/dir/B' does not exist".to_string()]
        );
        assert_eq!(readies.load(AtomicOrdering::SeqCst), 1);
    }

    /// A2 targeted guard-disable control: the SAME production core with the
    /// staleness guard neutered (every request appears latest) reproduces the
    /// BASELINE pre-fix behavior — the older, slower-validating request
    /// overwrites the newer destination. This proves the ordering tests fail
    /// without the fix (the baseline race is real and the guard is what
    /// stops it).
    #[tokio::test]
    async fn a2_guard_disabled_reproduces_baseline_overwrite() {
        let (writes, errors, readies) = recording_hooks();
        let (hold_tx, hold_rx) = tokio::sync::oneshot::channel::<()>();
        let fut_a = apply_receive_settings_ordered(
            "/dir/A".to_string(),
            false,
            move || async move {
                hold_rx.await.map_err(|e| e.to_string())?;
                Ok("canonical-A".to_string())
            },
            unchecked_write(&writes), // guard disabled: A always looks latest
            unchecked_commit(&errors, &readies), // commit guard disabled too
        );

        let result_b = apply_receive_settings_ordered(
            "/dir/B".to_string(),
            true,
            || async { Ok("canonical-B".to_string()) },
            unchecked_write(&writes), // guard disabled: B always looks latest
            unchecked_commit(&errors, &readies),
        )
        .await;
        assert_eq!(result_b, Ok(()));

        assert!(hold_tx.send(()).is_ok());
        assert_eq!(fut_a.await, Ok(()));

        // Baseline semantics: A (slow validation) overwrites B — the bug the
        // ordering guard removes. The assertion documents that without the
        // guard, the OLDER request's values win.
        assert_eq!(
            *writes.lock().unwrap(),
            vec![("/dir/B".to_string(), true), ("/dir/A".to_string(), false)],
            "guard-disabled control must reproduce the baseline overwrite"
        );
        assert_eq!(readies.load(AtomicOrdering::SeqCst), 2);
    }

    /// R1 (terminal repro): the OLD code's freshness check ran OUTSIDE the
    /// writer — a scheduler interruption between the check and the state
    /// store let a NEWER submission be overwritten by a stale request that
    /// finished later, and its obsolete error emitted. The new contract runs
    /// the whole decision+store inside ONE critical section, so the closest
    /// remaining interleaving is: the decision passes (A is current), the
    /// section pauses, B submits and applies (blocked on the same lock), A
    /// stores transiently on resume, and the end-of-section re-check
    /// suppresses A's obsolete error. B's lock-serialized store is final.
    #[tokio::test]
    async fn a2_submission_during_critical_section_older_invalid_never_wins_or_emits() {
        let counter = Arc::new(AtomicU64::new(1)); // A (rev 0) already submitted
        let state = Arc::new(Mutex::new(String::new()));
        // Admission lock: the REAL synchronized production helper requires
        // the shared settings RwLock (this test models the writer/commit
        // critical section with a separate Mutex, but exercises the genuine
        // production submission mechanism through the helper).
        let admission_state = Arc::new(RwLock::new(ReceiveSettings::new(
            String::new(),
            false,
            None,
        )));
        let errors = Arc::new(Mutex::new(Vec::<String>::new()));
        let readies = Arc::new(AtomicU64::new(0));
        let (a_paused_tx, a_paused_rx) = std::sync::mpsc::channel::<()>();
        let (resume_a_tx, resume_a_rx) = std::sync::mpsc::channel::<()>();

        let counter_a = counter.clone();
        let state_a = state.clone();
        let errors_a = errors.clone();
        let readies_a = readies.clone();
        // Separate clone for the writer closure (counter_a stays for commit)
        let counter_a_writer = counter_a.clone();
        let a = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            // Hook: pause after write() returns, before commit().
            // This is the exact interleaving window the terminal's exact-writer
            // probe targets: the writer lock is released, the frozen-outcome
            // code let an obsolete effect escape past here.
            TERMINAL_AFTER_SETTINGS_WRITE.with(|h| {
                *h.borrow_mut() = Some(Box::new(move || {
                    a_paused_tx.send(()).unwrap();
                    resume_a_rx
                        .recv_timeout(std::time::Duration::from_secs(10))
                        .unwrap();
                }));
            });
            runtime.block_on(apply_receive_settings_ordered(
                "/dir/A".to_string(),
                false,
                || async { Err("obsolete A error".to_string()) as Result<String, String> },
                move |dir, _aa| {
                    let mut settings = state_a.lock().unwrap();
                    let applied = counter_a_writer.load(AtomicOrdering::SeqCst) == 1;
                    if applied {
                        *settings = dir.to_string();
                    }
                    applied
                },
                move |validation| {
                    // R2: commit-phase re-check — A was superseded if B
                    // submitted during the pause above.
                    let still_current = counter_a.load(AtomicOrdering::SeqCst) == 1;
                    if !still_current {
                        return Ok(());
                    }
                    if let Err(msg) = &validation {
                        errors_a.lock().unwrap().push(msg.to_string());
                    }
                    readies_a.fetch_add(1, AtomicOrdering::SeqCst);
                    validation.map(|_| ())
                },
            ))
        });

        a_paused_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();

        // B submits while A is paused at the hook — B's writer and commit
        // run immediately (no lock contention since A's writer released the
        // lock before the hook). B is the latest submission.
        let rev_b = admit_receive_settings_revision(&admission_state, &counter); // 1
        let counter_b = counter.clone();
        // Separate clone for the writer closure (counter_b stays for commit)
        let counter_b_writer = counter_b.clone();
        let state_b = state.clone();
        let readies_b = readies.clone();
        let result_b = apply_receive_settings_ordered(
            "/dir/B".to_string(),
            true,
            || async { Ok("/dir/B".to_string()) },
            move |dir, _aa| {
                let mut settings = state_b.lock().unwrap();
                let applied = settings_revision_outcome(&counter_b_writer, rev_b);
                if applied {
                    *settings = dir.to_string();
                }
                applied
            },
            move |validation| {
                let still_current = counter_b.load(AtomicOrdering::SeqCst) == rev_b + 1;
                if !still_current {
                    return Ok(());
                }
                readies_b.fetch_add(1, AtomicOrdering::SeqCst);
                validation.map(|_| ())
            },
        )
        .await;
        assert_eq!(result_b, Ok(()));

        // Resume A — its commit re-check sees counter != 1 → suppresses.
        resume_a_tx.send(()).unwrap();
        let result_a = a.join().expect("A panicked");

        assert_eq!(
            result_a,
            Ok(()),
            "superseded request must be a silent no-op"
        );
        assert_eq!(result_b, Ok(()));
        assert_eq!(
            *state.lock().unwrap(),
            "/dir/B",
            "a stale in-section store must never be the final destination"
        );
        assert!(
            errors.lock().unwrap().is_empty(),
            "an obsolete A validation error must never emit"
        );
        assert_eq!(
            readies.load(AtomicOrdering::SeqCst),
            1,
            "readiness opens once, for the NEWEST request's commit (A is superseded)"
        );
    }

    /// R2: the same commit-phase interleaving with the OTHER
    /// validity order — A VALID (decided, then paused inside its critical
    /// section), B INVALID submitted and applied meanwhile. B's stored
    /// values and B's OWN error stay authoritative; A's transient store is
    /// corrected by B's lock-serialized store, and A stays a silent no-op.
    #[tokio::test]
    async fn a2_submission_during_critical_section_newer_invalid_wins() {
        let counter = Arc::new(AtomicU64::new(1));
        let state = Arc::new(Mutex::new(String::new()));
        // Admission lock: the REAL synchronized production helper requires
        // the shared settings RwLock (this test models the writer/commit
        // critical section with a separate Mutex, but exercises the genuine
        // production submission mechanism through the helper).
        let admission_state = Arc::new(RwLock::new(ReceiveSettings::new(
            String::new(),
            false,
            None,
        )));
        let errors = Arc::new(Mutex::new(Vec::<String>::new()));
        let (a_paused_tx, a_paused_rx) = std::sync::mpsc::channel::<()>();
        let (resume_a_tx, resume_a_rx) = std::sync::mpsc::channel::<()>();

        let counter_a = counter.clone();
        let state_a = state.clone();
        let errors_a = errors.clone();
        // Separate clone for the writer closure (counter_a stays for commit)
        let counter_a_writer = counter_a.clone();
        let a = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            // Hook: pause after write() returns, before commit().
            TERMINAL_AFTER_SETTINGS_WRITE.with(|h| {
                *h.borrow_mut() = Some(Box::new(move || {
                    a_paused_tx.send(()).unwrap();
                    resume_a_rx
                        .recv_timeout(std::time::Duration::from_secs(10))
                        .unwrap();
                }));
            });
            runtime.block_on(apply_receive_settings_ordered(
                "/dir/A".to_string(),
                false,
                || async { Ok("canonical-A".to_string()) },
                move |dir, _aa| {
                    let mut settings = state_a.lock().unwrap();
                    let applied = counter_a_writer.load(AtomicOrdering::SeqCst) == 1;
                    if applied {
                        *settings = dir.to_string();
                    }
                    applied
                },
                move |validation| {
                    let still_current = counter_a.load(AtomicOrdering::SeqCst) == 1;
                    if !still_current {
                        return Ok(());
                    }
                    if let Err(msg) = &validation {
                        errors_a.lock().unwrap().push(msg.to_string());
                    }
                    validation.map(|_| ())
                },
            ))
        });

        a_paused_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();

        let rev_b = admit_receive_settings_revision(&admission_state, &counter); // 1
        let counter_b = counter.clone();
        // Separate clone for the writer closure (counter_b stays for commit)
        let counter_b_writer = counter_b.clone();
        let state_b = state.clone();
        let errors_b = errors.clone();
        let result_b = apply_receive_settings_ordered(
            "/dir/B".to_string(),
            false,
            || async { Err("Directory '/dir/B' does not exist".to_string()) },
            move |dir, _aa| {
                let mut settings = state_b.lock().unwrap();
                let applied = settings_revision_outcome(&counter_b_writer, rev_b);
                if applied {
                    *settings = dir.to_string();
                }
                applied
            },
            move |validation| {
                let still_current = counter_b.load(AtomicOrdering::SeqCst) == rev_b + 1;
                if !still_current {
                    return Ok(());
                }
                if let Err(msg) = &validation {
                    errors_b.lock().unwrap().push(msg.to_string());
                }
                validation.map(|_| ())
            },
        )
        .await;
        assert_eq!(
            result_b,
            Err("Directory '/dir/B' does not exist".to_string()),
            "the invalid NEWER request returns its own error to its caller"
        );

        resume_a_tx.send(()).unwrap();
        let result_a = a.join().expect("A panicked");
        assert_eq!(
            result_a,
            Ok(()),
            "superseded request must be a silent no-op"
        );
        assert_eq!(
            *state.lock().unwrap(),
            "/dir/B",
            "the newer (invalid, per established stored-values semantics) destination is the lasting one"
        );
        assert_eq!(
            *errors.lock().unwrap(),
            vec!["Directory '/dir/B' does not exist".to_string()],
            "only the NEWER request's own error is emitted"
        );
    }

    /// R2 (terminal 1518 exact regression #1): the production writer +
    /// production commit closures, with the scheduler hook pausing between
    /// write and commit. Older INVALID A writes /dir/A and pauses; newer
    /// VALID B submits, validates, writes /dir/B and commits successfully.
    /// Resumed A must be a SILENT no-op: no obsolete error, Ok return,
    /// readiness untouched, final destination B.
    #[test]
    fn a2_terminal1518_obsolete_error_after_newer_valid_completed() {
        let counter = Arc::new(AtomicU64::new(1)); // A (rev 0) already submitted
        let state = Arc::new(RwLock::new(ReceiveSettings::new(
            String::new(),
            false,
            None,
        )));
        let errors = Arc::new(Mutex::new(Vec::<String>::new()));
        let ready = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (paused_tx, paused_rx) = std::sync::mpsc::channel::<()>();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel::<()>();

        let ca = counter.clone();
        let sa = state.clone();
        let ea = errors.clone();
        let ra = ready.clone();
        // The writer closure consumes its own clones; the commit closure
        // keeps the originals (each closure gets exactly what it needs).
        let ca_writer = ca.clone();
        let sa_writer = sa.clone();
        let a = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            TERMINAL_AFTER_SETTINGS_WRITE.with(|h| {
                *h.borrow_mut() = Some(Box::new(move || {
                    paused_tx.send(()).unwrap();
                    resume_rx
                        .recv_timeout(std::time::Duration::from_secs(10))
                        .unwrap();
                }));
            });
            // Exact production writer + commit shapes (extracted from
            // set_receive_settings; only the statics are rebound).
            runtime.block_on(apply_receive_settings_ordered(
                "/dir/A".to_string(),
                false,
                || async { Err("obsolete A validation error".to_string()) },
                move |dir, aa| {
                    let mut settings = sa_writer
                        .write()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let applied = settings_revision_outcome(&ca_writer, 0);
                    if applied {
                        settings.save_dir = dir.to_string();
                        settings.auto_accept = aa;
                    }
                    applied
                },
                move |validation| {
                    let _settings = sa.write().unwrap_or_else(|poisoned| poisoned.into_inner());
                    let still_current = ca.load(AtomicOrdering::SeqCst) == 1;
                    if !still_current {
                        return Ok(());
                    }
                    if let Err(msg) = &validation {
                        ea.lock().unwrap().push(msg.to_string());
                    }
                    ra.store(true, AtomicOrdering::Release);
                    validation.map(|_| ())
                },
            ))
        });
        paused_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();

        // B submits and FULLY completes while A is paused at the hook.
        // Admission goes through the REAL synchronized production helper
        // (A's writer released the lock before the hook, so B is admitted
        // immediately — same schedule as the terminal repro).
        let b_rev = admit_receive_settings_revision(&state, &counter); // 1
        let cb = counter.clone();
        let sb = state.clone();
        let rb = ready.clone();
        // Writer consumes clones; commit keeps originals.
        let cb_writer = cb.clone();
        let sb_writer = sb.clone();
        let b = {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            runtime.block_on(apply_receive_settings_ordered(
                "/dir/B".to_string(),
                true,
                || async { Ok("/dir/B".to_string()) },
                move |dir, aa| {
                    let mut settings = sb_writer
                        .write()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let applied = settings_revision_outcome(&cb_writer, b_rev);
                    if applied {
                        settings.save_dir = dir.to_string();
                        settings.auto_accept = aa;
                    }
                    applied
                },
                move |validation| {
                    let _settings = sb.write().unwrap_or_else(|poisoned| poisoned.into_inner());
                    let still_current = cb.load(AtomicOrdering::SeqCst) == b_rev + 1;
                    if !still_current {
                        return Ok(());
                    }
                    rb.store(true, AtomicOrdering::Release);
                    validation.map(|_| ())
                },
            ))
        };
        assert_eq!(b, Ok(()));
        {
            let s = state.read().unwrap();
            assert_eq!((s.save_dir.as_str(), s.auto_accept), ("/dir/B", true));
        }
        // Resume A — its commit phase re-checks the revision and suppresses.
        resume_tx.send(()).unwrap();
        let result_a = a.join().unwrap();
        assert!(
            errors.lock().unwrap().is_empty(),
            "obsolete A error must NOT be emitted AFTER newer valid B fully completed"
        );
        assert_eq!(
            result_a,
            Ok(()),
            "superseded A must return silent success, not obsolete validation failure"
        );
    }

    /// R2 (terminal 1518 exact regression #2): initial-first A writes and
    /// pauses at the hook with readiness still closed; B submits and its
    /// async validation is HELD. A's commit re-check sees the newer
    /// submission and must NOT open the receive gate; only B's post-
    /// validation commit opens it.
    #[test]
    fn a2_terminal1518_stale_initial_completion_opens_gate_while_newest_validation_pending() {
        let counter = Arc::new(AtomicU64::new(1)); // A (rev 0) already submitted
        let state = Arc::new(RwLock::new(ReceiveSettings::new(
            String::new(),
            false,
            None,
        )));
        let ready = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (paused_tx, paused_rx) = std::sync::mpsc::channel::<()>();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel::<()>();

        let ca = counter.clone();
        let sa = state.clone();
        let ra = ready.clone();
        // Writer consumes clones; commit keeps originals.
        let ca_writer = ca.clone();
        let sa_writer = sa.clone();
        let a = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            TERMINAL_AFTER_SETTINGS_WRITE.with(|h| {
                *h.borrow_mut() = Some(Box::new(move || {
                    paused_tx.send(()).unwrap();
                    resume_rx
                        .recv_timeout(std::time::Duration::from_secs(10))
                        .unwrap();
                }));
            });
            runtime.block_on(apply_receive_settings_ordered(
                "/dir/A".to_string(),
                false,
                || async { Ok("/dir/A".to_string()) },
                move |dir, aa| {
                    let mut settings = sa_writer
                        .write()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let applied = settings_revision_outcome(&ca_writer, 0);
                    if applied {
                        settings.save_dir = dir.to_string();
                        settings.auto_accept = aa;
                    }
                    applied
                },
                move |validation| {
                    let _settings = sa.write().unwrap_or_else(|poisoned| poisoned.into_inner());
                    let still_current = ca.load(AtomicOrdering::SeqCst) == 1;
                    if !still_current {
                        return Ok(());
                    }
                    ra.store(true, AtomicOrdering::Release);
                    validation.map(|_| ())
                },
            ))
        });
        paused_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();

        // B submits while A is paused; B's validation is HELD. Admission
        // uses the REAL synchronized production helper (the lock is free
        // while A waits at the hook, so B is admitted immediately).
        let b_rev = admit_receive_settings_revision(&state, &counter); // 1
        let (validated_tx, validated_rx) = tokio::sync::oneshot::channel::<()>();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let cb = counter.clone();
        let sb = state.clone();
        let rb = ready.clone();
        // Writer consumes clones; commit keeps originals.
        let cb_writer = cb.clone();
        let sb_writer = sb.clone();
        let b = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            runtime.block_on(apply_receive_settings_ordered(
                "/dir/B".to_string(),
                true,
                || async move {
                    entered_tx.send(()).unwrap();
                    validated_rx.await.unwrap();
                    Ok("/dir/B".to_string())
                },
                move |dir, aa| {
                    let mut settings = sb_writer
                        .write()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let applied = settings_revision_outcome(&cb_writer, b_rev);
                    if applied {
                        settings.save_dir = dir.to_string();
                        settings.auto_accept = aa;
                    }
                    applied
                },
                move |validation| {
                    let _settings = sb.write().unwrap_or_else(|poisoned| poisoned.into_inner());
                    let still_current = cb.load(AtomicOrdering::SeqCst) == b_rev + 1;
                    if !still_current {
                        return Ok(());
                    }
                    rb.store(true, AtomicOrdering::Release);
                    validation.map(|_| ())
                },
            ))
        });
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();
        // Resume A while B's validation is still held.
        resume_tx.send(()).unwrap();
        let result_a = a.join().unwrap();
        assert_eq!(result_a, Ok(()), "superseded A returns silent success");
        let ready_before_latest_validation = ready.load(AtomicOrdering::Acquire);
        let destination_before_latest_validation = {
            let s = state.read().unwrap();
            (s.save_dir.clone(), s.auto_accept)
        };
        // Release B's validation, then B's commit opens the gate.
        validated_tx.send(()).unwrap();
        assert_eq!(b.join().unwrap(), Ok(()));
        assert!(
            !ready_before_latest_validation,
            "initial readiness must NOT open from obsolete A while newest B validation is held"
        );
        assert_eq!(
            destination_before_latest_validation,
            ("/dir/A".to_string(), false)
        );
        assert!(
            ready.load(AtomicOrdering::Acquire),
            "B's post-validation commit opens the gate"
        );
    }

    /// A2 (TAILDROP-OWNER-A2-ONE-EXTRA-20261104): the terminal-1526
    /// post-freshness-load window, valid A. A's commit has passed its ACTUAL
    /// freshness load and holds the settings write lock; B attempts to
    /// SUBMIT. Synchronized admission blocks B at the lock — B acquires NO
    /// revision and enters NO validation while A's commit holds
    /// synchronization. A's commit then completes as the still-newest
    /// admitted request (opening readiness legitimately); only afterwards is
    /// B admitted, and B's validation/readiness/error outcomes are proven —
    /// B wins the final destination.
    #[test]
    fn a2_owner1526_postload_admission_blocked_until_commit_ends_valid_a() {
        let counter = Arc::new(AtomicU64::new(0));
        let state = Arc::new(RwLock::new(ReceiveSettings::new(
            String::new(),
            false,
            None,
        )));
        let errors = Arc::new(Mutex::new(Vec::<String>::new()));
        let ready = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (paused_tx, paused_rx) = std::sync::mpsc::channel::<()>();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel::<()>();

        // A admits through the REAL synchronized production helper.
        assert_eq!(admit_receive_settings_revision(&state, &counter), 0);
        let (ca, sa, ea, ra) = (
            counter.clone(),
            state.clone(),
            errors.clone(),
            ready.clone(),
        );
        // Writer consumes clones; commit keeps originals.
        let (ca_writer, sa_writer) = (ca.clone(), sa.clone());
        let a = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            runtime.block_on(apply_receive_settings_ordered(
                "/dir/A".to_string(),
                false,
                || async { Ok("/dir/A".to_string()) },
                move |dir, aa| {
                    let mut settings = sa_writer
                        .write()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let applied = settings_revision_outcome(&ca_writer, 0);
                    if applied {
                        settings.save_dir = dir.to_string();
                        settings.auto_accept = aa;
                    }
                    applied
                },
                move |validation| {
                    // Production commit body: freshness load under the lock,
                    // then — AFTER the load, BEFORE the effects — the
                    // deterministic scheduler pause (the write guard stays
                    // held for the whole pause).
                    let _settings = sa.write().unwrap_or_else(|poisoned| poisoned.into_inner());
                    let still_current = ca.load(AtomicOrdering::SeqCst) == 1;
                    if !still_current {
                        return Ok(());
                    }
                    paused_tx.send(()).unwrap();
                    resume_rx
                        .recv_timeout(std::time::Duration::from_secs(10))
                        .unwrap();
                    if let Err(msg) = &validation {
                        ea.lock().unwrap().push(msg.to_string());
                    }
                    ra.store(true, AtomicOrdering::Release);
                    validation.map(|_| ())
                },
            ))
        });
        paused_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();

        // B attempts admission while A's commit holds the lock. A barrier
        // guarantees B has ENTERED the admission call before we assert on
        // its (blocked) state — deterministic in both the fixed and the
        // admission-lock-disabled worlds.
        let (adm_enter_tx, adm_enter_rx) = std::sync::mpsc::channel::<()>();
        let (admitted_tx, admitted_rx) = std::sync::mpsc::channel::<u64>();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (validated_tx, validated_rx) = tokio::sync::oneshot::channel::<()>();
        let (cb, sb, rb) = (counter.clone(), state.clone(), ready.clone());
        let b = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            adm_enter_tx.send(()).unwrap();
            // REAL synchronized admission: blocks while A's commit holds the
            // settings write lock.
            let rev_b = admit_receive_settings_revision(&sb, &cb);
            admitted_tx.send(rev_b).unwrap();
            // Writer consumes clones; commit keeps originals.
            let (cb_writer, sb_writer) = (cb.clone(), sb.clone());
            runtime.block_on(apply_receive_settings_ordered(
                "/dir/B".to_string(),
                true,
                || async move {
                    entered_tx.send(()).unwrap();
                    validated_rx.await.unwrap();
                    Ok("/dir/B".to_string())
                },
                move |dir, aa| {
                    let mut settings = sb_writer
                        .write()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let applied = settings_revision_outcome(&cb_writer, rev_b);
                    if applied {
                        settings.save_dir = dir.to_string();
                        settings.auto_accept = aa;
                    }
                    applied
                },
                move |validation| {
                    let _settings = sb.write().unwrap_or_else(|poisoned| poisoned.into_inner());
                    let still_current = cb.load(AtomicOrdering::SeqCst) == rev_b + 1;
                    if !still_current {
                        return Ok(());
                    }
                    rb.store(true, AtomicOrdering::Release);
                    validation.map(|_| ())
                },
            ))
        });
        adm_enter_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();

        // Terminal-1526 semantics: while A holds commit synchronization, B
        // has NOT acquired a revision and has NOT entered validation.
        assert!(
            admitted_rx
                .recv_timeout(std::time::Duration::from_millis(500))
                .is_err(),
            "B's admission must be BLOCKED until A's commit ends"
        );
        assert!(
            entered_rx
                .recv_timeout(std::time::Duration::from_millis(50))
                .is_err(),
            "B must not have entered validation while A's commit holds the lock"
        );
        assert_eq!(
            counter.load(AtomicOrdering::SeqCst),
            1,
            "B must NOT have acquired a revision while A holds commit synchronization"
        );

        // Resume A — still the newest ADMITTED request (B blocked at
        // admission), so its commit completes and opens readiness.
        resume_tx.send(()).unwrap();
        assert_eq!(a.join().unwrap(), Ok(()));
        assert!(errors.lock().unwrap().is_empty(), "valid A emits no error");
        assert!(
            ready.load(AtomicOrdering::Acquire),
            "current A opens readiness at its commit"
        );

        // Only NOW is B admitted; prove its validation/readiness/error
        // outcomes and the final destination.
        assert_eq!(
            admitted_rx
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap(),
            1,
            "B is admitted only after A's commit ends"
        );
        assert_eq!(counter.load(AtomicOrdering::SeqCst), 2);
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();
        assert!(
            ready.load(AtomicOrdering::Acquire),
            "readiness open while newest B validates"
        );
        validated_tx.send(()).unwrap();
        assert_eq!(b.join().unwrap(), Ok(()));
        {
            let s = state.read().unwrap();
            assert_eq!(
                (s.save_dir.as_str(), s.auto_accept),
                ("/dir/B", true),
                "newest B wins the final destination"
            );
        }
        assert!(
            ready.load(AtomicOrdering::Acquire),
            "readiness stays open (set-once)"
        );
    }

    /// A2 (TAILDROP-OWNER-A2-ONE-EXTRA-20261104): the terminal-1526
    /// post-freshness-load window, INVALID A. Same synchronized-admission
    /// schedule as the valid-A test: B is blocked at admission while A's
    /// commit holds the lock, so A is still the newest admitted request when
    /// its commit publishes — A's OWN validation error surfaces exactly once
    /// and readiness opens at A's commit. B is admitted only afterwards and
    /// its (valid) commit wins the final destination.
    #[test]
    fn a2_owner1526_postload_admission_blocked_until_commit_ends_invalid_a() {
        let counter = Arc::new(AtomicU64::new(0));
        let state = Arc::new(RwLock::new(ReceiveSettings::new(
            String::new(),
            false,
            None,
        )));
        let errors = Arc::new(Mutex::new(Vec::<String>::new()));
        let ready = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (paused_tx, paused_rx) = std::sync::mpsc::channel::<()>();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel::<()>();

        // A admits through the REAL synchronized production helper.
        assert_eq!(admit_receive_settings_revision(&state, &counter), 0);
        let (ca, sa, ea, ra) = (
            counter.clone(),
            state.clone(),
            errors.clone(),
            ready.clone(),
        );
        // Writer consumes clones; commit keeps originals.
        let (ca_writer, sa_writer) = (ca.clone(), sa.clone());
        let a = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            runtime.block_on(apply_receive_settings_ordered(
                "/dir/A".to_string(),
                false,
                || async { Err("A validation error".to_string()) },
                move |dir, aa| {
                    let mut settings = sa_writer
                        .write()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let applied = settings_revision_outcome(&ca_writer, 0);
                    if applied {
                        settings.save_dir = dir.to_string();
                        settings.auto_accept = aa;
                    }
                    applied
                },
                move |validation| {
                    let _settings = sa.write().unwrap_or_else(|poisoned| poisoned.into_inner());
                    let still_current = ca.load(AtomicOrdering::SeqCst) == 1;
                    if !still_current {
                        return Ok(());
                    }
                    paused_tx.send(()).unwrap();
                    resume_rx
                        .recv_timeout(std::time::Duration::from_secs(10))
                        .unwrap();
                    if let Err(msg) = &validation {
                        ea.lock().unwrap().push(msg.to_string());
                    }
                    ra.store(true, AtomicOrdering::Release);
                    validation.map(|_| ())
                },
            ))
        });
        paused_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();

        let (adm_enter_tx, adm_enter_rx) = std::sync::mpsc::channel::<()>();
        let (admitted_tx, admitted_rx) = std::sync::mpsc::channel::<u64>();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (validated_tx, validated_rx) = tokio::sync::oneshot::channel::<()>();
        let (cb, sb, rb) = (counter.clone(), state.clone(), ready.clone());
        let b = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            adm_enter_tx.send(()).unwrap();
            // REAL synchronized admission: blocks while A's commit holds the
            // settings write lock.
            let rev_b = admit_receive_settings_revision(&sb, &cb);
            admitted_tx.send(rev_b).unwrap();
            // Writer consumes clones; commit keeps originals.
            let (cb_writer, sb_writer) = (cb.clone(), sb.clone());
            runtime.block_on(apply_receive_settings_ordered(
                "/dir/B".to_string(),
                true,
                || async move {
                    entered_tx.send(()).unwrap();
                    validated_rx.await.unwrap();
                    Ok("/dir/B".to_string())
                },
                move |dir, aa| {
                    let mut settings = sb_writer
                        .write()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let applied = settings_revision_outcome(&cb_writer, rev_b);
                    if applied {
                        settings.save_dir = dir.to_string();
                        settings.auto_accept = aa;
                    }
                    applied
                },
                move |validation| {
                    let _settings = sb.write().unwrap_or_else(|poisoned| poisoned.into_inner());
                    let still_current = cb.load(AtomicOrdering::SeqCst) == rev_b + 1;
                    if !still_current {
                        return Ok(());
                    }
                    rb.store(true, AtomicOrdering::Release);
                    validation.map(|_| ())
                },
            ))
        });
        adm_enter_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();

        // While A holds commit synchronization, B has NOT acquired a
        // revision nor entered validation — the terminal-1526 interleaving
        // (obsolete error / early readiness while newest B validation held)
        // cannot occur.
        assert!(
            admitted_rx
                .recv_timeout(std::time::Duration::from_millis(500))
                .is_err(),
            "B's admission must be BLOCKED until A's commit ends"
        );
        assert!(
            entered_rx
                .recv_timeout(std::time::Duration::from_millis(50))
                .is_err(),
            "B must not have entered validation while A's commit holds the lock"
        );
        assert_eq!(
            counter.load(AtomicOrdering::SeqCst),
            1,
            "B must NOT have acquired a revision while A holds commit synchronization"
        );

        // Resume A — still the newest admitted request, so its OWN error is
        // the current request's error (surfaced exactly once) and readiness
        // opens at A's commit, before B is even admitted.
        resume_tx.send(()).unwrap();
        assert_eq!(
            a.join().unwrap(),
            Err("A validation error".to_string()),
            "current A returns its own validation error"
        );
        assert_eq!(
            *errors.lock().unwrap(),
            vec!["A validation error".to_string()],
            "A's error is emitted exactly once while A is still the newest admitted request"
        );
        assert!(
            ready.load(AtomicOrdering::Acquire),
            "current A opens readiness at its commit"
        );

        // Only NOW is B admitted; its valid commit wins the destination.
        assert_eq!(
            admitted_rx
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap(),
            1,
            "B is admitted only after A's commit ends"
        );
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();
        validated_tx.send(()).unwrap();
        assert_eq!(b.join().unwrap(), Ok(()));
        {
            let s = state.read().unwrap();
            assert_eq!(
                (s.save_dir.as_str(), s.auto_accept),
                ("/dir/B", true),
                "newest B wins the final destination"
            );
        }
        assert!(
            ready.load(AtomicOrdering::Acquire),
            "readiness stays open after B's commit"
        );
    }

    // ============================================================
    // A3 (TAILDROP-FIXES-20261104): immediate recovery disclosure
    // ============================================================

    fn staging_dir(path: &str) -> receipts::StagingDir {
        receipts::StagingDir {
            path: path.to_string(),
            files: vec![],
        }
    }

    #[test]
    fn a3_staging_signature_is_sorted_and_deterministic() {
        let dirs = vec![
            staging_dir("/tmp/taildrop-accept-2"),
            staging_dir("/tmp/taildrop-accept-1"),
            staging_dir("/tmp/taildrop-accept-1"),
        ];
        let sig = staging_dir_signature(&dirs);
        assert_eq!(
            sig, "/tmp/taildrop-accept-1\u{1f}/tmp/taildrop-accept-1\u{1f}/tmp/taildrop-accept-2",
            "signature must be order-insensitive and repeatable"
        );
        assert_eq!(staging_dir_signature(&[]), "");
    }

    #[test]
    fn a3_reconcile_publishes_distinct_group_set_once_and_rearms_after_empty() {
        let mut last = String::new();
        let emitted = Mutex::new(Vec::<usize>::new());
        let dirs_ab = || vec![staging_dir("/s/apple"), staging_dir("/s/zebra")];
        let dirs_a = || vec![staging_dir("/s/apple")];
        let empty = || Vec::new();

        // First failure: publishes the group set.
        reconcile_staging_after_failure(&mut last, &dirs_ab, &|d| {
            emitted.lock().unwrap().push(d.len())
        });
        // Same groups again (repeated failures / success then failure): no
        // duplicate publication.
        reconcile_staging_after_failure(&mut last, &dirs_ab, &|d| {
            emitted.lock().unwrap().push(d.len())
        });
        assert_eq!(
            *emitted.lock().unwrap(),
            vec![2],
            "same groups: emitted once"
        );

        // A successful empty poll between failures clears the signature…
        reconcile_staging_after_failure(&mut last, &empty, &|d| {
            emitted.lock().unwrap().push(d.len())
        });
        assert_eq!(*emitted.lock().unwrap(), vec![2], "empty scan never emits");

        // …so a later DISTINCT preservation group publishes again.
        reconcile_staging_after_failure(&mut last, &dirs_a, &|d| {
            emitted.lock().unwrap().push(d.len())
        });
        assert_eq!(
            *emitted.lock().unwrap(),
            vec![2, 1],
            "distinct group after empty poll must publish once"
        );
        // And its repeats stay suppressed.
        reconcile_staging_after_failure(&mut last, &dirs_a, &|d| {
            emitted.lock().unwrap().push(d.len())
        });
        assert_eq!(*emitted.lock().unwrap(), vec![2, 1]);
    }

    #[test]
    fn a3_reconcile_never_publishes_for_empty_scans() {
        let mut last = String::new();
        let emitted = Mutex::new(0usize);
        let empty = || Vec::new();
        reconcile_staging_after_failure(&mut last, &empty, &|_| {
            *emitted.lock().unwrap() += 1;
        });
        reconcile_staging_after_failure(&mut last, &empty, &|_| {
            *emitted.lock().unwrap() += 1;
        });
        assert_eq!(*emitted.lock().unwrap(), 0);
    }

    // ============================================================
    // show_in_folder safety & cross-platform argument construction
    // ============================================================

    #[tokio::test]
    async fn show_in_folder_rejects_missing_and_empty_paths() {
        let missing = "/nonexistent/taildrop-show-in-folder-missing-path.txt";
        assert_eq!(
            resolve_show_in_folder_path(missing),
            Err(format!("File not found: {}", missing))
        );
        assert_eq!(
            show_in_folder(missing.to_string()).await,
            Err(format!("File not found: {}", missing))
        );
        assert_eq!(
            resolve_show_in_folder_path(""),
            Err("File not found: ".to_string())
        );
        assert_eq!(
            show_in_folder(String::new()).await,
            Err("File not found: ".to_string())
        );
    }

    #[test]
    fn show_in_folder_canonicalizes_relative_traversal_and_dash_filename() {
        let base = std::env::temp_dir().join(format!(
            "taildrop_test_show_in_folder_{}",
            timestamp_probe_tag()
        ));
        let sub = base.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let target = base.join("-leading-dash.txt");
        std::fs::write(&target, b"hello").unwrap();

        let uncanonical = sub.join("..").join("-leading-dash.txt");
        let resolved = resolve_show_in_folder_path(&uncanonical.to_string_lossy()).unwrap();
        assert!(resolved.is_absolute(), "resolved path must be absolute");
        assert_eq!(resolved, std::fs::canonicalize(&target).unwrap());
        assert!(
            !resolved.to_string_lossy().starts_with('-'),
            "canonicalized path must never start with '-'"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn macos_show_in_folder_args_always_include_double_dash_terminator() {
        let leading_dash = std::path::Path::new("-a");
        assert_eq!(
            macos_show_in_folder_args(leading_dash),
            vec![
                std::ffi::OsString::from("-R"),
                std::ffi::OsString::from("--"),
                std::ffi::OsString::from("-a"),
            ]
        );
        let canonical = std::path::Path::new("/Users/alice/Downloads/photo.jpg");
        assert_eq!(
            macos_show_in_folder_args(canonical),
            vec![
                std::ffi::OsString::from("-R"),
                std::ffi::OsString::from("--"),
                std::ffi::OsString::from("/Users/alice/Downloads/photo.jpg"),
            ]
        );
    }

    #[test]
    fn unix_show_in_folder_dir_returns_parent_and_never_empty() {
        assert_eq!(
            unix_show_in_folder_dir(std::path::Path::new("/tmp/downloads/file.txt")),
            std::path::Path::new("/tmp/downloads")
        );
        assert_eq!(
            unix_show_in_folder_dir(std::path::Path::new("/")),
            std::path::Path::new("/")
        );
        assert_eq!(
            unix_show_in_folder_dir(std::path::Path::new("bare-file.txt")),
            std::path::Path::new("bare-file.txt")
        );
    }

    // ============================================================
    // Staging recovery & discard (blocking offload + invariants)
    // ============================================================

    #[test]
    fn recover_staging_files_blocking_moves_records_salvaged_and_removes_empty_dir() {
        let _store_guard = receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        receipts::ReceiptStore::reset_for_tests();

        let base = std::env::temp_dir().join(format!(
            "taildrop_test_recover_empty_{}",
            timestamp_probe_tag()
        ));
        let staging = base.join("taildrop-accept-recover1");
        let save_dir = base.join("downloads");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::create_dir_all(&save_dir).unwrap();
        std::fs::write(staging.join("report.txt"), b"salvaged-bytes").unwrap();

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let staging_clone = staging.clone();
        let save_dir_clone = save_dir.clone();
        let landed = runtime
            .block_on(async move {
                tokio::task::spawn_blocking(move || {
                    recover_staging_files_blocking(&staging_clone, &save_dir_clone)
                })
                .await
                .unwrap()
            })
            .unwrap();

        assert_eq!(landed.len(), 1);
        assert_eq!(
            std::fs::read(save_dir.join("report.txt")).unwrap(),
            b"salvaged-bytes"
        );
        assert!(
            !staging.exists(),
            "provably empty staging dir must be removed after recovery"
        );

        let page = receipts::page_public(0, 10);
        assert_eq!(page.receipts.len(), 1);
        assert_eq!(page.receipts[0].filename, "report.txt");
        assert_eq!(page.receipts[0].status, "salvaged");
        assert_eq!(page.receipts[0].size, b"salvaged-bytes".len() as u64);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn recover_staging_files_blocking_preserves_non_empty_staging_dir_a1() {
        let _store_guard = receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        receipts::ReceiptStore::reset_for_tests();

        let base = std::env::temp_dir().join(format!(
            "taildrop_test_recover_nonempty_{}",
            timestamp_probe_tag()
        ));
        let staging = base.join("taildrop-accept-recover2");
        let nested = staging.join("nested-dir");
        let save_dir = base.join("downloads");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir_all(&save_dir).unwrap();
        std::fs::write(staging.join("doc.txt"), b"ok").unwrap();
        std::fs::write(nested.join("keep.txt"), b"nested").unwrap();

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let staging_clone = staging.clone();
        let save_dir_clone = save_dir.clone();
        let landed = runtime
            .block_on(async move {
                tokio::task::spawn_blocking(move || {
                    recover_staging_files_blocking(&staging_clone, &save_dir_clone)
                })
                .await
                .unwrap()
            })
            .unwrap();

        assert_eq!(landed.len(), 1);
        assert!(save_dir.join("doc.txt").exists());
        assert!(
            staging.exists() && nested.join("keep.txt").exists(),
            "A1 invariant: non-empty staging dir and nested entries must survive recovery"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn recover_staging_files_command_rejects_invalid_path_via_spawn_blocking() {
        let err = recover_staging_files("/tmp/not-a-staging-dir".to_string())
            .await
            .unwrap_err();
        assert!(err.contains("is not a preserved staging directory"));
    }

    #[test]
    fn recover_staging_files_blocking_preserves_missing_dir_error_message() {
        let missing = std::env::temp_dir().join(format!(
            "taildrop_test_recover_missing_{}",
            timestamp_probe_tag()
        ));
        let err = recover_staging_files_blocking(&missing, &std::env::temp_dir()).unwrap_err();
        assert!(
            err.starts_with(&format!(
                "Cannot read staging dir '{}': ",
                missing.display()
            )),
            "unexpected error message: {}",
            err
        );
    }

    #[test]
    fn discard_staging_dir_blocking_removes_valid_dir_and_rejects_invalid() {
        let guard = tailscale::staging_guard::StagingRootGuard::new("discard_lib");
        let valid_dir = guard.root().join("taildrop-accept-discard1");
        std::fs::create_dir_all(&valid_dir).unwrap();
        std::fs::write(valid_dir.join("a.bin"), b"123").unwrap();

        discard_staging_dir_blocking(&valid_dir.to_string_lossy()).unwrap();
        assert!(!valid_dir.exists(), "valid staging dir should be removed");

        // Missing valid-shaped dir preserves the exact error prefix.
        let err = discard_staging_dir_blocking(&valid_dir.to_string_lossy()).unwrap_err();
        assert!(
            err.starts_with(&format!(
                "Failed to discard staging dir '{}': ",
                valid_dir.display()
            )),
            "unexpected error message: {}",
            err
        );

        // Non-staging path is rejected.
        let invalid = guard.root().join("not-a-staging-dir");
        std::fs::create_dir_all(&invalid).unwrap();
        let err = discard_staging_dir_blocking(&invalid.to_string_lossy()).unwrap_err();
        assert!(
            err.contains("is not a preserved staging directory"),
            "unexpected validation error: {}",
            err
        );
        assert!(invalid.exists(), "non-staging dir must never be deleted");
    }

    #[tokio::test]
    async fn discard_staging_dir_command_offloads_and_preserves_errors() {
        // Escaping path rejected via the async Tauri command.
        let err = discard_staging_dir("/tmp/not-a-staging-dir".to_string())
            .await
            .unwrap_err();
        assert!(err.contains("is not a preserved staging directory"));

        // Non-existent valid-shaped staging dir under the real staging root
        // fails with the exact remove_dir_all error message without creating
        // anything in the staging root.
        let missing = tailscale::staging_root().join(format!(
            "taildrop-accept-nonexistent-{}",
            timestamp_probe_tag()
        ));
        let err = discard_staging_dir(missing.to_string_lossy().to_string())
            .await
            .unwrap_err();
        assert!(
            err.starts_with(&format!(
                "Failed to discard staging dir '{}': ",
                missing.display()
            )),
            "unexpected error message: {}",
            err
        );
    }

    #[cfg(unix)]
    #[test]
    fn spawn_and_supervise_reports_immediate_failure_and_detaches_running_launcher() {
        let grace = std::time::Duration::from_millis(200);
        // Immediate success exits 0 within the grace window.
        let mut ok_cmd = std::process::Command::new("/bin/sh");
        ok_cmd.args(["-c", "exit 0"]);
        spawn_and_supervise(ok_cmd, "test-ok", grace).expect("exit 0 must succeed");

        // Immediate non-zero exit returns stderr detail instead of silent success.
        let mut fail_cmd = std::process::Command::new("/bin/sh");
        fail_cmd.args(["-c", "echo 'no desktop handler' >&2; exit 3"]);
        let err = spawn_and_supervise(fail_cmd, "test-fail", grace)
            .expect_err("non-zero exit within grace window must fail");
        assert!(
            err.contains("test-fail") && err.contains("no desktop handler"),
            "error must include launcher label and stderr detail: {err}"
        );

        // Launcher still running past the bounded grace window detaches cleanly.
        let mut slow_cmd = std::process::Command::new("/bin/sh");
        slow_cmd.args(["-c", "sleep 0.5"]);
        spawn_and_supervise(slow_cmd, "test-slow", grace)
            .expect("launcher still running past grace window detaches as Ok");
    }

    #[cfg(unix)]
    #[test]
    fn supervised_detached_launcher_is_eventually_reaped() {
        let root = std::env::temp_dir().join(format!("taildrop-reaper-{}", timestamp_probe_tag()));
        std::fs::create_dir_all(&root).unwrap();
        let pid_path = root.join("pid");
        let mut command = std::process::Command::new("/bin/sh");
        command
            .args(["-c", "echo $$ > \"$1\"; sleep 0.2", "test-launcher"])
            .arg(&pid_path);
        spawn_and_supervise(command, "test-reaper", std::time::Duration::from_millis(50)).unwrap();
        let pid: libc::pid_t = std::fs::read_to_string(&pid_path)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut reaped = false;
        while std::time::Instant::now() < deadline {
            // Signal 0 probes existence without competing with the waiter's
            // waitpid call. A zombie still exists until its status is reaped.
            if unsafe { libc::kill(pid, 0) } == -1
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            {
                reaped = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        if !reaped {
            let mut status = 0;
            unsafe {
                libc::waitpid(pid, &mut status, libc::WNOHANG);
            }
        }
        let _ = std::fs::remove_dir_all(root);
        assert!(
            reaped,
            "detaching a launcher must still arrange to reap its exit status"
        );
    }

    /// Finding #17: invalid save directories (relative, missing, or carrying a
    /// cached validation error) are explicitly rejected by `require_valid_save_dir`
    /// without creating directories, and `set_receive_settings`'s ordered writer
    /// stores `validation_error` explicitly alongside `save_dir`.
    #[tokio::test]
    async fn u1_f17_invalid_save_dir_blocked_without_creating_directory() {
        let rel = format!(
            "u1-f17-relative-inbox-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let rel_err = require_valid_save_dir(&rel, None)
            .await
            .expect_err("relative path must be rejected");
        assert!(rel_err.contains("not an absolute path"), "{rel_err}");
        assert!(
            !std::path::Path::new(&rel).exists(),
            "rejected relative path must never be created"
        );

        let valid_dir = std::env::temp_dir().join(format!(
            "taildrop-u1-f17-valid-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&valid_dir).unwrap();
        let valid_str = valid_dir.to_string_lossy().to_string();

        // Holistic #8: require_valid_save_dir revalidates a recovered path
        // instead of sticking permanently on a stale cached error, while still
        // rejecting an invalid path; revalidate_shared_save_dir clears
        // validation_error and publishes the canonical path ONLY when the
        // settings revision still matches.
        let recovered = require_valid_save_dir(&valid_str, Some("rejected earlier"))
            .await
            .expect("recovered valid directory must succeed on revalidation");
        assert!(!recovered.is_empty());

        let missing_dir = valid_dir.join("external-volume");
        let missing_str = missing_dir.to_string_lossy().to_string();
        let shared = Arc::new(RwLock::new(ReceiveSettings::new(
            missing_str.clone(),
            true,
            Some("initially disconnected".to_string()),
        )));
        assert!(
            revalidate_shared_save_dir(&shared).await.is_err(),
            "still-missing volume must stay rejected"
        );
        // Volume reconnects: revalidation succeeds, clears validation_error,
        // and updates canonical path when committed_generation matches.
        std::fs::create_dir_all(&missing_dir).unwrap();
        let canonical = revalidate_shared_save_dir(&shared)
            .await
            .expect("reconnected volume must recover");
        {
            let s = shared.read().unwrap();
            assert_eq!(s.validation_error, None);
            assert_eq!(s.save_dir, canonical);
        }

        // Ordered writer records explicit validation_error on invalid path and
        // clears it (with canonical path) once a valid path is submitted.
        let state = Arc::new(RwLock::new(ReceiveSettings::new(
            String::new(),
            false,
            None,
        )));
        let counter = Arc::new(AtomicU64::new(0));
        let rev1 = admit_receive_settings_revision(&state, &counter);
        let r1 = apply_receive_settings_ordered_with_validation(
            rel.clone(),
            false,
            || validate_save_dir_path(&rel),
            |dir, aa, validation| {
                let mut s = state.write().unwrap();
                let ok = settings_revision_outcome(&counter, rev1);
                if ok {
                    match validation {
                        Ok(c) => {
                            s.save_dir = c.clone();
                            s.validation_error = None;
                        }
                        Err(e) => {
                            s.save_dir = dir.to_string();
                            s.validation_error = Some(e.clone());
                        }
                    }
                    s.auto_accept = aa;
                }
                ok
            },
            |validation| validation.map(|_| ()),
        )
        .await;
        assert!(r1.is_err());
        let (saved_dir, saved_err) = {
            let s = state.read().unwrap();
            assert!(
                s.validation_error.is_some(),
                "invalid save_dir must install explicit validation_error"
            );
            (s.save_dir.clone(), s.validation_error.clone())
        };
        assert!(require_valid_save_dir(&saved_dir, saved_err.as_deref())
            .await
            .is_err());

        let rev2 = admit_receive_settings_revision(&state, &counter);
        let valid_for_check = valid_str.clone();
        let r2 = apply_receive_settings_ordered_with_validation(
            valid_str.clone(),
            true,
            || validate_save_dir_path(&valid_for_check),
            |dir, aa, validation| {
                let mut s = state.write().unwrap();
                let ok = settings_revision_outcome(&counter, rev2);
                if ok {
                    match validation {
                        Ok(c) => {
                            s.save_dir = c.clone();
                            s.validation_error = None;
                        }
                        Err(e) => {
                            s.save_dir = dir.to_string();
                            s.validation_error = Some(e.clone());
                        }
                    }
                    s.auto_accept = aa;
                }
                ok
            },
            |validation| validation.map(|_| ()),
        )
        .await;
        assert!(r2.is_ok());
        let (saved_dir, saved_err) = {
            let s = state.read().unwrap();
            assert_eq!(s.validation_error, None);
            (s.save_dir.clone(), s.validation_error.clone())
        };
        assert!(require_valid_save_dir(&saved_dir, saved_err.as_deref())
            .await
            .is_ok());
        let _ = std::fs::remove_dir_all(&valid_dir);
    }

    /// Update-pipeline U1 (#1, #2, #7, #8): verify Cargo.lock pins
    /// `tauri-plugin-updater >= 2.14.1` so the macOS rollback, Linux AppImage
    /// guard/fallback, and Windows ShellExecuteW fixes are locked in.
    #[test]
    fn u1_updater_crate_locked_to_fixed_release() {
        let lock = include_str!("../Cargo.lock");
        let mut lines = lock.lines();
        let mut ver = None;
        while let Some(line) = lines.next() {
            if line.trim() == "name = \"tauri-plugin-updater\"" {
                if let Some(next_line) = lines.next() {
                    if let Some(rest) = next_line.trim().strip_prefix("version = \"") {
                        if let Some(v) = rest.strip_suffix('"') {
                            ver = Some(v);
                            break;
                        }
                    }
                }
            }
        }
        let ver = ver.expect("tauri-plugin-updater must appear in Cargo.lock");
        let parts: Vec<u32> = ver
            .split('.')
            .map(|p| p.parse::<u32>().expect("numeric semver component"))
            .collect();
        assert!(
            parts.len() >= 3 && (parts[0], parts[1], parts[2]) >= (2, 14, 1),
            "tauri-plugin-updater must be >= 2.14.1, found {ver}"
        );
    }

    /// Update-pipeline U1 (#3 backend): UpdateDrainGate stops admitting new
    /// transfers/staging/browser work once draining starts, awaits all active
    /// permits (including browser queued-job permits), releases permits on
    /// panic/error drops, and re-opens admission on cancel_drain.
    #[tokio::test]
    async fn u1_f3_update_drain_gate_blocks_new_work_awaits_active_and_reopens_on_cancel() {
        let gate = UpdateDrainGate::new();
        let cfg_dir =
            std::env::temp_dir().join(format!("taildrop-u1-drain-{}", timestamp_probe_tag()));
        let browser_state = browser::commands::BrowserState::new_with_drain_gate(
            cfg_dir.clone(),
            Arc::clone(&gate),
        );

        // Admit a Taildrop transfer, a staging recovery op, and a queued browser copy job.
        let p_send = gate.try_admit().expect("send admitted before drain");
        let p_staging = gate.try_admit().expect("staging admitted before drain");
        let p_job = browser_state
            .drain
            .try_admit()
            .expect("browser copy admitted before drain");
        browser_state.store_job_permit(42, p_job);
        assert_eq!(
            gate.status(),
            UpdateDrainStatus {
                draining: false,
                active_count: 3
            }
        );

        // Start drain in background; it must close admission immediately and wait.
        let gate_bg = Arc::clone(&gate);
        let progress = Arc::new(Mutex::new(Vec::<UpdateDrainStatus>::new()));
        let progress_bg = Arc::clone(&progress);
        let drain_task = tokio::spawn(async move {
            gate_bg
                .begin_drain(|st| {
                    progress_bg.lock().unwrap().push(st);
                })
                .await
        });

        // Wait until gate enters draining state.
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !gate.status().draining {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("drain must enter draining state promptly");

        // While draining, ALL new admissions (Taildrop & BrowserState) are refused.
        assert!(
            gate.try_admit().is_err(),
            "new Taildrop work must be refused"
        );
        assert!(
            browser_state.drain.try_admit().is_err(),
            "new browser mutation must be refused"
        );
        assert!(
            !drain_task.is_finished(),
            "drain must wait for active permits"
        );

        // Release permits one by one (including browser job permit & a panic drop).
        drop(p_send);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _held = p_staging;
            panic!("simulated panic while holding drain permit");
        }));
        assert_eq!(gate.status().active_count, 1);
        assert!(
            !drain_task.is_finished(),
            "must still wait for queued browser job"
        );

        drop(browser_state.take_job_permit(42));
        let drained = tokio::time::timeout(std::time::Duration::from_secs(2), drain_task)
            .await
            .expect("drain must resolve once all permits drop")
            .unwrap();
        assert!(drained, "drain returns true when active reaches 0");
        assert_eq!(
            gate.status(),
            UpdateDrainStatus {
                draining: true,
                active_count: 0
            },
            "gate stays closed after drain so no new work slips in before install/relaunch"
        );
        assert!(gate.try_admit().is_err());
        let seen = progress.lock().unwrap().clone();
        assert!(
            seen.first().map(|s| s.active_count) == Some(3)
                && seen.last().map(|s| s.active_count) == Some(0),
            "progress callbacks must observe 3 -> ... -> 0, got {seen:?}"
        );

        // Cancel re-opens admission cleanly.
        let reopened = gate.cancel_drain();
        assert_eq!(
            reopened,
            UpdateDrainStatus {
                draining: false,
                active_count: 0
            }
        );
        let p_after = gate
            .try_admit()
            .expect("admission must reopen after cancel_drain");

        // Cancelling an IN-PROGRESS drain returns false and re-opens admission.
        let gate_bg2 = Arc::clone(&gate);
        let drain_task2 = tokio::spawn(async move { gate_bg2.begin_drain(|_| {}).await });
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !gate.status().draining {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let cancelled_status = gate.cancel_drain();
        assert!(!cancelled_status.draining);
        assert_eq!(cancelled_status.active_count, 1);
        let drained2 = tokio::time::timeout(std::time::Duration::from_secs(2), drain_task2)
            .await
            .unwrap()
            .unwrap();
        assert!(!drained2, "cancelled drain must return false");
        drop(p_after);
        assert_eq!(gate.status().active_count, 0);
        let _ = std::fs::remove_dir_all(&cfg_dir);
    }

    /// Audit Bug #6 (U1): `revalidate_shared_save_dir` versions committed
    /// settings snapshots under the settings lock instead of reusing the
    /// request-admission counter, so admitting `/new`, snapshotting `/old`
    /// while `/new` validates, committing `/new`, and finishing `/old`'s
    /// validation NEVER overwrites `save_dir` back to `/old` and NEVER returns
    /// `/old` — it retries and returns `/new`.
    #[tokio::test]
    async fn u1_audit_bug6_revalidate_retries_on_committed_generation_change() {
        use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
        use tokio::sync::Notify;

        let base = std::env::temp_dir().join(format!(
            "taildrop-u1-bug6-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let old_dir = base.join("old");
        let new_dir = base.join("new");
        std::fs::create_dir_all(&old_dir).unwrap();
        std::fs::create_dir_all(&new_dir).unwrap();
        let old_str = old_dir.to_string_lossy().to_string();
        let new_str = new_dir.to_string_lossy().to_string();

        let state = Arc::new(RwLock::new(ReceiveSettings::new(
            old_str.clone(),
            true,
            None,
        )));
        let counter = Arc::new(AtomicU64::new(0));

        // 1. Admit `/new` BEFORE background revalidation runs, suspending `/new`'s validation.
        let rev_new = admit_receive_settings_revision(&state, &counter);
        let first_val_started = Arc::new(Notify::new());
        let allow_first_val_finish = Arc::new(Notify::new());
        let calls = Arc::new(AtomicUsize::new(0));

        let state_bg = Arc::clone(&state);
        let started_bg = Arc::clone(&first_val_started);
        let allow_bg = Arc::clone(&allow_first_val_finish);
        let calls_bg = Arc::clone(&calls);
        let reval_task = tokio::spawn(async move {
            revalidate_shared_save_dir_with_validator(&state_bg, move |dir| {
                let started = Arc::clone(&started_bg);
                let allow = Arc::clone(&allow_bg);
                let n = calls_bg.fetch_add(1, Ordering::SeqCst);
                async move {
                    if n == 0 {
                        started.notify_one();
                        allow.notified().await;
                    }
                    validate_save_dir_path(&dir).await
                }
            })
            .await
        });

        // 2. Background revalidation has now snapshotted `/old` AFTER `/new` was admitted.
        first_val_started.notified().await;

        // 3. `/new` commits under the settings lock, bumping committed_generation.
        {
            let new_canon = validate_save_dir_path(&new_str).await;
            let mut s = state.write().unwrap();
            assert!(settings_revision_outcome(&counter, rev_new));
            s.commit_validated(&new_str, true, &new_canon);
        }

        // 4. Release the stale `/old` validation; revalidation must detect the
        //    committed_generation bump, retry on `/new`, and return `/new`.
        allow_first_val_finish.notify_one();
        let returned = reval_task
            .await
            .unwrap()
            .expect("revalidation must succeed against committed /new");
        let expected_new = validate_save_dir_path(&new_str).await.unwrap();
        assert_eq!(
            returned, expected_new,
            "revalidation must return committed /new, not stale /old"
        );
        assert_eq!(
            state.read().unwrap().save_dir,
            expected_new,
            "shared save_dir must stay at committed /new"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "revalidation must have retried once after committed_generation changed"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Bug #5 (P0): `UpdateDrainGate::begin_drain` must pin and enable its
    /// `Notify::notified()` future BEFORE inspecting state so dropping the last
    /// `DrainPermit` (or calling `cancel_drain`) inside the synchronous
    /// `on_progress` callback between lock release and `notified.await` can
    /// never lose the wakeup and deadlock.
    #[tokio::test]
    async fn audit_bug5_update_drain_no_lost_wakeup_during_progress_callback() {
        let gate = UpdateDrainGate::new();
        let permit1 = gate.try_admit().unwrap();
        let permit2 = gate.try_admit().unwrap();

        // Trigger the exact lost-wakeup window: drop `permit1` before entering
        // loop so `active` changes from 2 -> 1 inside the loop (firing
        // `on_progress` right between unlocking `self.state` and `notified.await`),
        // and drop the FINAL `permit2` INSIDE `on_progress`.
        let mut p1 = Some(permit1);
        let mut p2 = Some(permit2);
        let drained = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            gate.begin_drain(|st| {
                if st.active_count == 2 {
                    drop(p1.take());
                } else if st.active_count == 1 {
                    drop(p2.take());
                }
            }),
        )
        .await
        .expect("begin_drain must not deadlock when last permit drops during on_progress");
        assert!(drained, "drain must complete cleanly");
    }

    /// Bug #5 (P0): a concurrent superseding `begin_drain` bumps `drain_gen`
    /// and notifies waiters so the superseded drain exits promptly with `false`.
    #[tokio::test]
    async fn audit_bug5_concurrent_begin_drain_wakes_superseded_waiter() {
        let gate = UpdateDrainGate::new();
        let _held = gate.try_admit().unwrap();

        let gate1 = Arc::clone(&gate);
        let first = tokio::spawn(async move { gate1.begin_drain(|_| {}).await });
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !gate.status().draining {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        let gate2 = Arc::clone(&gate);
        let second = tokio::spawn(async move { gate2.begin_drain(|_| {}).await });

        let first_res = tokio::time::timeout(std::time::Duration::from_secs(2), first)
            .await
            .expect("superseded begin_drain must wake promptly without waiting for permits")
            .unwrap();
        assert!(!first_res, "superseded begin_drain must return false");

        gate.cancel_drain();
        let second_res = tokio::time::timeout(std::time::Duration::from_secs(2), second)
            .await
            .unwrap()
            .unwrap();
        assert!(!second_res);
    }

    /// Bug #6 (P1): `recover_staging_files_blocking` and
    /// `discard_staging_dir_blocking` reject active staging dirs and symlinks
    /// without touching symlink targets.
    #[cfg(unix)]
    #[test]
    fn audit_bug6_recover_and_discard_reject_active_and_symlink_staging() {
        let _store_guard = receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let _iso = tailscale::staging_guard::StagingRootGuard::new("bug6_lib_guards");
        let root = tailscale::staging_root();

        let save_dir =
            std::env::temp_dir().join(format!("taildrop_bug6_save_{}", timestamp_probe_tag()));
        let victim =
            std::env::temp_dir().join(format!("taildrop_bug6_victim_{}", timestamp_probe_tag()));
        std::fs::create_dir_all(&save_dir).unwrap();
        std::fs::create_dir_all(&victim).unwrap();
        std::fs::write(victim.join("keep.key"), b"secret").unwrap();

        // Symlinked staging dir must be rejected by both recover and discard.
        let link = root.join("taildrop-accept-link");
        std::os::unix::fs::symlink(&victim, &link).unwrap();
        assert!(recover_staging_files_blocking(&link, &save_dir)
            .unwrap_err()
            .contains("symlink"));
        assert!(discard_staging_dir_blocking(&link.to_string_lossy())
            .unwrap_err()
            .contains("symlink"));
        assert!(
            victim.join("keep.key").exists(),
            "victim file must never be moved or deleted"
        );

        // Active staging dir must be rejected by both recover and discard.
        let active = root.join("taildrop-accept-active");
        std::fs::create_dir_all(&active).unwrap();
        std::fs::write(active.join("inflight.bin"), b"partial").unwrap();
        let guard = tailscale::ActiveStagingGuard::new(&active);
        assert!(recover_staging_files_blocking(&active, &save_dir)
            .unwrap_err()
            .contains("currently active"));
        assert!(discard_staging_dir_blocking(&active.to_string_lossy())
            .unwrap_err()
            .contains("currently active"));
        assert!(active.join("inflight.bin").exists());
        drop(guard);

        let _ = std::fs::remove_dir_all(&save_dir);
        let _ = std::fs::remove_dir_all(&victim);
    }

    /// Bug #24 (P2): `revalidate_shared_save_dir_for_poll` uses a read-only
    /// check when the stored `save_dir` is healthy (zero `.taildrop-write-probe-*`
    /// mutations), while still running the write probe when recovering from a
    /// prior `validation_error`.
    #[cfg(unix)]
    #[tokio::test]
    async fn audit_bug24_poll_revalidation_skips_write_probe_when_healthy() {
        use std::os::unix::fs::PermissionsExt;

        let dir =
            std::env::temp_dir().join(format!("taildrop_bug24_poll_{}", timestamp_probe_tag()));
        std::fs::create_dir_all(&dir).unwrap();
        let dir_str = dir.to_string_lossy().to_string();

        // Make directory read-only (0o500): a write-probe would fail EACCES,
        // whereas a read-only poll check succeeds without creating any file.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();

        let healthy = RwLock::new(ReceiveSettings::new(dir_str.clone(), false, None));
        let poll_res = revalidate_shared_save_dir_for_poll(&healthy).await;
        assert!(
            poll_res.is_ok(),
            "healthy poll revalidation must stay read-only and not write-probe: {:?}",
            poll_res
        );

        // With an existing validation_error, poll revalidation must run the full
        // write-probe before clearing the error.
        let errored = RwLock::new(ReceiveSettings::new(
            dir_str,
            false,
            Some("not writable".to_string()),
        ));
        let err_res = revalidate_shared_save_dir_for_poll(&errored).await;
        assert!(
            err_res.is_err(),
            "errored save_dir must still verify writability before recovering"
        );

        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let recovered = revalidate_shared_save_dir_for_poll(&errored).await;
        assert!(
            recovered.is_ok(),
            "restored writable dir must recover cleanly: {:?}",
            recovered
        );
        assert_eq!(errored.read().unwrap().validation_error, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Bug #27 (P2): `simplify_windows_verbatim_str` strips `\\?\` and
    /// `\\?\UNC\` prefixes for normal short paths while preserving them for
    /// long paths (`>= 248` UTF-16 units), volume GUIDs, and trailing dot/space
    /// components.
    #[test]
    fn audit_bug27_simplify_windows_verbatim_str_strips_short_paths_only() {
        assert_eq!(
            simplify_windows_verbatim_str(r"\\?\C:\Users\Alice\Downloads"),
            r"C:\Users\Alice\Downloads"
        );
        assert_eq!(
            simplify_windows_verbatim_str(r"\\?\UNC\fileserver\share\drop"),
            r"\\fileserver\share\drop"
        );
        assert_eq!(
            simplify_windows_verbatim_str(r"\\?\Volume{1234}\foo"),
            r"\\?\Volume{1234}\foo"
        );
        assert_eq!(
            simplify_windows_verbatim_str(r"\\?\C:\Users\trailing.\dir"),
            r"\\?\C:\Users\trailing.\dir"
        );
        let long = format!(r"\\?\C:\{}", "a".repeat(250));
        assert_eq!(simplify_windows_verbatim_str(&long), long);
        assert_eq!(
            simplify_windows_verbatim_str("/Users/alice/Downloads"),
            "/Users/alice/Downloads"
        );
    }

    /// Bug #40 (backend side): setting `INCOMING_ERROR_EMITTED` (as
    /// `set_receive_settings` does on validation error) and calling
    /// `RECEIVE_WAKE.notify_one()` on subsequent valid settings wakes the loop
    /// and ensures the next healthy poll sees `had_error == true` and clears it.
    #[tokio::test]
    async fn audit_bug40_incoming_error_flag_wakes_and_clears_on_recovery() {
        INCOMING_ERROR_EMITTED.store(true, std::sync::atomic::Ordering::Release);
        RECEIVE_WAKE.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(1), RECEIVE_WAKE.notified())
            .await
            .expect("RECEIVE_WAKE permit must wake sleeping receive_loop immediately");
        assert!(
            INCOMING_ERROR_EMITTED.swap(false, std::sync::atomic::Ordering::AcqRel),
            "first healthy poll after settings fix must observe prior error and emit recovery"
        );
        assert!(
            !INCOMING_ERROR_EMITTED.load(std::sync::atomic::Ordering::Acquire),
            "error flag must be cleared after emitting recovery"
        );
    }

    #[test]
    fn wave2_cancel_send_and_accept_registries_track_and_isolate_same_id_retries() {
        let reg = CancelTokenRegistry::new();
        assert!(!reg.cancel("missing"));

        let t1 = reg.register("tx-1");
        assert_eq!(reg.active_count(), 1);
        assert!(!t1.load(Ordering::SeqCst));

        // Re-registering the same ID cancels the superseded token and replaces it.
        let t2 = reg.register("tx-1");
        assert!(
            t1.load(Ordering::SeqCst),
            "superseded token must be cancelled"
        );
        assert!(
            !t2.load(Ordering::SeqCst),
            "fresh retry token starts active"
        );

        // Late unregister of t1 must NOT remove t2!
        reg.unregister("tx-1", &t1);
        assert_eq!(reg.active_count(), 1);
        assert!(reg.cancel("tx-1"));
        assert!(t2.load(Ordering::SeqCst));

        reg.unregister("tx-1", &t2);
        assert_eq!(reg.active_count(), 0);
        assert!(!reg.cancel("tx-1"));

        // Verify global cancel_send / cancel_accept commands wire into their registries.
        let send_guard = CancelTokenGuard::register(&SEND_REGISTRY, "cmd-send-1".into());
        assert!(cancel_send("cmd-send-1".into()));
        assert!(send_guard.token().load(Ordering::SeqCst));
        drop(send_guard);
        assert!(!cancel_send("cmd-send-1".into()));

        let accept_guard = CancelTokenGuard::register(&ACCEPT_REGISTRY, "cmd-accept-1".into());
        assert!(cancel_accept("cmd-accept-1".into()));
        assert!(accept_guard.token().load(Ordering::SeqCst));
        drop(accept_guard);
        assert!(!cancel_accept("cmd-accept-1".into()));
    }

    #[tokio::test]
    async fn wave2_send_file_auto_retry_transient_permanent_and_cancel() {
        use std::sync::atomic::AtomicU32;

        // 1. Transient errors retry up to 3 attempts and succeed on attempt 3.
        let attempts = Arc::new(AtomicU32::new(0));
        let retries_logged = Arc::new(AtomicU32::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let a = Arc::clone(&attempts);
        let r = Arc::clone(&retries_logged);
        let ok = send_file_with_retries_core(
            cancel,
            SEND_MAX_ATTEMPTS,
            |_| Duration::from_millis(5),
            |_, _, _| {
                r.fetch_add(1, Ordering::SeqCst);
            },
            move |attempt, _tok| {
                let a = Arc::clone(&a);
                async move {
                    a.fetch_add(1, Ordering::SeqCst);
                    if attempt < 3 {
                        Err("connection reset by peer".to_string())
                    } else {
                        Ok("sent".to_string())
                    }
                }
            },
        )
        .await
        .expect("transient error must succeed on attempt 3");
        assert_eq!(ok, "sent");
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
        assert_eq!(retries_logged.load(Ordering::SeqCst), 2);

        // 2. Permanent error fails fast on attempt 1 without retrying.
        let perm_attempts = Arc::new(AtomicU32::new(0));
        let pa = Arc::clone(&perm_attempts);
        let err = send_file_with_retries_core(
            Arc::new(AtomicBool::new(false)),
            SEND_MAX_ATTEMPTS,
            |_| Duration::from_millis(5),
            |_, _, _| panic!("permanent error must not retry"),
            move |_, _| {
                let pa = Arc::clone(&pa);
                async move {
                    pa.fetch_add(1, Ordering::SeqCst);
                    Err("Permission denied".to_string())
                }
            },
        )
        .await
        .expect_err("permanent error must fail");
        assert!(err.contains("Permission denied"));
        assert_eq!(perm_attempts.load(Ordering::SeqCst), 1);

        // 3. Cancellation during retry backoff aborts promptly.
        let cancel_mid = Arc::new(AtomicBool::new(false));
        let cm = Arc::clone(&cancel_mid);
        let started = Instant::now();
        let cancel_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            cm.store(true, Ordering::SeqCst);
        });
        let cancelled_err = send_file_with_retries_core(
            Arc::clone(&cancel_mid),
            SEND_MAX_ATTEMPTS,
            |_| Duration::from_secs(30),
            |_, _, _| {},
            |_, _| async { Err("timed out waiting for peer".to_string()) },
        )
        .await
        .expect_err("cancellation during backoff must abort");
        let _ = cancel_task.await;
        assert!(cancelled_err.contains("cancelled"));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "cancel must wake backoff promptly instead of waiting 30s"
        );

        // 4. Backoff jitter bounds check.
        assert_eq!(send_retry_backoff_ms(0, 0.5), 1_500);
        assert_eq!(send_retry_backoff_ms(1, 0.5), 4_000);
    }

    #[test]
    fn wave2_sleep_jump_detector_and_auto_accept_backoff() {
        let base_wall = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let base_mono = Instant::now();
        let mut detector =
            SleepJumpDetector::with_baseline(base_wall, base_mono, SLEEP_JUMP_THRESHOLD);

        // Normal 8s idle tick -> no sleep jump.
        assert!(detector
            .check_after_sleep(
                Duration::from_secs(8),
                base_wall + Duration::from_secs(8),
                base_mono + Duration::from_secs(8),
            )
            .is_none());

        // Wall clock jumps +60s while monotonic only advances +2s (macOS/Linux suspend) -> detected!
        let jump = detector
            .check_after_sleep(
                Duration::from_secs(8),
                base_wall + Duration::from_secs(68),
                base_mono + Duration::from_secs(10),
            )
            .expect("wall-clock > monotonic + 10s must detect OS sleep/wake");
        assert!(jump >= Duration::from_secs(50));

        // Monotonic sleep overrun > 10s past expected 8s interval (boottime/QPC suspend) -> detected!
        let jump2 = detector
            .check_after_sleep(
                Duration::from_secs(8),
                base_wall + Duration::from_secs(98),
                base_mono + Duration::from_secs(40),
            )
            .expect("monotonic sleep overrun > 10s must detect OS sleep/wake");
        assert!(jump2 >= Duration::from_secs(20));

        // Auto-accept bounded backoff: 5s -> 15s -> 45s -> stop; wake resets transient cooldowns.
        let mut backoff = AutoAcceptBackoffState::default();
        let item = file("photo.jpg", 1024);
        let t0 = Instant::now();
        assert!(backoff.is_eligible(&item, t0));
        backoff.record_failure(&item, "connection reset by peer", t0);
        assert!(!backoff.is_eligible(&item, t0 + Duration::from_secs(4)));
        assert!(backoff.is_eligible(&item, t0 + Duration::from_secs(5)));

        // Sleep/wake resets transient cooldown immediately.
        backoff.record_failure(
            &item,
            "connection reset by peer",
            t0 + Duration::from_secs(5),
        );
        assert!(!backoff.is_eligible(&item, t0 + Duration::from_secs(6)));
        backoff.reset_transient_cooldowns(t0 + Duration::from_secs(6));
        assert!(backoff.is_eligible(&item, t0 + Duration::from_secs(6)));

        // Permanent error stops automatic retries immediately (not reset by wake).
        let perm_item = file("huge.bin", 9999);
        backoff.record_failure(&perm_item, "No space left on device", t0);
        backoff.reset_transient_cooldowns(t0 + Duration::from_secs(100));
        assert!(!backoff.is_eligible(&perm_item, t0 + Duration::from_secs(1000)));
    }

    #[tokio::test]
    async fn wave2_auto_accept_respects_update_drain_gate_per_item() {
        let gate = UpdateDrainGate::new();
        // Simulate receive_loop holding its outer poll permit when begin_drain starts.
        let outer_permit = gate.try_admit().unwrap();
        let gate_bg = Arc::clone(&gate);
        let drain_task = tokio::spawn(async move { gate_bg.begin_drain(|_| {}).await });
        // Yield until begin_drain has flipped `draining = true`.
        while !gate.status().draining {
            tokio::task::yield_now().await;
        }
        // Per-item auto-accept admission MUST be refused immediately while draining.
        assert!(
            gate.try_admit().is_err(),
            "auto_accept must not admit new downloads while UpdateDrainGate is draining"
        );
        drop(outer_permit);
        assert!(
            drain_task.await.unwrap(),
            "drain completes once outer permit drops"
        );
    }
}
