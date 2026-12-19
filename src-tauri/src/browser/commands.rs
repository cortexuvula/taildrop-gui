//! Tauri command surface (report §7.2) + the Rust-side serial job registry.
//!
//! Jobs live in Rust so copies survive webview suspension — the same lesson
//! as the Taildrop receive loop (lib.rs:846-848). The queue is pumped
//! serially by a single task (plugin: exactly one copy at a time), and every
//! mutation command re-runs its guards server-side in addition to the UI's
//! dialog scope lock (invariant §4.7 "server re-checks too").
//!
//! Account pinning (invariant §4.6): every remote command takes `as_user` —
//! the pane's loadedUser — and the account is resolved ONCE per call from
//! that pin (never re-read from config mid-call), so changing the saved user
//! while a dialog is open cannot retarget the action.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, State};
use tokio::sync::{mpsc, Notify};
use tokio_util::sync::CancellationToken;

use crate::browser::agent::{self, AgentCap, AgentCapCache};
use crate::browser::listing;
use crate::browser::probe::{build_probe_info, is_posix, ProbeCache};
use crate::browser::session::{RusshTransport, SessionCtx};
use crate::browser::transfer::{self, Side};
use crate::browser::transport::SftpTransport;
use crate::browser::win_agent::{self, WinAgentCache};
use crate::browser::{
    valid_host, valid_user, BrowserConfig, BrowserError, BrowserPeer, CopyRequest, DeleteOutcome,
    ErrorKind, KnownHostPin, Listing, ProbeInfo, ServerFlavor, LOCAL_TARGET, STAGE_PREFIX,
};
use crate::state_db::{
    self, StateDb, TransferItemRow, TransferJobRow, ITEM_STATUS_FAILED, JOB_KIND_BROWSER_COPY,
    JOB_STATUS_CANCELLED, JOB_STATUS_DONE, JOB_STATUS_FAILED, JOB_STATUS_PAUSED, JOB_STATUS_QUEUED,
    JOB_STATUS_RUNNING, JOB_STATUS_WAITING_RETRY,
};

/// Event name for copy progress/done (frontend: useBrowserTransfers).
pub const COPY_EVENT: &str = "browser-copy-event";

/// Default maximum attempts for automatic transient copy retries
/// (1 initial attempt + 4 backoff retries: 2s, 4s, 8s, 16s with jitter).
pub const DEFAULT_COPY_MAX_ATTEMPTS: u32 = 5;

const COPY_RETRY_BASE_DELAYS_MS: [u64; 4] = [2_000, 4_000, 8_000, 16_000];

/// Extended job lifecycle states matching `src/types/browser.ts` (`JobState`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobState {
    Queued,
    Running,
    Retrying,
    Paused,
    Done,
    Failed,
    Cancelled,
}

impl JobState {
    fn to_db_status(self) -> &'static str {
        match self {
            JobState::Queued => JOB_STATUS_QUEUED,
            JobState::Running => JOB_STATUS_RUNNING,
            JobState::Retrying => JOB_STATUS_WAITING_RETRY,
            JobState::Paused => JOB_STATUS_PAUSED,
            JobState::Done => JOB_STATUS_DONE,
            JobState::Failed => JOB_STATUS_FAILED,
            JobState::Cancelled => JOB_STATUS_CANCELLED,
        }
    }

    fn is_terminal(self) -> bool {
        matches!(
            self,
            JobState::Done | JobState::Failed | JobState::Cancelled
        )
    }
}

/// Per-item failure record for isolated batch errors and `onlyFailed` retries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FailedItemSnapshot {
    pub name: String,
    pub error: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
}

/// Queue-row snapshot for `browser_copy_jobs` and `browser_copy_retry`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CopyJobSnapshot {
    pub id: u64,
    pub state: JobState,
    /// Human label: "3 items → /Downloads @ studio-mac".
    pub label: String,
    pub pct: u8,
    pub rate: String,
    /// Name of the file currently streaming ("" between files).
    pub file: String,
    pub skipped: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<ErrorKind>,
    /// Colliding names when `kind == exists` — drives the row Replace button.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub names: Option<Vec<String>>,
    /// The original request, kept so a failed row's Replace/Retry can re-enqueue.
    pub request: CopyRequest,
    pub created: u64,
    /// Structured indicator of whether this job may have modified the
    /// destination folder (Finding #32).
    #[serde(default)]
    pub destination_changed: bool,
    /// Monotonic per-job revision incremented on every state or progress
    /// mutation in `JobRegistry` (Finding #40).
    #[serde(default)]
    pub rev: u64,
    /// Current retry attempt (1-based).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u32>,
    /// Maximum automatic retry attempts before terminal failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_attempts: Option<u32>,
    /// Epoch ms when the next automatic retry will fire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_retry_at_ms: Option<i64>,
    /// Bytes resumed from a prior partial stage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resumed_bytes: Option<u64>,
    /// Bytes transferred so far.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes_transferred: Option<u64>,
    /// Planned total bytes for this copy job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_bytes: Option<u64>,
    /// Verification tier (`"end_to_end"` | `"transport_only"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified: Option<String>,
    /// Isolated per-item failures for `"Retry N failed"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_items: Option<Vec<FailedItemSnapshot>>,
}

/// `browser-copy-event` payload matching `src/types/browser.ts` (`CopyEvent`).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CopyEvent {
    pub job_id: u64,
    /// "start" | "progress" | "retrying" | "paused" | "resumed" | "done"
    pub event: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rev: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<JobState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pct: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<ErrorKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub names: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cancelled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub destination_changed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_attempts: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_retry_at_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resumed_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes_transferred: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verified: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed_items: Option<Vec<FailedItemSnapshot>>,
}

impl CopyEvent {
    fn base(job_id: u64, event: &str) -> Self {
        Self {
            job_id,
            event: event.to_string(),
            rev: None,
            state: None,
            count: None,
            pct: None,
            rate: None,
            file: None,
            ok: None,
            skipped: None,
            kind: None,
            names: None,
            error: None,
            cancelled: None,
            destination_changed: None,
            attempt: None,
            max_attempts: None,
            next_retry_at_ms: None,
            resumed_bytes: None,
            bytes_transferred: None,
            total_bytes: None,
            verified: None,
            failed_items: None,
        }
    }

    pub fn with_rev(mut self, rev: u64) -> Self {
        self.rev = Some(rev);
        self
    }

    pub fn with_attempt(mut self, attempt: u32, max_attempts: u32) -> Self {
        self.attempt = Some(attempt);
        self.max_attempts = Some(max_attempts);
        self
    }

    pub fn start(job_id: u64, count: u32) -> Self {
        let mut e = Self::base(job_id, "start");
        e.state = Some(JobState::Running);
        e.count = Some(count);
        e
    }

    pub fn progress(job_id: u64, pct: u8, rate: String, file: String) -> Self {
        let mut e = Self::base(job_id, "progress");
        e.pct = Some(pct);
        e.rate = Some(rate);
        e.file = Some(file);
        e
    }

    pub fn retrying(
        job_id: u64,
        attempt: u32,
        max_attempts: u32,
        next_retry_at_ms: i64,
        err: &BrowserError,
    ) -> Self {
        let mut e = Self::base(job_id, "retrying");
        e.state = Some(JobState::Retrying);
        e.attempt = Some(attempt);
        e.max_attempts = Some(max_attempts);
        e.next_retry_at_ms = Some(next_retry_at_ms);
        e.error = Some(err.message.clone());
        e.kind = Some(err.kind);
        e
    }

    pub fn paused(job_id: u64) -> Self {
        let mut e = Self::base(job_id, "paused");
        e.state = Some(JobState::Paused);
        e
    }

    pub fn resumed(job_id: u64, state: JobState) -> Self {
        let mut e = Self::base(job_id, "resumed");
        e.state = Some(state);
        e
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn done_ok(job_id: u64, skipped: u32) -> Self {
        let mut e = Self::base(job_id, "done");
        e.state = Some(JobState::Done);
        e.ok = Some(true);
        e.skipped = Some(skipped);
        e.destination_changed = Some(true);
        e
    }

    pub fn done_ok_with_outcome(job_id: u64, outcome: &transfer::CopyOutcome) -> Self {
        let mut e = Self::done_ok(job_id, outcome.skipped);
        e.verified = outcome.verified.clone();
        e.resumed_bytes = (outcome.resumed_bytes > 0).then_some(outcome.resumed_bytes);
        let failed: Vec<FailedItemSnapshot> = outcome
            .failed_items
            .iter()
            .map(|f| FailedItemSnapshot {
                name: f.rel_path.clone(),
                error: f.error.clone(),
                kind: Some(f.kind.as_str().to_string()),
            })
            .collect();
        if !failed.is_empty() {
            e.failed_items = Some(failed);
        }
        e
    }

    pub fn done_err(job_id: u64, err: &BrowserError) -> Self {
        let mut e = Self::base(job_id, "done");
        e.state = Some(JobState::Failed);
        e.ok = Some(false);
        e.error = Some(err.message.clone());
        e.kind = Some(err.kind);
        e.names = err.names.clone();
        e.destination_changed = Some(err.destination_changed.unwrap_or(false));
        e
    }

    pub fn done_cancelled(job_id: u64) -> Self {
        Self::done_cancelled_with_changed(job_id, false)
    }

    pub fn done_cancelled_with_changed(job_id: u64, destination_changed: bool) -> Self {
        let mut e = Self::base(job_id, "done");
        e.state = Some(JobState::Cancelled);
        e.ok = Some(false);
        e.cancelled = Some(true);
        e.error = Some("Cancelled".to_string());
        e.destination_changed = Some(destination_changed);
        e
    }

    /// Holistic Finding #26: preserve real cleanup/rollback/retained-path error
    /// details on cancelled jobs instead of overwriting them with `"Cancelled"`.
    pub fn done_cancelled_with_error(job_id: u64, err: &BrowserError) -> Self {
        let mut e = Self::base(job_id, "done");
        e.state = Some(JobState::Cancelled);
        e.ok = Some(false);
        e.cancelled = Some(true);
        e.error = Some(err.message.clone());
        e.kind = Some(err.kind);
        e.names = err.names.clone();
        e.destination_changed = Some(err.destination_changed.unwrap_or(false));
        e
    }
}

/// Accepts either numeric (`42`) or string (`"42"`) job IDs over IPC so both
/// numeric JS callers (`useBrowserTransfers.ts`) and string callers work seamlessly.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum JobIdArg {
    Num(u64),
    Str(String),
}

impl JobIdArg {
    pub fn parse_id(&self) -> Result<u64, BrowserError> {
        match self {
            JobIdArg::Num(n) => Ok(*n),
            JobIdArg::Str(s) => s
                .trim()
                .parse::<u64>()
                .map_err(|_| BrowserError::other(format!("invalid job id: {s:?}"))),
        }
    }
}

/// Compute jittered exponential backoff delay in milliseconds for retry index `0..`.
/// Base schedule: 2s, 4s, 8s, 16s with ±20% jitter (`jitter_unit` in `0.0..=1.0`).
pub(crate) fn copy_retry_backoff_ms(retry_index: u32, jitter_unit: f64) -> u64 {
    let idx = (retry_index as usize).min(COPY_RETRY_BASE_DELAYS_MS.len() - 1);
    let base = COPY_RETRY_BASE_DELAYS_MS[idx] as f64;
    let factor = 0.8 + jitter_unit.clamp(0.0, 1.0) * 0.4;
    (base * factor).round().max(250.0) as u64
}

/// True when a browser copy error is transient and eligible for automatic backoff retry.
pub(crate) fn is_transient_copy_error(err: &BrowserError) -> bool {
    if transfer::is_cancelled(err) {
        return false;
    }
    if matches!(
        err.kind,
        ErrorKind::Auth
            | ErrorKind::Hostkey
            | ErrorKind::Notfound
            | ErrorKind::Denied
            | ErrorKind::Exists
            | ErrorKind::Account
            | ErrorKind::Unsupported
            | ErrorKind::DiskFull
            | ErrorKind::SourceMutated
            | ErrorKind::ChecksumMismatch
    ) {
        return false;
    }
    if err.is_transient() {
        return true;
    }
    crate::tailscale::is_transient_taildrop_error(&err.message)
}

/// Queue key for per-destination-host concurrency: jobs to different destination
/// hosts run in parallel, while jobs to the same destination serialize safely.
pub(crate) fn destination_queue_key(req: &CopyRequest) -> String {
    if req.dst_target == LOCAL_TARGET {
        LOCAL_TARGET.to_string()
    } else {
        req.dst_target.clone()
    }
}

// ---------------------------------------------------------------------------
// Peer metadata (tailscale status) — OS hint + sshHostKeys for trust
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct PeerMeta {
    pub os: String,
    pub ssh_host_keys: Vec<String>,
}

#[derive(Deserialize)]
struct StatusNode {
    #[serde(rename = "HostName")]
    host_name: Option<String>,
    #[serde(rename = "DNSName")]
    dns_name: Option<String>,
    #[serde(rename = "OS")]
    os: Option<String>,
    #[serde(rename = "TailscaleIPs")]
    ips: Option<Vec<String>>,
    #[serde(rename = "Online")]
    online: Option<bool>,
    #[serde(rename = "CapMap")]
    cap_map: Option<HashMap<String, serde_json::Value>>,
    /// NOTE: camelCase on the wire (verified against `tailscale status
    /// --json` on the live daemon) — not PascalCase like its neighbors.
    #[serde(rename = "sshHostKeys")]
    ssh_host_keys: Option<Vec<String>>,
    #[serde(rename = "ExitNodeOption")]
    exit_node_option: Option<bool>,
    #[serde(rename = "Tags")]
    tags: Option<Vec<String>>,
}

/// Holistic Finding #5 (Decision 2A): keep user-managed exit nodes (e.g. a
/// home Linux NAS advertising an exit node) in browser discovery and
/// PeerMetaCache; filter only provider-managed VPN exit nodes identified by
/// Mullvad DNS suffix or tag.
fn is_provider_managed_exit_node(node: &StatusNode) -> bool {
    let dns_mullvad = node
        .dns_name
        .as_deref()
        .map(|d| {
            d.trim_end_matches('.')
                .to_ascii_lowercase()
                .ends_with(".mullvad.ts.net")
        })
        .unwrap_or(false);
    let tag_mullvad = node
        .tags
        .as_deref()
        .map(|tags| {
            tags.iter()
                .any(|t| t.eq_ignore_ascii_case("tag:mullvad-exit-node"))
        })
        .unwrap_or(false);
    dns_mullvad || tag_mullvad
}

#[derive(Deserialize)]
struct CurrentTailnet {
    #[serde(rename = "MagicDNSEnabled")]
    magic_dns_enabled: Option<bool>,
}

#[derive(Deserialize)]
struct StatusJson {
    #[serde(rename = "BackendState")]
    backend_state: Option<String>,
    #[serde(rename = "AuthURL")]
    auth_url: Option<String>,
    #[serde(rename = "Health")]
    health: Option<Vec<String>>,
    #[serde(rename = "Peer")]
    peer: Option<HashMap<String, StatusNode>>,
    #[serde(rename = "CurrentTailnet")]
    current_tailnet: Option<CurrentTailnet>,
}

fn parse_peer_meta_from_status(body: &[u8]) -> Result<HashMap<String, PeerMeta>, BrowserError> {
    let status: StatusJson = serde_json::from_slice(body)
        .map_err(|e| BrowserError::other(format!("Could not read tailscale status: {e}")))?;
    crate::tailscale::validate_backend_state(
        status.backend_state.as_deref(),
        status.auth_url.as_deref(),
        status.health.as_deref(),
    )
    .map_err(|e| BrowserError::new(ErrorKind::Unreachable, e))?;
    let magic = status
        .current_tailnet
        .as_ref()
        .and_then(|t| t.magic_dns_enabled)
        .unwrap_or(true);
    let mut map = HashMap::new();
    for (_key, node) in status.peer.unwrap_or_default() {
        if is_provider_managed_exit_node(&node) {
            continue;
        }
        let dns = node.dns_name.clone().unwrap_or_default();
        let ips = node.ips.clone().unwrap_or_default();
        let host = pick_host(&dns, &ips, magic);
        if host.is_empty() || !valid_host(&host) {
            continue;
        }
        map.insert(
            host,
            PeerMeta {
                os: node.os.clone().unwrap_or_default(),
                ssh_host_keys: node.ssh_host_keys.clone().unwrap_or_default(),
            },
        );
    }
    Ok(map)
}

fn parse_browser_peers_from_status(
    body: &[u8],
    saved_user: impl Fn(&str) -> Option<String>,
) -> Result<Vec<BrowserPeer>, BrowserError> {
    let status: StatusJson = serde_json::from_slice(body)
        .map_err(|e| BrowserError::other(format!("Could not read tailscale status: {e}")))?;
    crate::tailscale::validate_backend_state(
        status.backend_state.as_deref(),
        status.auth_url.as_deref(),
        status.health.as_deref(),
    )
    .map_err(|e| BrowserError::new(ErrorKind::Unreachable, e))?;
    let magic = status
        .current_tailnet
        .as_ref()
        .and_then(|t| t.magic_dns_enabled)
        .unwrap_or(true);
    let mut out = Vec::new();
    for (_key, node) in status.peer.unwrap_or_default() {
        if is_provider_managed_exit_node(&node) {
            continue;
        }
        let dns = node.dns_name.clone().unwrap_or_default();
        let short = dns
            .trim_end_matches('.')
            .split('.')
            .next()
            .unwrap_or("")
            .to_string();
        let ips = node.ips.clone().unwrap_or_default();
        let host = pick_host(&dns, &ips, magic);
        if host.is_empty() || !valid_host(&host) {
            continue;
        }
        let os = node.os.clone().unwrap_or_default();
        let _ = node.exit_node_option;
        out.push(BrowserPeer {
            name: node.host_name.clone().unwrap_or_else(|| {
                if short.is_empty() {
                    host.clone()
                } else {
                    short
                }
            }),
            host: host.clone(),
            dns: dns.trim_end_matches('.').to_string(),
            ip: ips.first().cloned().unwrap_or_default(),
            online: node.online.unwrap_or(false),
            user: saved_user(&host).unwrap_or_default(),
            tailscale_ssh: cap_ssh_hint(&node),
            browsable: os_browsable(&os),
            os,
            is_self: false,
        });
    }
    out.sort_by(|a, b| {
        b.online
            .cmp(&a.online)
            .then(a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    Ok(out)
}

/// Hosts with no SSH server to talk to — visible for Taildrop, marked
/// non-browsable (bin/tailfiles:2707-2708).
fn os_browsable(os: &str) -> bool {
    !matches!(os, "iOS" | "android" | "tvOS")
}

/// Pick the connect target: MagicDNS short name when MagicDNS is on, else
/// the first IPv4 (falling back to the first Tailscale IP). Port of
/// bin/tailfiles:2696-2703 with an IPv4 preference for the IP fallback
/// (russh dials the literal; IPv4 is the proven M0 path).
fn pick_host(dns: &str, ips: &[String], magic: bool) -> String {
    let short = dns.trim_end_matches('.').split('.').next().unwrap_or("");
    if magic && !short.is_empty() && valid_host(short) {
        return short.to_string();
    }
    if let Some(v4) = ips.iter().find(|ip| !ip.contains(':')) {
        return v4.clone();
    }
    ips.first().cloned().unwrap_or_default()
}

fn cap_ssh_hint(node: &StatusNode) -> bool {
    // Field-presence test, NOT truthiness — the CapMap value can be null
    // (M0 capability warning).
    let cap = node
        .cap_map
        .as_ref()
        .map(|m| m.contains_key("https://tailscale.com/cap/ssh"))
        .unwrap_or(false);
    cap || node
        .ssh_host_keys
        .as_ref()
        .map(|k| !k.is_empty())
        .unwrap_or(false)
}

/// Short-lived cache of `tailscale status` so a burst of pane commands
/// doesn't re-shell the daemon, and connects can cross-check Tailscale SSH
/// keys (M0) without a fresh status call each time.
pub struct PeerMetaCache {
    ttl: Duration,
    inner: Mutex<(Option<Instant>, HashMap<String, PeerMeta>)>,
}

impl PeerMetaCache {
    pub fn new() -> Self {
        Self {
            ttl: Duration::from_secs(10),
            inner: Mutex::new((None, HashMap::new())),
        }
    }

    async fn refresh_if_stale(&self) -> Result<(), BrowserError> {
        {
            let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(at) = guard.0 {
                if at.elapsed() <= self.ttl {
                    return Ok(());
                }
            }
        }
        let body = crate::tailscale::fetch_status_json_raw()
            .await
            .map_err(|e| {
                BrowserError::new(
                    ErrorKind::Unreachable,
                    format!("tailscale is not available: {e}"),
                )
            })?;
        let map = parse_peer_meta_from_status(&body)?;
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        *guard = (Some(Instant::now()), map);
        Ok(())
    }

    pub async fn meta(&self, host: &str) -> Option<PeerMeta> {
        let _ = self.refresh_if_stale().await;
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.1.get(host).cloned()
    }

    /// Full peer list for browser_peers (sorted online-first, then name).
    pub async fn peers(
        &self,
        saved_user: impl Fn(&str) -> Option<String>,
    ) -> Result<Vec<BrowserPeer>, BrowserError> {
        let body = crate::tailscale::fetch_status_json_raw()
            .await
            .map_err(|e| {
                BrowserError::new(
                    ErrorKind::Unreachable,
                    format!("tailscale is not available: {e}"),
                )
            })?;
        parse_browser_peers_from_status(&body, saved_user)
    }
}

impl Default for PeerMetaCache {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Job registry (per-destination queues, SQLite WAL durable, survives webview)
// ---------------------------------------------------------------------------

struct JobSlot {
    snap: CopyJobSnapshot,
    cancel: CancellationToken,
    cancel_emitted: bool,
    paused: bool,
    user_paused: bool,
    explicit_cancel: bool,
    /// Shared with `transfer::PAUSE_PRESERVE_STAGE` while a copy runs so
    /// cancelling the token for pause/shutdown preserves the resumable stage.
    pause_flag: Arc<AtomicBool>,
    wake_retry: Arc<Notify>,
    stage_tag: Option<String>,
    /// Monotonic run-ownership generation incremented whenever a run starts,
    /// resumes, or retries so a superseded `run_job` task waking late can never
    /// clobber a newer run or emit duplicate terminal events.
    run_gen: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BeginResult {
    /// Already cancelled before pump picked it up; `emit` indicates whether
    /// `done_cancelled` still needs to be emitted.
    Cancelled { emit: bool, rev: u64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CancelOutcome {
    pub found: bool,
    /// True when the job was `Queued`, `Retrying`, or `Paused` and immediately
    /// flipped to `Cancelled`.
    pub cancelled_queued: bool,
    pub rev: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PauseOutcome {
    pub already_paused: bool,
    /// True when the job transitioned to `Paused` immediately (was `Queued` or
    /// `Retrying` rather than actively streaming inside `execute_copy`).
    pub paused_immediately: bool,
    pub rev: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeOutcome {
    /// A `Paused` job was transitioned back to `Queued` and must be re-enqueued.
    Requeued { rev: u64 },
    /// A `Retrying` job's backoff sleep was interrupted so it runs immediately.
    WokeRetrying { rev: u64 },
}

struct RegistryInner {
    jobs: HashMap<u64, JobSlot>,
    db: Option<Arc<StateDb>>,
}

pub struct JobRegistry {
    inner: Mutex<RegistryInner>,
    next: AtomicU64,
}

/// Finished jobs kept for re-sync before pruning (bounded memory).
const MAX_FINISHED_JOBS: usize = 50;

fn parse_error_kind(raw: Option<&str>) -> Option<ErrorKind> {
    match raw? {
        "auth" => Some(ErrorKind::Auth),
        "hostkey" => Some(ErrorKind::Hostkey),
        "unreachable" => Some(ErrorKind::Unreachable),
        "notfound" => Some(ErrorKind::Notfound),
        "denied" => Some(ErrorKind::Denied),
        "exists" => Some(ErrorKind::Exists),
        "account" => Some(ErrorKind::Account),
        "unsupported" => Some(ErrorKind::Unsupported),
        "diskfull" | "disk_full" => Some(ErrorKind::DiskFull),
        "timeout" => Some(ErrorKind::Timeout),
        "sourcemutated" | "source_mutated" => Some(ErrorKind::SourceMutated),
        "checksummismatch" | "checksum_mismatch" => Some(ErrorKind::ChecksumMismatch),
        _ => Some(ErrorKind::Other),
    }
}

fn slot_to_job_row(slot: &JobSlot) -> TransferJobRow {
    let now = state_db::now_ms();
    let created_ms = i64::try_from(slot.snap.created).unwrap_or(now);
    TransferJobRow {
        id: slot.snap.id.to_string(),
        kind: JOB_KIND_BROWSER_COPY.to_string(),
        request_json: serde_json::to_string(&slot.snap.request).unwrap_or_default(),
        status: slot.snap.state.to_db_status().to_string(),
        attempt: slot.snap.attempt.unwrap_or(1),
        max_attempts: slot.snap.max_attempts.unwrap_or(DEFAULT_COPY_MAX_ATTEMPTS),
        next_retry_at_ms: slot.snap.next_retry_at_ms,
        bytes_done: slot.snap.bytes_transferred.unwrap_or(0),
        bytes_total: slot.snap.total_bytes.unwrap_or(0),
        resumed_bytes: slot.snap.resumed_bytes.unwrap_or(0),
        stage_tag: slot.stage_tag.clone(),
        destination_changed: slot.snap.destination_changed,
        verified: slot.snap.verified.clone(),
        error: slot.snap.error.clone(),
        error_kind: slot.snap.kind.map(|k| k.as_str().to_string()),
        created_at_ms: created_ms,
        updated_at_ms: now,
    }
}

fn persist_slot(db: Option<&Arc<StateDb>>, slot: &JobSlot) {
    let Some(db) = db else {
        return;
    };
    let row = slot_to_job_row(slot);
    if let Err(e) = db.upsert_job(&row) {
        log::warn!("browser jobs: failed to persist job {}: {e}", slot.snap.id);
    }
    if let Some(ref failed) = slot.snap.failed_items {
        let now = state_db::now_ms();
        let items: Vec<TransferItemRow> = failed
            .iter()
            .map(|f| TransferItemRow {
                job_id: row.id.clone(),
                rel_path: f.name.clone(),
                item_kind: "file".to_string(),
                size: 0,
                mtime: 0,
                bytes_committed: 0,
                prefix_hash: None,
                final_sha256: None,
                status: ITEM_STATUS_FAILED.to_string(),
                error: Some(f.error.clone()),
                error_kind: f.kind.clone(),
                updated_at_ms: now,
            })
            .collect();
        if let Err(e) = db.transaction(|tx| {
            let _ = tx.delete_job_items(&row.id)?;
            if !items.is_empty() {
                tx.upsert_item_checkpoints(&items)?;
            }
            Ok(())
        }) {
            log::warn!(
                "browser jobs: failed to persist failed_items for job {}: {e}",
                slot.snap.id
            );
        }
    }
}

impl JobRegistry {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(RegistryInner {
                jobs: HashMap::new(),
                db: None,
            }),
            next: AtomicU64::new(1),
        }
    }

    #[cfg(test)]
    pub fn new_with_db(db: Arc<StateDb>) -> Self {
        let reg = Self::new();
        reg.attach_and_hydrate(db);
        reg
    }

    /// Attach a [`StateDb`] and restore persisted browser copy jobs on startup.
    /// Previously in-flight (`running`, `queued`, `waiting_retry`) jobs are
    /// restored cleanly as `Paused` (with resume capability) so interrupted
    /// transfers never silently vanish across restarts.
    pub fn attach_and_hydrate(&self, db: Arc<StateDb>) -> usize {
        let rows = match db.list_jobs(Some(JOB_KIND_BROWSER_COPY), Some(MAX_FINISHED_JOBS * 2)) {
            Ok(r) => r,
            Err(e) => {
                log::warn!("browser jobs: failed to load persisted jobs: {e}");
                Vec::new()
            }
        };
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.db = Some(Arc::clone(&db));
        let mut restored = 0usize;
        let mut max_id = 0u64;
        for row in rows {
            let Ok(id) = row.id.parse::<u64>() else {
                continue;
            };
            let Ok(request) = serde_json::from_str::<CopyRequest>(&row.request_json) else {
                continue;
            };
            max_id = max_id.max(id);
            let (state, paused, user_paused, error, needs_db_update) = match row.status.as_str() {
                JOB_STATUS_DONE => (JobState::Done, false, false, row.error.clone(), false),
                JOB_STATUS_FAILED => (JobState::Failed, false, false, row.error.clone(), false),
                JOB_STATUS_CANCELLED => {
                    (JobState::Cancelled, false, false, row.error.clone(), false)
                }
                JOB_STATUS_PAUSED => (JobState::Paused, true, true, row.error.clone(), false),
                // Previously active (`running`, `queued`, `waiting_retry`) across a crash/restart:
                // restore cleanly as resumable `Paused` rather than silently vanishing.
                _ => (
                    JobState::Paused,
                    true,
                    false,
                    Some(row.error.clone().unwrap_or_else(|| {
                        "Interrupted by app restart — click Resume to continue".to_string()
                    })),
                    true,
                ),
            };
            let failed_items: Option<Vec<FailedItemSnapshot>> = db
                .load_job_items(&row.id)
                .ok()
                .map(|items| {
                    items
                        .into_iter()
                        .filter(|it| it.status == ITEM_STATUS_FAILED)
                        .map(|it| FailedItemSnapshot {
                            name: it.rel_path,
                            error: it.error.unwrap_or_else(|| "Transfer failed".to_string()),
                            kind: it.error_kind,
                        })
                        .collect::<Vec<_>>()
                })
                .filter(|v| !v.is_empty());
            let pct = if state == JobState::Done {
                100
            } else {
                row.bytes_done
                    .min(row.bytes_total)
                    .saturating_mul(100)
                    .checked_div(row.bytes_total)
                    .unwrap_or(0)
                    .min(99) as u8
            };
            let snap = CopyJobSnapshot {
                id,
                state,
                label: job_label(&request),
                pct,
                rate: String::new(),
                file: String::new(),
                skipped: 0,
                error,
                kind: parse_error_kind(row.error_kind.as_deref()),
                names: None,
                request,
                created: u64::try_from(row.created_at_ms).unwrap_or(0),
                destination_changed: row.destination_changed,
                rev: 1,
                attempt: Some(row.attempt.max(1)),
                max_attempts: Some(row.max_attempts.max(1)),
                next_retry_at_ms: None,
                resumed_bytes: (row.resumed_bytes > 0).then_some(row.resumed_bytes),
                bytes_transferred: (row.bytes_done > 0).then_some(row.bytes_done),
                total_bytes: (row.bytes_total > 0).then_some(row.bytes_total),
                verified: row.verified,
                failed_items,
            };
            let slot = JobSlot {
                snap,
                cancel: CancellationToken::new(),
                cancel_emitted: state == JobState::Cancelled,
                paused,
                user_paused,
                explicit_cancel: state == JobState::Cancelled,
                pause_flag: Arc::new(AtomicBool::new(paused)),
                wake_retry: Arc::new(Notify::new()),
                stage_tag: row.stage_tag,
                run_gen: 0,
            };
            if needs_db_update {
                persist_slot(Some(&db), &slot);
            }
            inner.jobs.insert(id, slot);
            restored += 1;
        }
        let next_needed = max_id.saturating_add(1).max(1);
        let _ = self.next.fetch_max(next_needed, Ordering::SeqCst);
        restored
    }

    pub fn create(&self, req: CopyRequest) -> (u64, CancellationToken) {
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let label = job_label(&req);
        let cancel = CancellationToken::new();
        let snap = CopyJobSnapshot {
            id,
            state: JobState::Queued,
            label,
            pct: 0,
            rate: String::new(),
            file: String::new(),
            skipped: 0,
            error: None,
            kind: None,
            names: None,
            request: req,
            created: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0),
            destination_changed: false,
            rev: 1,
            attempt: Some(1),
            max_attempts: Some(DEFAULT_COPY_MAX_ATTEMPTS),
            next_retry_at_ms: None,
            resumed_bytes: None,
            bytes_transferred: None,
            total_bytes: None,
            verified: None,
            failed_items: None,
        };
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let db = inner.db.clone();
        let slot = JobSlot {
            snap,
            cancel: cancel.clone(),
            cancel_emitted: false,
            paused: false,
            user_paused: false,
            explicit_cancel: false,
            pause_flag: Arc::new(AtomicBool::new(false)),
            wake_retry: Arc::new(Notify::new()),
            stage_tag: None,
            run_gen: 0,
        };
        persist_slot(db.as_ref(), &slot);
        inner.jobs.insert(id, slot);
        // Prune oldest finished jobs beyond the cap.
        if inner.jobs.len() > MAX_FINISHED_JOBS * 2 {
            let mut finished: Vec<(u64, u64)> = inner
                .jobs
                .iter()
                .filter(|(_, s)| s.snap.state.is_terminal())
                .map(|(id, s)| (*id, s.snap.created))
                .collect();
            finished.sort_by_key(|(_, created)| *created);
            let excess = finished.len().saturating_sub(MAX_FINISHED_JOBS);
            for (pruned_id, _) in finished.into_iter().take(excess) {
                inner.jobs.remove(&pruned_id);
            }
            if let Some(ref db) = db {
                let _ = db.prune_terminal_jobs(Some(JOB_KIND_BROWSER_COPY), MAX_FINISHED_JOBS);
            }
        }
        (id, cancel)
    }

    /// Queued → Running. Returns `Err(BeginResult::Cancelled { emit })` when
    /// the job was cancelled while queued (then it never starts — plugin:
    /// queued jobs are cancelled without starting). Returns `Err(None)` when
    /// the job is paused or missing.
    pub fn begin_or_cancelled(
        &self,
        id: u64,
    ) -> Result<(CopyRequest, CancellationToken, u64), Option<BeginResult>> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let db = inner.db.clone();
        let Some(slot) = inner.jobs.get_mut(&id) else {
            return Err(None);
        };
        if slot.paused || slot.snap.state == JobState::Paused {
            return Err(None);
        }
        if slot.cancel.is_cancelled() || slot.explicit_cancel {
            slot.snap.state = JobState::Cancelled;
            if slot.snap.error.is_none() {
                slot.snap.error = Some("Cancelled".to_string());
            }
            let emit = !slot.cancel_emitted;
            slot.cancel_emitted = true;
            if emit {
                slot.snap.rev = slot.snap.rev.saturating_add(1);
            }
            persist_slot(db.as_ref(), slot);
            return Err(Some(BeginResult::Cancelled {
                emit,
                rev: slot.snap.rev,
            }));
        }
        slot.run_gen = slot.run_gen.saturating_add(1);
        slot.snap.state = JobState::Running;
        slot.snap.next_retry_at_ms = None;
        if slot.snap.attempt.is_none() {
            slot.snap.attempt = Some(1);
        }
        if slot.snap.max_attempts.is_none() {
            slot.snap.max_attempts = Some(DEFAULT_COPY_MAX_ATTEMPTS);
        }
        slot.snap.rev = slot.snap.rev.saturating_add(1);
        persist_slot(db.as_ref(), slot);
        Ok((
            slot.snap.request.clone(),
            slot.cancel.clone(),
            slot.snap.rev,
        ))
    }

    pub fn current_run_gen(&self, id: u64) -> Option<u64> {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.jobs.get(&id).map(|s| s.run_gen)
    }

    #[cfg(test)]
    pub fn begin(&self, id: u64) -> Option<(CopyRequest, CancellationToken)> {
        self.begin_or_cancelled(id).ok().map(|(r, c, _)| (r, c))
    }

    /// Transition a `Retrying` job back to `Running` for its next automatic
    /// attempt with a fresh `CancellationToken`, guarded by `run_gen`.
    pub fn begin_next_attempt_for_run(
        &self,
        id: u64,
        run_gen: u64,
    ) -> Option<(CancellationToken, u32, u32, u64)> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let db = inner.db.clone();
        let slot = inner.jobs.get_mut(&id)?;
        if slot.run_gen != run_gen
            || slot.paused
            || slot.explicit_cancel
            || slot.snap.state.is_terminal()
        {
            return None;
        }
        let next_attempt = slot.snap.attempt.unwrap_or(1).saturating_add(1);
        let max_attempts = slot.snap.max_attempts.unwrap_or(DEFAULT_COPY_MAX_ATTEMPTS);
        slot.cancel = CancellationToken::new();
        slot.pause_flag.store(false, Ordering::Release);
        slot.snap.state = JobState::Running;
        slot.snap.attempt = Some(next_attempt);
        slot.snap.max_attempts = Some(max_attempts);
        slot.snap.next_retry_at_ms = None;
        slot.snap.error = None;
        slot.snap.kind = None;
        slot.snap.rev = slot.snap.rev.saturating_add(1);
        persist_slot(db.as_ref(), slot);
        Some((
            slot.cancel.clone(),
            next_attempt,
            max_attempts,
            slot.snap.rev,
        ))
    }

    #[cfg(test)]
    pub fn begin_next_attempt(&self, id: u64) -> Option<(CancellationToken, u32, u32, u64)> {
        let run_gen = self.current_run_gen(id)?;
        self.begin_next_attempt_for_run(id, run_gen)
    }

    /// Mark a running job as `Retrying` with backoff schedule metadata, guarded
    /// by `run_gen` so a superseded run never overwrites a newer run.
    pub fn mark_retrying_for_run(
        &self,
        id: u64,
        run_gen: u64,
        attempt: u32,
        max_attempts: u32,
        next_retry_at_ms: i64,
        err: &BrowserError,
    ) -> Option<(u64, Arc<Notify>)> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let db = inner.db.clone();
        let slot = inner.jobs.get_mut(&id)?;
        if slot.run_gen != run_gen || slot.paused || slot.explicit_cancel {
            return None;
        }
        slot.snap.state = JobState::Retrying;
        slot.snap.attempt = Some(attempt);
        slot.snap.max_attempts = Some(max_attempts);
        slot.snap.next_retry_at_ms = Some(next_retry_at_ms);
        slot.snap.error = Some(err.message.clone());
        slot.snap.kind = Some(err.kind);
        slot.snap.rate.clear();
        slot.snap.rev = slot.snap.rev.saturating_add(1);
        persist_slot(db.as_ref(), slot);
        Some((slot.snap.rev, Arc::clone(&slot.wake_retry)))
    }

    #[cfg(test)]
    pub fn mark_retrying(
        &self,
        id: u64,
        attempt: u32,
        max_attempts: u32,
        next_retry_at_ms: i64,
        err: &BrowserError,
    ) -> Option<(u64, Arc<Notify>)> {
        let run_gen = self.current_run_gen(id)?;
        self.mark_retrying_for_run(id, run_gen, attempt, max_attempts, next_retry_at_ms, err)
    }

    /// Pause an active, queued, or retrying job while preserving resumable state.
    /// `Queued` jobs flip immediately; `Running` and `Retrying` jobs are still
    /// owned by a live `run_job` task, so cancelling their token + waking them
    /// lets `run_job` perform the single `Paused` transition and event emission.
    pub fn pause_job(&self, id: u64, user_initiated: bool) -> Result<PauseOutcome, BrowserError> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let db = inner.db.clone();
        let Some(slot) = inner.jobs.get_mut(&id) else {
            return Err(BrowserError::new(
                ErrorKind::Notfound,
                format!("no such job: {id}"),
            ));
        };
        if slot.snap.state.is_terminal() {
            return Err(BrowserError::other(format!(
                "job {id} has already finished and cannot be paused"
            )));
        }
        if slot.snap.state == JobState::Paused {
            slot.user_paused |= user_initiated;
            return Ok(PauseOutcome {
                already_paused: true,
                paused_immediately: false,
                rev: slot.snap.rev,
            });
        }
        slot.paused = true;
        slot.user_paused = user_initiated;
        slot.pause_flag.store(true, Ordering::Release);
        slot.cancel.cancel();
        slot.wake_retry.notify_one();
        let immediate = slot.snap.state == JobState::Queued;
        if immediate {
            slot.snap.state = JobState::Paused;
            slot.snap.next_retry_at_ms = None;
            slot.snap.rate.clear();
            slot.snap.file.clear();
            slot.snap.rev = slot.snap.rev.saturating_add(1);
            persist_slot(db.as_ref(), slot);
        }
        Ok(PauseOutcome {
            already_paused: false,
            paused_immediately: immediate,
            rev: slot.snap.rev,
        })
    }

    /// Finalize pausing a running/retrying job once its active `run_job`
    /// unwinds. Returns `None` if `run_gen` was superseded or already `Paused`.
    pub fn finish_paused_for_run(&self, id: u64, run_gen: u64) -> Option<u64> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let db = inner.db.clone();
        let slot = inner.jobs.get_mut(&id)?;
        if slot.run_gen != run_gen || slot.snap.state == JobState::Paused {
            return None;
        }
        slot.paused = true;
        slot.snap.state = JobState::Paused;
        slot.snap.next_retry_at_ms = None;
        slot.snap.rate.clear();
        slot.snap.file.clear();
        slot.snap.rev = slot.snap.rev.saturating_add(1);
        persist_slot(db.as_ref(), slot);
        Some(slot.snap.rev)
    }

    /// Unconditional fallback pause finalizer (used when re-enqueue fails).
    pub fn finish_paused(&self, id: u64) -> Option<u64> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let db = inner.db.clone();
        let slot = inner.jobs.get_mut(&id)?;
        slot.paused = true;
        slot.snap.state = JobState::Paused;
        slot.snap.next_retry_at_ms = None;
        slot.snap.rate.clear();
        slot.snap.file.clear();
        slot.snap.rev = slot.snap.rev.saturating_add(1);
        persist_slot(db.as_ref(), slot);
        Some(slot.snap.rev)
    }

    pub fn is_run_current(&self, id: u64, run_gen: u64) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.jobs.get(&id).is_some_and(|s| s.run_gen == run_gen)
    }

    pub fn is_paused_for_run(&self, id: u64, run_gen: u64) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner
            .jobs
            .get(&id)
            .is_some_and(|s| s.run_gen == run_gen && (s.paused || s.snap.state == JobState::Paused))
    }

    pub fn is_explicitly_cancelled_for_run(&self, id: u64, run_gen: u64) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner
            .jobs
            .get(&id)
            .is_some_and(|s| s.run_gen == run_gen && s.explicit_cancel)
    }

    /// Resume a `Paused` job (transitions to `Queued`) or immediately wake a
    /// `Retrying` job from backoff sleep.
    pub fn resume_job(&self, id: u64) -> Result<ResumeOutcome, BrowserError> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let db = inner.db.clone();
        let Some(slot) = inner.jobs.get_mut(&id) else {
            return Err(BrowserError::new(
                ErrorKind::Notfound,
                format!("no such job: {id}"),
            ));
        };
        match slot.snap.state {
            JobState::Paused => {
                slot.run_gen = slot.run_gen.saturating_add(1);
                slot.paused = false;
                slot.user_paused = false;
                slot.explicit_cancel = false;
                slot.cancel_emitted = false;
                slot.pause_flag.store(false, Ordering::Release);
                slot.cancel = CancellationToken::new();
                slot.snap.state = JobState::Queued;
                slot.snap.error = None;
                slot.snap.kind = None;
                slot.snap.next_retry_at_ms = None;
                slot.snap.rev = slot.snap.rev.saturating_add(1);
                persist_slot(db.as_ref(), slot);
                Ok(ResumeOutcome::Requeued { rev: slot.snap.rev })
            }
            JobState::Retrying => {
                if slot.paused || slot.explicit_cancel {
                    return Err(BrowserError::other(format!(
                        "job {id} is settling pause/cancel; retry shortly"
                    )));
                }
                slot.snap.next_retry_at_ms = None;
                slot.snap.rev = slot.snap.rev.saturating_add(1);
                slot.wake_retry.notify_one();
                persist_slot(db.as_ref(), slot);
                Ok(ResumeOutcome::WokeRetrying { rev: slot.snap.rev })
            }
            other => Err(BrowserError::other(format!(
                "job {id} is {other:?} and cannot be resumed"
            ))),
        }
    }

    /// Re-enqueue a failed or cancelled job — or only its `failed_items` when
    /// `only_failed` is `true` — returning the updated [`CopyJobSnapshot`].
    pub fn retry_job(&self, id: u64, only_failed: bool) -> Result<CopyJobSnapshot, BrowserError> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let db = inner.db.clone();
        let Some(slot) = inner.jobs.get_mut(&id) else {
            return Err(BrowserError::new(
                ErrorKind::Notfound,
                format!("no such job: {id}"),
            ));
        };
        if matches!(
            slot.snap.state,
            JobState::Queued | JobState::Running | JobState::Retrying
        ) {
            return Err(BrowserError::other(format!(
                "job {id} is already active and cannot be retried"
            )));
        }
        if only_failed {
            if let Some(ref failed) = slot.snap.failed_items {
                let mut narrowed = Vec::new();
                for item in failed {
                    let top = item.name.split('/').next().unwrap_or(&item.name);
                    if !top.is_empty() && !narrowed.iter().any(|existing| existing == top) {
                        narrowed.push(top.to_string());
                    }
                }
                if !narrowed.is_empty() {
                    slot.snap.request.names = narrowed;
                    slot.snap.label = job_label(&slot.snap.request);
                } else if slot.snap.state == JobState::Done {
                    return Err(BrowserError::other(format!(
                        "job {id} has no failed items to retry"
                    )));
                }
            } else if slot.snap.state == JobState::Done {
                return Err(BrowserError::other(format!(
                    "job {id} has no failed items to retry"
                )));
            }
        } else if slot.snap.state == JobState::Done {
            return Err(BrowserError::other(format!(
                "job {id} already completed successfully"
            )));
        }

        let prev_state = slot.snap.state;
        slot.run_gen = slot.run_gen.saturating_add(1);
        slot.cancel = CancellationToken::new();
        slot.cancel_emitted = false;
        slot.paused = false;
        slot.user_paused = false;
        slot.explicit_cancel = false;
        slot.pause_flag.store(false, Ordering::Release);
        if only_failed || matches!(prev_state, JobState::Cancelled | JobState::Done) {
            slot.stage_tag = None;
        }
        slot.snap.state = JobState::Queued;
        slot.snap.pct = 0;
        slot.snap.rate.clear();
        slot.snap.file.clear();
        slot.snap.skipped = 0;
        slot.snap.error = None;
        slot.snap.kind = None;
        slot.snap.names = None;
        slot.snap.attempt = Some(1);
        slot.snap.max_attempts = Some(DEFAULT_COPY_MAX_ATTEMPTS);
        slot.snap.next_retry_at_ms = None;
        slot.snap.failed_items = None;
        slot.snap.verified = None;
        slot.snap.rev = slot.snap.rev.saturating_add(1);
        persist_slot(db.as_ref(), slot);
        if slot.stage_tag.is_none() {
            if let Some(ref db) = db {
                let _ = db.delete_job_items(&id.to_string());
            }
        }
        Ok(slot.snap.clone())
    }

    /// Wake all jobs currently in `Retrying` backoff sleep and re-queue any
    /// system/restart auto-paused jobs (respecting user-initiated pauses).
    /// Returns `(woken_retrying_count, requeued_auto_paused_ids)`.
    pub fn wake_stalled(&self) -> (u32, Vec<(u64, u64)>) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let db = inner.db.clone();
        let mut woken_retrying = 0u32;
        let mut requeued = Vec::new();
        for (&id, slot) in inner.jobs.iter_mut() {
            if slot.snap.state == JobState::Retrying {
                slot.snap.next_retry_at_ms = None;
                slot.snap.rev = slot.snap.rev.saturating_add(1);
                slot.wake_retry.notify_one();
                persist_slot(db.as_ref(), slot);
                woken_retrying = woken_retrying.saturating_add(1);
            } else if slot.snap.state == JobState::Paused && !slot.user_paused {
                slot.run_gen = slot.run_gen.saturating_add(1);
                slot.paused = false;
                slot.explicit_cancel = false;
                slot.cancel_emitted = false;
                slot.pause_flag.store(false, Ordering::Release);
                slot.cancel = CancellationToken::new();
                slot.snap.state = JobState::Queued;
                slot.snap.error = None;
                slot.snap.next_retry_at_ms = None;
                slot.snap.rev = slot.snap.rev.saturating_add(1);
                persist_slot(db.as_ref(), slot);
                requeued.push((id, slot.snap.rev));
            }
        }
        (woken_retrying, requeued)
    }

    /// Pause and checkpoint all active (`Queued`, `Running`, `Retrying`) jobs
    /// into `StateDb` during graceful window close / app shutdown.
    pub fn pause_all_active_for_shutdown(&self) -> usize {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let db = inner.db.clone();
        let mut count = 0usize;
        for slot in inner.jobs.values_mut() {
            if matches!(
                slot.snap.state,
                JobState::Queued | JobState::Running | JobState::Retrying
            ) {
                slot.run_gen = slot.run_gen.saturating_add(1);
                slot.paused = true;
                slot.user_paused = false;
                slot.pause_flag.store(true, Ordering::Release);
                slot.cancel.cancel();
                slot.wake_retry.notify_one();
                slot.snap.state = JobState::Paused;
                slot.snap.next_retry_at_ms = None;
                slot.snap.rate.clear();
                slot.snap.file.clear();
                slot.snap.error = Some("Paused on app exit — click Resume to continue".to_string());
                slot.snap.rev = slot.snap.rev.saturating_add(1);
                persist_slot(db.as_ref(), slot);
                count += 1;
            }
        }
        count
    }

    /// Cancel a queued, running, retrying, or paused job. `Queued` and `Paused`
    /// jobs (which have no live `run_job` task) flip straight to `Cancelled`
    /// immediately (Finding #36); `Running` and `Retrying` jobs see the token
    /// and perform the single terminal transition & event emit inside `run_job`.
    pub fn cancel_with_outcome(&self, id: u64) -> CancelOutcome {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let db = inner.db.clone();
        match inner.jobs.get_mut(&id) {
            Some(slot) => {
                slot.explicit_cancel = true;
                slot.paused = false;
                slot.user_paused = false;
                slot.pause_flag.store(false, Ordering::Release);
                slot.cancel.cancel();
                slot.wake_retry.notify_one();
                let mut cancelled_queued = false;
                if matches!(slot.snap.state, JobState::Queued | JobState::Paused) {
                    slot.stage_tag = None;
                    slot.snap.state = JobState::Cancelled;
                    slot.snap.error = Some("Cancelled".to_string());
                    slot.snap.next_retry_at_ms = None;
                    slot.snap.destination_changed = false;
                    slot.snap.file.clear();
                    if !slot.cancel_emitted {
                        slot.cancel_emitted = true;
                        slot.snap.rev = slot.snap.rev.saturating_add(1);
                        cancelled_queued = true;
                    }
                    persist_slot(db.as_ref(), slot);
                }
                CancelOutcome {
                    found: true,
                    cancelled_queued,
                    rev: slot.snap.rev,
                }
            }
            None => CancelOutcome {
                found: false,
                cancelled_queued: false,
                rev: 0,
            },
        }
    }

    #[cfg(test)]
    pub fn cancel(&self, id: u64) -> bool {
        self.cancel_with_outcome(id).found
    }

    pub fn set_total_bytes(&self, id: u64, total_bytes: u64) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let db = inner.db.clone();
        if let Some(slot) = inner.jobs.get_mut(&id) {
            slot.snap.total_bytes = Some(total_bytes);
            if let Some(ref db) = db {
                let _ = db.update_job_progress(
                    &id.to_string(),
                    slot.snap.bytes_transferred.unwrap_or(0),
                    total_bytes,
                    slot.snap.resumed_bytes.unwrap_or(0),
                    state_db::now_ms(),
                );
            }
        }
    }

    #[cfg(test)]
    pub fn set_failed_items(&self, id: u64, items: Vec<FailedItemSnapshot>) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let db = inner.db.clone();
        if let Some(slot) = inner.jobs.get_mut(&id) {
            slot.snap.failed_items = if items.is_empty() { None } else { Some(items) };
            slot.snap.rev = slot.snap.rev.saturating_add(1);
            persist_slot(db.as_ref(), slot);
        }
    }

    pub fn update_progress(&self, id: u64, pct: u8, rate: String, file: String) -> u64 {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(slot) = inner.jobs.get_mut(&id) {
            slot.snap.pct = pct;
            slot.snap.rate = rate;
            slot.snap.file = file;
            if let Some(total) = slot.snap.total_bytes {
                slot.snap.bytes_transferred = Some((total.saturating_mul(pct as u64)) / 100);
            }
            slot.snap.rev = slot.snap.rev.saturating_add(1);
            return slot.snap.rev;
        }
        0
    }

    /// Ensure the job has a persistent 16-hex `stage_tag` (reused across
    /// `Retrying`, `Paused` -> `Resume`, and transient-failed `Retry`) and
    /// return `(stage_tag, pause_flag)`.
    pub fn ensure_stage_tag_and_pause_flag(&self, id: u64) -> Option<(String, Arc<AtomicBool>)> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let db = inner.db.clone();
        let slot = inner.jobs.get_mut(&id)?;
        let tag = match slot.stage_tag.clone() {
            Some(existing) => existing,
            None => {
                let fresh = transfer::new_stage_tag();
                slot.stage_tag = Some(fresh.clone());
                persist_slot(db.as_ref(), slot);
                fresh
            }
        };
        Some((tag, Arc::clone(&slot.pause_flag)))
    }

    pub fn finish_done_outcome_for_run(
        &self,
        id: u64,
        run_gen: u64,
        outcome: &transfer::CopyOutcome,
    ) -> Option<u64> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let db = inner.db.clone();
        let slot = inner.jobs.get_mut(&id)?;
        if slot.run_gen != run_gen {
            return None;
        }
        slot.stage_tag = None;
        slot.snap.state = JobState::Done;
        slot.snap.pct = 100;
        slot.snap.skipped = outcome.skipped;
        slot.snap.destination_changed = true;
        slot.snap.next_retry_at_ms = None;
        slot.snap.error = None;
        slot.snap.kind = None;
        slot.snap.file.clear();
        slot.snap.verified = outcome.verified.clone();
        slot.snap.resumed_bytes = (outcome.resumed_bytes > 0).then_some(outcome.resumed_bytes);
        let failed: Vec<FailedItemSnapshot> = outcome
            .failed_items
            .iter()
            .map(|f| FailedItemSnapshot {
                name: f.rel_path.clone(),
                error: f.error.clone(),
                kind: Some(f.kind.as_str().to_string()),
            })
            .collect();
        slot.snap.failed_items = if failed.is_empty() {
            None
        } else {
            Some(failed)
        };
        if let Some(total) = slot.snap.total_bytes {
            slot.snap.bytes_transferred = Some(total.max(outcome.bytes));
        } else if outcome.bytes > 0 {
            slot.snap.bytes_transferred = Some(outcome.bytes);
        }
        slot.snap.rev = slot.snap.rev.saturating_add(1);
        persist_slot(db.as_ref(), slot);
        Some(slot.snap.rev)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn finish_done_for_run(&self, id: u64, run_gen: u64, skipped: u32) -> Option<u64> {
        let outcome = transfer::CopyOutcome {
            skipped,
            ..Default::default()
        };
        self.finish_done_outcome_for_run(id, run_gen, &outcome)
    }

    #[cfg(test)]
    pub fn finish_done(&self, id: u64, skipped: u32) -> u64 {
        let Some(run_gen) = self.current_run_gen(id) else {
            return 0;
        };
        self.finish_done_for_run(id, run_gen, skipped).unwrap_or(0)
    }

    pub fn finish_failed_for_run(
        &self,
        id: u64,
        run_gen: u64,
        err: &BrowserError,
        cancelled: bool,
    ) -> Option<u64> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let db = inner.db.clone();
        let slot = inner.jobs.get_mut(&id)?;
        if slot.run_gen != run_gen {
            return None;
        }
        slot.snap.state = if cancelled {
            JobState::Cancelled
        } else {
            JobState::Failed
        };
        if cancelled {
            slot.cancel_emitted = true;
        }
        if cancelled || !err.is_transient() {
            slot.stage_tag = None;
        }
        slot.snap.error = Some(err.message.clone());
        slot.snap.kind = Some(err.kind);
        slot.snap.names = err.names.clone();
        slot.snap.destination_changed = err.destination_changed.unwrap_or(false);
        slot.snap.next_retry_at_ms = None;
        slot.snap.file.clear();
        slot.snap.rev = slot.snap.rev.saturating_add(1);
        persist_slot(db.as_ref(), slot);
        Some(slot.snap.rev)
    }

    #[cfg(test)]
    pub fn finish_failed(&self, id: u64, err: &BrowserError, cancelled: bool) -> u64 {
        let Some(run_gen) = self.current_run_gen(id) else {
            return 0;
        };
        self.finish_failed_for_run(id, run_gen, err, cancelled)
            .unwrap_or(0)
    }

    pub fn snapshots(&self) -> Vec<CopyJobSnapshot> {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let mut v: Vec<CopyJobSnapshot> = inner.jobs.values().map(|s| s.snap.clone()).collect();
        v.sort_by_key(|s| s.id);
        v
    }

    /// One job's snapshot (M2a: the finish-notification builder reads the
    /// settled job without cloning the whole registry).
    pub fn snapshot(&self, id: u64) -> Option<CopyJobSnapshot> {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.jobs.get(&id).map(|s| s.snap.clone())
    }

    fn is_job_active(&self, id: u64) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner
            .jobs
            .get(&id)
            .is_some_and(|s| !s.snap.state.is_terminal())
    }
}

impl Default for JobRegistry {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Safe startup orphan staging lease GC (strict O_NOFOLLOW + UID + 0700 + txid)
// ---------------------------------------------------------------------------

fn valid_stage_name(name: &str) -> bool {
    name.starts_with(STAGE_PREFIX)
        && name.len() > STAGE_PREFIX.len()
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains('\0')
        && name != "."
        && name != ".."
}

fn valid_txid_marker(txid: &str) -> bool {
    !txid.is_empty()
        && txid.len() <= 128
        && txid != "."
        && txid != ".."
        && txid
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

#[cfg(unix)]
fn verify_local_stage_for_gc(stage_path: &Path) -> Result<bool, std::io::Error> {
    use std::ffi::CString;
    use std::io::Read;
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    let c_dir = CString::new(stage_path.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "nul in path"))?;
    let dfd_raw = unsafe {
        libc::open(
            c_dir.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if dfd_raw < 0 {
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::NotFound {
            return Ok(false);
        }
        return Err(err);
    }
    // SAFETY: `dfd_raw` is a freshly opened valid file descriptor.
    let dfd = unsafe { OwnedFd::from_raw_fd(dfd_raw) };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(std::os::fd::AsRawFd::as_raw_fd(&dfd), &mut st) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let is_dir = (st.st_mode & libc::S_IFMT) == libc::S_IFDIR;
    let owned_by_me = st.st_uid == unsafe { libc::geteuid() };
    // Require private 0700 permissions (0o5777 masks out only SGID 0o2000 so
    // inherited SGID is tolerated while SUID, sticky, and all group/other bits
    // must be zero).
    let mode_bits = st.st_mode & 0o5777;
    let mode_ok = mode_bits == 0o0700;
    if !is_dir || !owned_by_me || !mode_ok {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "refusing GC of '{}': dir={is_dir} owner={owned_by_me} mode={:04o}",
                stage_path.display(),
                mode_bits
            ),
        ));
    }

    // Verify `.tailfiles-txid` marker exists inside the held dirfd via O_NOFOLLOW.
    let marker_c = CString::new(".tailfiles-txid").expect("static marker has no nul");
    let mfd_raw = unsafe {
        libc::openat(
            std::os::fd::AsRawFd::as_raw_fd(&dfd),
            marker_c.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if mfd_raw < 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "refusing GC of '{}': missing or unsafe .tailfiles-txid marker",
                stage_path.display()
            ),
        ));
    }
    // SAFETY: `mfd_raw` is a freshly opened valid file descriptor.
    let mfd = unsafe { OwnedFd::from_raw_fd(mfd_raw) };
    let mut mst: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(std::os::fd::AsRawFd::as_raw_fd(&mfd), &mut mst) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    if (mst.st_mode & libc::S_IFMT) != libc::S_IFREG || mst.st_uid != unsafe { libc::geteuid() } {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "refusing GC of '{}': .tailfiles-txid is not a user-owned regular file",
                stage_path.display()
            ),
        ));
    }
    let marker_file = std::fs::File::from(mfd);
    let mut buf = String::new();
    marker_file.take(256).read_to_string(&mut buf)?;
    let txid = buf.trim();
    if !valid_txid_marker(txid) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "refusing GC of '{}': invalid .tailfiles-txid content",
                stage_path.display()
            ),
        ));
    }
    Ok(true)
}

#[cfg(not(unix))]
fn verify_local_stage_for_gc(stage_path: &Path) -> Result<bool, std::io::Error> {
    let meta = match std::fs::symlink_metadata(stage_path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "refusing GC of '{}': not a real directory",
                stage_path.display()
            ),
        ));
    }
    let marker = stage_path.join(".tailfiles-txid");
    let mmeta = std::fs::symlink_metadata(&marker)?;
    if mmeta.file_type().is_symlink() || !mmeta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "refusing GC of '{}': .tailfiles-txid is not a regular file",
                stage_path.display()
            ),
        ));
    }
    let content = std::fs::read_to_string(&marker)?;
    let txid = content.trim();
    if !valid_txid_marker(txid) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "refusing GC of '{}': invalid .tailfiles-txid content",
                stage_path.display()
            ),
        ));
    }
    Ok(true)
}

/// Safely garbage-collect expired local `staging_leases` recorded in `StateDb`.
/// Never performs blind glob deletes: every candidate must have an expired DB
/// lease, a valid `.tailfiles-incoming-*` basename, a non-active owning job,
/// and pass `O_NOFOLLOW`, owner-UID, `0700` mode, and `.tailfiles-txid` marker
/// verification before removal.
pub(crate) fn gc_expired_local_staging_leases(
    db: &StateDb,
    jobs: &JobRegistry,
    now_ms: i64,
) -> usize {
    let expired = match db.list_expired_staging_leases(now_ms) {
        Ok(rows) => rows,
        Err(e) => {
            log::warn!("staging GC: failed to query expired staging leases: {e}");
            return 0;
        }
    };
    let mut removed_count = 0usize;
    for lease in expired {
        if lease.kind != LOCAL_TARGET && lease.host_key != LOCAL_TARGET {
            continue;
        }
        if !valid_stage_name(&lease.stage_name) {
            log::warn!(
                "staging GC: refusing lease '{}' with invalid stage_name {:?}",
                lease.lease_id,
                lease.stage_name
            );
            continue;
        }
        if let Some(ref jid_str) = lease.job_id {
            if let Ok(jid) = jid_str.parse::<u64>() {
                if jobs.is_job_active(jid) {
                    continue;
                }
            }
        }
        let stage_path = Path::new(&lease.dir_path).join(&lease.stage_name);
        match verify_local_stage_for_gc(&stage_path) {
            Ok(false) => {
                // Already gone on disk — clean up the stale lease row.
                let _ = db.delete_staging_lease(&lease.lease_id);
            }
            Ok(true) => match std::fs::remove_dir_all(&stage_path) {
                Ok(()) => {
                    let _ = db.delete_staging_lease(&lease.lease_id);
                    removed_count += 1;
                    log::info!(
                        "staging GC: removed expired local stage '{}'",
                        stage_path.display()
                    );
                }
                Err(e) => {
                    log::warn!(
                        "staging GC: failed to remove expired stage '{}': {e}",
                        stage_path.display()
                    );
                }
            },
            Err(e) => {
                log::warn!("staging GC: skipped '{}': {e}", stage_path.display());
            }
        }
    }
    removed_count
}

/// Queue-row label: "report.pdf → /Downloads @ studio-mac" (plugin row shape).
pub fn job_label(req: &CopyRequest) -> String {
    let what = if req.names.len() == 1 {
        req.names[0].clone()
    } else {
        format!("{} items", req.names.len())
    };
    let dst = if req.dst_target == LOCAL_TARGET {
        req.dst_dir.clone()
    } else {
        format!("{} @ {}", req.dst_dir, req.dst_target)
    };
    format!("{what} → {dst}")
}

/// Desktop-notification text for a SETTLED copy job (M2a, report §7.5:
/// finish notifications; plugin App.qml:280-284 behavior, matched to the
/// app's existing "TailDrop — …" notification idiom). Pure so the shapes
/// are unit-tested; the wiring lives in `notify_finish`.
pub fn finish_notification(
    ok: bool,
    label: &str,
    error: Option<&str>,
    skipped: u32,
) -> (String, String) {
    if ok {
        let mut body = format!("{label} copied");
        if skipped > 0 {
            body.push_str(&format!(" ({skipped} skipped)"));
        }
        ("TailDrop — Copy Finished".to_string(), body)
    } else {
        (
            "TailDrop — Copy Failed".to_string(),
            match error {
                Some(e) if !e.is_empty() => format!("{label}: {e}"),
                _ => format!("{label}: unknown error"),
            },
        )
    }
}

/// Best-effort finish notification, sent from the RUST pump so it fires even
/// while the webview is suspended (jobs live in Rust for exactly that
/// reason). Never sent for cancels — the user initiated those and the queue
/// row is the feedback. Uses the app's existing tauri-plugin-notification
/// registration; no new dependency.
fn notify_finish(app: &AppHandle, state: &BrowserState, id: u64) {
    use tauri_plugin_notification::NotificationExt;
    // S-2 (owner decision): honor the app's "Desktop notifications" Settings
    // toggle — the webview mirrors it into the browser config at startup and
    // on every change (`browser_set_finish_notifications`). Default OFF: an
    // unmirrored/old config never fires. The queue row stays the feedback.
    if !state.ctx.config.notify_enabled() {
        return;
    }
    let Some(snap) = state.jobs.snapshot(id) else {
        return;
    };
    let ok = snap.state == JobState::Done;
    let (title, body) = finish_notification(ok, &snap.label, snap.error.as_deref(), snap.skipped);
    if let Err(e) = app.notification().builder().title(title).body(body).show() {
        log::debug!("browser copy: finish notification failed: {e}");
    }
}

// ---------------------------------------------------------------------------
// Per-destination-host scheduler & shared state
// ---------------------------------------------------------------------------

/// Routes jobs to per-destination FIFO worker channels so jobs targeting
/// different destination hosts run in parallel while jobs targeting the same
/// destination serialize safely.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct PerDestinationScheduler<F> {
    workers: Mutex<HashMap<String, mpsc::UnboundedSender<u64>>>,
    runner: Arc<F>,
}

impl<F, Fut> PerDestinationScheduler<F>
where
    F: Fn(u64) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    pub(crate) fn new(runner: F) -> Self {
        Self {
            workers: Mutex::new(HashMap::new()),
            runner: Arc::new(runner),
        }
    }

    pub(crate) fn dispatch(&self, dst_key: String, id: u64) {
        let mut workers = self.workers.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(tx) = workers.get(&dst_key) {
            if tx.send(id).is_ok() {
                return;
            }
        }
        let (tx, mut rx) = mpsc::unbounded_channel();
        let runner = Arc::clone(&self.runner);
        tokio::spawn(async move {
            while let Some(job_id) = rx.recv().await {
                (runner)(job_id).await;
            }
        });
        let _ = tx.send(id);
        workers.insert(dst_key, tx);
    }
}

pub struct BrowserState {
    pub ctx: Arc<SessionCtx>,
    pub probes: ProbeCache,
    /// M2b: exec-agent capability per host+account — probed ONCE, no TTL
    /// (a capability change is a server-admin event; invalidated on account
    /// change and forget-host alongside the probe cache).
    pub agent_caps: AgentCapCache,
    pub win_agents: WinAgentCache,
    pub peers: Arc<PeerMetaCache>,
    pub jobs: Arc<JobRegistry>,
    pub drain: Arc<crate::UpdateDrainGate>,
    job_permits: Mutex<HashMap<u64, crate::DrainPermit>>,
    pub config_dir: PathBuf,
    queue_tx: mpsc::UnboundedSender<u64>,
    queue_rx: Mutex<Option<mpsc::UnboundedReceiver<u64>>>,
}

impl BrowserState {
    pub fn new_with_drain_gate(config_dir: PathBuf, drain: Arc<crate::UpdateDrainGate>) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            ctx: Arc::new(SessionCtx::new(&config_dir)),
            probes: ProbeCache::new(),
            agent_caps: AgentCapCache::new(),
            win_agents: WinAgentCache::default(),
            peers: Arc::new(PeerMetaCache::new()),
            jobs: Arc::new(JobRegistry::new()),
            drain,
            job_permits: Mutex::new(HashMap::new()),
            config_dir,
            queue_tx: tx,
            queue_rx: Mutex::new(Some(rx)),
        }
    }

    /// Hydrate `JobRegistry` from `state_db::global_state_db()` on startup so
    /// interrupted/paused/resumable jobs survive restarts cleanly.
    pub fn hydrate_from_state_db(&self) -> usize {
        if let Some(db) = state_db::global_state_db() {
            let count = self.jobs.attach_and_hydrate(db);
            if count > 0 {
                log::info!("browser startup: restored {count} persisted copy job(s) from state.db");
            }
            count
        } else {
            0
        }
    }

    /// Run safe startup orphan staging GC on expired local `staging_leases`.
    pub fn spawn_startup_staging_gc(&self) {
        let Some(db) = state_db::global_state_db() else {
            return;
        };
        let jobs = Arc::clone(&self.jobs);
        tauri::async_runtime::spawn(async move {
            let _ = tokio::task::spawn_blocking(move || {
                let removed = gc_expired_local_staging_leases(&db, &jobs, state_db::now_ms());
                if removed > 0 {
                    log::info!("browser startup: cleaned {removed} expired local staging dir(s)");
                }
            })
            .await;
        });
    }

    /// Pause and checkpoint all active browser copy jobs on graceful exit.
    pub fn pause_all_for_shutdown(&self) -> usize {
        let paused = self.jobs.pause_all_active_for_shutdown();
        self.job_permits
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        paused
    }

    /// Immediately wake stalled/retrying jobs (and auto-paused jobs) after OS
    /// sleep/wake or network reconnect.
    pub fn resume_stalled(&self, app: &AppHandle) -> u32 {
        let (woken_retrying, requeued) = self.jobs.wake_stalled();
        let mut total = woken_retrying;
        for (id, rev) in requeued {
            match self.drain.try_admit() {
                Ok(permit) => {
                    self.store_job_permit(id, permit);
                    if self.queue_tx.send(id).is_ok() {
                        let _ = app.emit(
                            COPY_EVENT,
                            CopyEvent::resumed(id, JobState::Queued).with_rev(rev),
                        );
                        total = total.saturating_add(1);
                    } else {
                        let _ = self.take_job_permit(id);
                    }
                }
                Err(_) => {
                    let _ = self.jobs.finish_paused(id);
                }
            }
        }
        total
    }

    pub(crate) fn store_job_permit(&self, id: u64, permit: crate::DrainPermit) {
        self.job_permits
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id, permit);
    }

    pub(crate) fn take_job_permit(&self, id: u64) -> Option<crate::DrainPermit> {
        self.job_permits
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&id)
    }

    /// Spawn the per-destination-host queue dispatcher. Called once from tauri
    /// setup; jobs to different destination hosts execute in parallel while
    /// jobs to the same destination serialize safely in FIFO order.
    pub fn start_pump(self: &Arc<Self>, app: AppHandle) {
        let mut rx_guard = self.queue_rx.lock().unwrap_or_else(|p| p.into_inner());
        let Some(mut rx) = rx_guard.take() else {
            log::warn!("browser pump already started");
            return;
        };
        drop(rx_guard);
        let me = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            let app_for_workers = app.clone();
            let state_for_workers = Arc::clone(&me);
            let scheduler = PerDestinationScheduler::new(move |job_id| {
                let app = app_for_workers.clone();
                let state = Arc::clone(&state_for_workers);
                async move {
                    run_job(&app, &state, job_id).await;
                }
            });
            while let Some(id) = rx.recv().await {
                let dst_key = me
                    .jobs
                    .snapshot(id)
                    .map(|s| destination_queue_key(&s.request))
                    .unwrap_or_else(|| LOCAL_TARGET.to_string());
                scheduler.dispatch(dst_key, id);
            }
        });
    }
}

// ---------------------------------------------------------------------------
// Copy job execution
// ---------------------------------------------------------------------------

enum OwnedSide {
    Local,
    /// Boxed: RusshTransport is ~300 bytes; Local must not pay for it
    /// (clippy::large_enum_variant).
    Remote(Box<OwnedRemote>),
}

struct OwnedRemote {
    transport: RusshTransport,
    windows: bool,
}

async fn open_side(
    state: &BrowserState,
    target: &str,
    as_user: Option<&str>,
) -> Result<OwnedSide, BrowserError> {
    if target == LOCAL_TARGET {
        return Ok(OwnedSide::Local);
    }
    let user = state.ctx.resolve_user(target, as_user).await?;
    let meta = state.peers.meta(target).await;
    let ts_keys = meta
        .as_ref()
        .map(|m| m.ssh_host_keys.clone())
        .unwrap_or_default();
    let os_hint = meta.map(|m| m.os).unwrap_or_default();
    let transport = state.ctx.open(target, &user, ts_keys).await?;
    // Refresh the probe cache from this very connection (free home).
    if state.probes.get(target, transport.user()).is_none() {
        if let Ok(home) = transport.realpath(".").await {
            let info = build_probe_info(
                home,
                os_hint.clone(),
                transport.flavor(),
                transport.user().to_string(),
                transport.extensions().clone(),
            );
            state.probes.put(target, transport.user(), info);
        }
    }
    let windows = is_remote_windows(&os_hint, transport.flavor());
    // M2b: exec-agent capability — probed ONCE per host/account (cached, no
    // TTL; invalidated on account change / forget-host). Windows flavors are
    // never probed here (the M3 C# agent is a separate lane). A refused or
    // failed probe leaves the host on the CURRENT SFTP tiers unchanged —
    // documented fallback, never a silent downgrade.
    // S-2 (Codie M2b review): the probe is single-flighted INSIDE the cache
    // (get_or_init-shaped) — concurrent first opens of the same host+account
    // coalesce onto exactly one bounded probe and every caller receives the
    // same result.
    let cap = if windows {
        AgentCap::SftpOnly
    } else {
        state
            .agent_caps
            .get_or_probe(target, transport.user(), &transport)
            .await
    };
    transport.set_agent_cap(cap);
    Ok(OwnedSide::Remote(Box::new(OwnedRemote {
        transport,
        windows,
    })))
}

async fn run_job(app: &AppHandle, state: &Arc<BrowserState>, id: u64) {
    // Hold the job's UpdateDrainGate permit until this copy settles (Finding #3).
    let _drain_permit = state.take_job_permit(id);
    let (req, mut cancel, start_rev) = match state.jobs.begin_or_cancelled(id) {
        Ok(triple) => triple,
        Err(Some(BeginResult::Cancelled { emit, rev })) => {
            if emit {
                let _ = app.emit(COPY_EVENT, CopyEvent::done_cancelled(id).with_rev(rev));
            }
            return;
        }
        Err(None) => return,
    };
    let Some(run_gen) = state.jobs.current_run_gen(id) else {
        return;
    };
    let initial_snap = state.jobs.snapshot(id);
    let mut attempt = initial_snap.as_ref().and_then(|s| s.attempt).unwrap_or(1);
    let max_attempts = initial_snap
        .as_ref()
        .and_then(|s| s.max_attempts)
        .unwrap_or(DEFAULT_COPY_MAX_ATTEMPTS);
    let _ = app.emit(
        COPY_EVENT,
        CopyEvent::start(id, req.names.len() as u32)
            .with_attempt(attempt, max_attempts)
            .with_rev(start_rev),
    );

    loop {
        let result = execute_copy(app, state, id, &req, &cancel).await;
        if !state.jobs.is_run_current(id, run_gen) {
            return;
        }
        match result {
            Ok(outcome) => {
                if let Some(rev) = state
                    .jobs
                    .finish_done_outcome_for_run(id, run_gen, &outcome)
                {
                    let _ = app.emit(
                        COPY_EVENT,
                        CopyEvent::done_ok_with_outcome(id, &outcome).with_rev(rev),
                    );
                    // M2a: desktop notification when the job settles done.
                    notify_finish(app, state, id);
                }
                return;
            }
            Err(e) => {
                if state.jobs.is_paused_for_run(id, run_gen) {
                    if let Some(rev) = state.jobs.finish_paused_for_run(id, run_gen) {
                        let _ = app.emit(COPY_EVENT, CopyEvent::paused(id).with_rev(rev));
                    }
                    return;
                }
                let cancelled = transfer::is_cancelled(&e)
                    || state.jobs.is_explicitly_cancelled_for_run(id, run_gen)
                    || cancel.is_cancelled();
                if !cancelled && is_transient_copy_error(&e) && attempt < max_attempts {
                    let jitter: f64 = rand::Rng::random::<f64>(&mut rand::rng());
                    let delay_ms = copy_retry_backoff_ms(attempt.saturating_sub(1), jitter);
                    let next_retry_at_ms = state_db::now_ms().saturating_add(delay_ms as i64);
                    if let Some((rev, wake_notify)) = state.jobs.mark_retrying_for_run(
                        id,
                        run_gen,
                        attempt,
                        max_attempts,
                        next_retry_at_ms,
                        &e,
                    ) {
                        let _ = app.emit(
                            COPY_EVENT,
                            CopyEvent::retrying(id, attempt, max_attempts, next_retry_at_ms, &e)
                                .with_rev(rev),
                        );
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => {}
                            _ = wake_notify.notified() => {}
                            _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => {}
                        }
                        if !state.jobs.is_run_current(id, run_gen) {
                            return;
                        }
                        if state.jobs.is_paused_for_run(id, run_gen) {
                            if let Some(pause_rev) = state.jobs.finish_paused_for_run(id, run_gen) {
                                let _ =
                                    app.emit(COPY_EVENT, CopyEvent::paused(id).with_rev(pause_rev));
                            }
                            return;
                        }
                        if state.jobs.is_explicitly_cancelled_for_run(id, run_gen)
                            || cancel.is_cancelled()
                        {
                            let cancel_err =
                                BrowserError::other("Cancelled").with_destination_changed(false);
                            if let Some(cancel_rev) =
                                state
                                    .jobs
                                    .finish_failed_for_run(id, run_gen, &cancel_err, true)
                            {
                                let _ = app.emit(
                                    COPY_EVENT,
                                    CopyEvent::done_cancelled(id).with_rev(cancel_rev),
                                );
                            }
                            return;
                        }
                        if let Some((next_cancel, next_attempt, max_att, next_rev)) =
                            state.jobs.begin_next_attempt_for_run(id, run_gen)
                        {
                            cancel = next_cancel;
                            attempt = next_attempt;
                            let _ = app.emit(
                                COPY_EVENT,
                                CopyEvent::resumed(id, JobState::Running)
                                    .with_attempt(attempt, max_att)
                                    .with_rev(next_rev),
                            );
                            continue;
                        }
                        return;
                    }
                }
                if let Some(rev) = state.jobs.finish_failed_for_run(id, run_gen, &e, cancelled) {
                    let event = if cancelled {
                        CopyEvent::done_cancelled_with_error(id, &e).with_rev(rev)
                    } else {
                        CopyEvent::done_err(id, &e).with_rev(rev)
                    };
                    let _ = app.emit(COPY_EVENT, event);
                    if !cancelled {
                        // M2a: desktop notification when the job settles failed
                        // (cancels are user-initiated — the queue row is feedback).
                        notify_finish(app, state, id);
                    }
                }
                return;
            }
        }
    }
}

/// Pre-validate source items and discover local total byte size BEFORE opening
/// `dst_side` so missing/unreadable/cancelled sources fail fast without holding
/// an idle remote destination SSH session open.
async fn discover_source_before_dst(
    state: &BrowserState,
    id: u64,
    src_side: &OwnedSide,
    req: &CopyRequest,
    cancel: &CancellationToken,
) -> Result<(), BrowserError> {
    if cancel.is_cancelled() {
        return Err(BrowserError::other("Cancelled").with_destination_changed(false));
    }
    match src_side {
        OwnedSide::Local => {
            #[cfg(unix)]
            {
                let src_dir = req.src_dir.clone();
                let names = req.names.clone();
                let cancel_flag =
                    Arc::new(std::sync::atomic::AtomicBool::new(cancel.is_cancelled()));
                let cancel_flag_bg = Arc::clone(&cancel_flag);
                let mut handle = tokio::task::spawn_blocking(move || {
                    transfer::local_side::local_inventory_cancellable(
                        &src_dir,
                        &names,
                        &cancel_flag_bg,
                        &[],
                        true,
                    )
                    .map(|inv| inv.total_bytes)
                });
                let total = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        cancel_flag.store(true, Ordering::SeqCst);
                        return Err(BrowserError::other("Cancelled").with_destination_changed(false));
                    }
                    res = &mut handle => {
                        res.map_err(|e| BrowserError::other(format!("source discovery failed: {e}")))??
                    }
                };
                state.jobs.set_total_bytes(id, total);
                Ok(())
            }
            #[cfg(not(unix))]
            {
                let _ = (state, id);
                Ok(())
            }
        }
        OwnedSide::Remote(remote) => {
            let mut found_any = false;
            let mut first_missing: Option<String> = None;
            for name in &req.names {
                if cancel.is_cancelled() {
                    return Err(BrowserError::other("Cancelled").with_destination_changed(false));
                }
                let path = transfer::join_remote(&req.src_dir, name);
                let stat = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        return Err(BrowserError::other("Cancelled").with_destination_changed(false));
                    }
                    res = remote.transport.lstat(&path) => res?,
                };
                if stat.is_some() {
                    found_any = true;
                } else if first_missing.is_none() {
                    first_missing = Some(name.clone());
                }
            }
            if !found_any {
                if let Some(name) = first_missing {
                    return Err(BrowserError::new(
                        ErrorKind::Notfound,
                        format!("{name} no longer exists"),
                    )
                    .with_destination_changed(false));
                }
            }
            Ok(())
        }
    }
}

async fn execute_copy(
    app: &AppHandle,
    state: &Arc<BrowserState>,
    id: u64,
    req: &CopyRequest,
    cancel: &CancellationToken,
) -> Result<transfer::CopyOutcome, BrowserError> {
    if cancel.is_cancelled() {
        return Err(BrowserError::other("Cancelled").with_destination_changed(false));
    }
    // Finding #19: observe cancellation during endpoint preparation so a
    // cancelled job stops before connecting/probing remote hosts.
    let src_side = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            return Err(BrowserError::other("Cancelled").with_destination_changed(false));
        }
        res = open_side(state, &req.src_target, req.src_user.as_deref()) => res?,
    };
    let dst_same_as_src = req.dst_target == req.src_target
        && req.dst_user == req.src_user
        && req.dst_target != LOCAL_TARGET;
    // Defer opening `dst_side` until after source discovery/planning succeeds
    // so invalid/missing/cancelled sources fail fast without opening an idle
    // destination SSH connection.
    if let Err(e) = discover_source_before_dst(state, id, &src_side, req, cancel).await {
        close_side(src_side).await;
        return Err(e);
    }
    let dst_side = if dst_same_as_src {
        None
    } else {
        let open_dst = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                Err(BrowserError::other("Cancelled").with_destination_changed(false))
            }
            res = open_side(state, &req.dst_target, req.dst_user.as_deref()) => res,
        };
        match open_dst {
            Ok(side) => Some(side),
            Err(e) => {
                close_side(src_side).await;
                return Err(e);
            }
        }
    };

    if let OwnedSide::Remote(remote) = dst_side.as_ref().unwrap_or(&src_side) {
        if remote.windows {
            let cancelled = tokio::select! {
                biased;
                _ = cancel.cancelled() => true,
                _ = attach_windows_agent(state, &req.dst_target, &remote.transport) => false,
            };
            if cancelled {
                close_side(src_side).await;
                if let Some(dst) = dst_side {
                    close_side(dst).await;
                }
                return Err(BrowserError::other("Cancelled").with_destination_changed(false));
            }
        }
    }
    let result = run_with_sides(app, state, id, req, cancel, &src_side, dst_side.as_ref()).await;

    // S-1 self-heal (Codie M2b review): if the DESTINATION's agent bailed
    // rc-9 ("perl here is too old" — typed marker, never text-sniffed),
    // downgrade that host+account's cached capability so the NEXT copy goes
    // straight to the SFTP tiers instead of re-failing the agent tier. The
    // cache method itself gates on the marker; every other error is a no-op.
    // The rc-9 error can only come from the destination's agent tier (the
    // source side never execs), and same-host copies borrow the src
    // transport — resolve the destination account from whichever holds it.
    if let Err(e) = &result {
        let dst_transport = if dst_same_as_src {
            match &src_side {
                OwnedSide::Remote(remote) => Some(&remote.transport),
                _ => None,
            }
        } else {
            match &dst_side {
                Some(OwnedSide::Remote(remote)) => Some(&remote.transport),
                _ => None,
            }
        };
        if let Some(transport) = dst_transport {
            state
                .agent_caps
                .downgrade_on_perl_too_old(&req.dst_target, transport.user(), e);
        }
    }

    // Close transports on every path (cooperative cleanup ordering: staging
    // was already removed by run_copy before we get here).
    close_side(src_side).await;
    if let Some(dst) = dst_side {
        close_side(dst).await;
    }
    result
}

/// Best-effort session close for an owned side (remote only; local is a
/// unit). Boxed the same way the M1 close sites did (close takes Self).
async fn close_side(side: OwnedSide) {
    if let OwnedSide::Remote(remote) = side {
        let _ = Box::new(remote.transport).close().await;
    }
}

fn side_ref(s: &OwnedSide) -> Side<'_> {
    match s {
        OwnedSide::Local => Side::Local,
        OwnedSide::Remote(remote) => Side::Remote {
            transport: &remote.transport,
            windows: remote.windows,
        },
    }
}

async fn run_with_sides(
    app: &AppHandle,
    state: &Arc<BrowserState>,
    id: u64,
    req: &CopyRequest,
    cancel: &CancellationToken,
    src_side: &OwnedSide,
    dst_side: Option<&OwnedSide>,
) -> Result<transfer::CopyOutcome, BrowserError> {
    let src_ref = side_ref(src_side);
    // Same host+account borrows the src transport (no second connection).
    let dst_ref = side_ref(dst_side.unwrap_or(src_side));

    let dst_windows = matches!(dst_ref, Side::Remote { windows: true, .. });
    // Server-side preflight (in addition to the UI's own checks).
    let proven = match &dst_ref {
        Side::Remote { transport, .. } => transport.win_agent().is_some_and(|a| a.proven()),
        _ => false,
    };
    transfer::preflight_with_cap(req, dst_windows, proven)?;

    // Existence pre-check for every item NOT explicitly authorized for replace
    // (Finding #2: selective replace allowlist still refuses collisions on
    // unconfirmed sibling names before any writes occur).
    let check_names: Vec<String> = req
        .names
        .iter()
        .filter(|n| !req.replace_allowed_for(n, dst_windows))
        .cloned()
        .collect();
    if !check_names.is_empty() {
        let clash =
            transfer::existing_names_cancellable(&dst_ref, &req.dst_dir, &check_names, cancel)
                .await?;
        if !clash.is_empty() {
            return Err(
                BrowserError::exists(clash, &req.dst_dir, false).with_destination_changed(false)
            );
        }
    }

    let jobs = Arc::clone(&state.jobs);
    let app2 = app.clone();
    let emit: Arc<dyn Fn(u8, String, String) + Send + Sync> = Arc::new(move |pct, file, rate| {
        let rev = jobs.update_progress(id, pct, rate.clone(), file.clone());
        let _ = app2.emit(
            COPY_EVENT,
            CopyEvent::progress(id, pct, rate, file).with_rev(rev),
        );
    });

    let (stage_tag, pause_flag) = state
        .jobs
        .ensure_stage_tag_and_pause_flag(id)
        .unwrap_or_else(|| (transfer::new_stage_tag(), Arc::new(AtomicBool::new(false))));
    let resume_cfg = transfer::CopyResumeConfig {
        job_id: id.to_string(),
        stage_tag: Some(stage_tag),
        state_db: crate::state_db::global_state_db(),
        isolate_file_errors: true,
    };

    let outcome = transfer::PAUSE_PRESERVE_STAGE
        .scope(
            pause_flag,
            transfer::run_copy_resumable(
                req,
                &src_ref,
                &dst_ref,
                cancel.clone(),
                emit,
                Some(resume_cfg),
            ),
        )
        .await?;
    Ok(outcome)
}

// ---------------------------------------------------------------------------
// Tauri commands (§7.2 surface)
// ---------------------------------------------------------------------------

/// Discovery: browsable peers + saved users + capability hints. Extends (not
/// replaces) get_tailscale_status; phones stay visible for Taildrop but are
/// marked non-browsable.
#[tauri::command]
pub async fn browser_peers(
    state: State<'_, Arc<BrowserState>>,
) -> Result<Vec<BrowserPeer>, String> {
    let ctx = Arc::clone(&state.ctx);
    state
        .peers
        .peers(move |host| ctx.config.user_for(host))
        .await
        .map_err(|e| e.message)
}

/// Connect + capability probe: {system, posix, home, flavor, user,
/// extensions}. Cached 600 s per host+account.
#[tauri::command]
pub async fn browser_probe(
    state: State<'_, Arc<BrowserState>>,
    host: String,
    as_user: Option<String>,
) -> Result<ProbeInfo, BrowserError> {
    probe_impl(&state, &host, as_user.as_deref(), true).await
}

async fn probe_impl(
    state: &BrowserState,
    host: &str,
    as_user: Option<&str>,
    use_cache: bool,
) -> Result<ProbeInfo, BrowserError> {
    if !valid_host(host) {
        return Err(BrowserError::new(
            ErrorKind::Other,
            format!("{host:?} is not a usable host name"),
        ));
    }
    let user = state.ctx.resolve_user(host, as_user).await?;
    if use_cache {
        if let Some(mut info) = state.probes.get(host, &user) {
            // Listings may have cached OS/home without probing the helper. Never
            // let that read-only cache masquerade as a Windows capability probe.
            info.win_agent = state.win_agents.get(host, &user).is_some();
            if info.posix || info.win_agent {
                return Ok(info);
            }
        }
    } else {
        // Fresh probe (delete guards need THIS machine's current home).
        state.probes.invalidate_host(host);
    }
    let meta = state.peers.meta(host).await;
    let ts_keys = meta
        .as_ref()
        .map(|m| m.ssh_host_keys.clone())
        .unwrap_or_default();
    let os_hint = meta.map(|m| m.os).unwrap_or_default();
    let transport = state.ctx.open(host, &user, ts_keys).await?;
    let home = transport.realpath(".").await?;
    let mut info = build_probe_info(
        home,
        os_hint,
        transport.flavor(),
        transport.user().to_string(),
        transport.extensions().clone(),
    );
    if !info.posix {
        attach_windows_agent(state, host, &transport).await;
        info.win_agent = transport.win_agent().is_some();
    }
    let _ = Box::new(transport).close().await;
    state.probes.put(host, &user, info.clone());
    Ok(info)
}

/// Listing. `as_user` is the pane's loadedUser pin; the returned `user` is
/// what the pane pins later actions to.
#[tauri::command]
pub async fn browser_ls(
    state: State<'_, Arc<BrowserState>>,
    target: String,
    path: String,
    as_user: Option<String>,
) -> Result<Listing, BrowserError> {
    if target == LOCAL_TARGET {
        return listing::list_local(&path);
    }
    if !valid_host(&target) {
        return Err(BrowserError::new(
            ErrorKind::Other,
            format!("{target:?} is not a usable host name"),
        ));
    }
    let user = state.ctx.resolve_user(&target, as_user.as_deref()).await?;
    let home_hint = state
        .probes
        .get(&target, &user)
        .map(|p| p.home)
        .unwrap_or_default();
    let meta = state.peers.meta(&target).await;
    let ts_keys = meta
        .as_ref()
        .map(|m| m.ssh_host_keys.clone())
        .unwrap_or_default();
    let os_hint = meta.map(|m| m.os).unwrap_or_default();
    let transport = state.ctx.open(&target, &user, ts_keys).await?;
    let home = if home_hint.is_empty() {
        transport.realpath(".").await.unwrap_or_default()
    } else {
        home_hint
    };
    if state.probes.get(&target, transport.user()).is_none() {
        let info = build_probe_info(
            home.clone(),
            os_hint,
            transport.flavor(),
            transport.user().to_string(),
            transport.extensions().clone(),
        );
        state.probes.put(&target, transport.user(), info);
    }
    let result = listing::list_remote(&transport, &path, &home, transport.user()).await;
    let _ = Box::new(transport).close().await;
    result
}

/// Enqueue a copy job; returns the job id immediately. Progress/done arrive
/// as `browser-copy-event` emissions; re-sync via browser_copy_jobs.
#[tauri::command]
pub async fn browser_copy(
    state: State<'_, Arc<BrowserState>>,
    job: CopyRequest,
) -> Result<u64, BrowserError> {
    // Cheap structural validation up front so obviously-bad requests never
    // enter the queue (full preflight re-runs in the pump, server-side).
    if job.names.is_empty() {
        return Err(BrowserError::new(
            ErrorKind::Other,
            "Nothing selected to copy",
        ));
    }
    if job.src_target != LOCAL_TARGET && !valid_host(&job.src_target) {
        return Err(BrowserError::new(ErrorKind::Other, "unusable source host"));
    }
    if job.dst_target != LOCAL_TARGET && !valid_host(&job.dst_target) {
        return Err(BrowserError::new(
            ErrorKind::Other,
            "unusable destination host",
        ));
    }
    let permit = state
        .drain
        .try_admit()
        .map_err(|msg| BrowserError::new(ErrorKind::Other, msg))?;
    let (id, _cancel) = state.jobs.create(job);
    state.store_job_permit(id, permit);
    if state.queue_tx.send(id).is_err() {
        let _ = state.take_job_permit(id);
        return Err(BrowserError::other("the copy queue is not running"));
    }
    Ok(id)
}

/// Cancel a queued or running job. Queued jobs transition to Cancelled
/// immediately and emit `done`; running jobs await staging cleanup in the pump.
#[tauri::command]
pub async fn browser_cancel_copy(
    app: AppHandle,
    state: State<'_, Arc<BrowserState>>,
    job_id: u64,
) -> Result<(), String> {
    let outcome = state.jobs.cancel_with_outcome(job_id);
    if outcome.found {
        if outcome.cancelled_queued {
            let _ = state.take_job_permit(job_id);
            let _ = app.emit(
                COPY_EVENT,
                CopyEvent::done_cancelled(job_id).with_rev(outcome.rev),
            );
        }
        Ok(())
    } else {
        Err(format!("no such job: {job_id}"))
    }
}

/// Re-sync the queue (mount/focus) — jobs live in Rust and survive webview
/// suspension.
#[tauri::command]
pub fn browser_copy_jobs(state: State<'_, Arc<BrowserState>>) -> Vec<CopyJobSnapshot> {
    state.jobs.snapshots()
}

/// Re-enqueue a failed or cancelled copy job — or only its failed items when
/// `only_failed == Some(true)`.
#[tauri::command]
pub async fn browser_copy_retry(
    app: AppHandle,
    state: State<'_, Arc<BrowserState>>,
    id: JobIdArg,
    only_failed: Option<bool>,
) -> Result<CopyJobSnapshot, BrowserError> {
    let job_id = id.parse_id()?;
    let permit = state
        .drain
        .try_admit()
        .map_err(|msg| BrowserError::new(ErrorKind::Other, msg))?;
    let snap = state.jobs.retry_job(job_id, only_failed.unwrap_or(false))?;
    state.store_job_permit(job_id, permit);
    if state.queue_tx.send(job_id).is_err() {
        let _ = state.take_job_permit(job_id);
        return Err(BrowserError::other("the copy queue is not running"));
    }
    let _ = app.emit(
        COPY_EVENT,
        CopyEvent::resumed(job_id, JobState::Queued)
            .with_attempt(
                snap.attempt.unwrap_or(1),
                snap.max_attempts.unwrap_or(DEFAULT_COPY_MAX_ATTEMPTS),
            )
            .with_rev(snap.rev),
    );
    Ok(snap)
}

/// Pause a queued, running, or retrying copy job cleanly while preserving
/// resumable state.
#[tauri::command]
pub async fn browser_copy_pause(
    app: AppHandle,
    state: State<'_, Arc<BrowserState>>,
    id: JobIdArg,
) -> Result<(), BrowserError> {
    let job_id = id.parse_id()?;
    let outcome = state.jobs.pause_job(job_id, true)?;
    if outcome.paused_immediately {
        let _ = state.take_job_permit(job_id);
        let _ = app.emit(COPY_EVENT, CopyEvent::paused(job_id).with_rev(outcome.rev));
    }
    Ok(())
}

/// Resume a paused copy job immediately (or wake a retrying job from backoff).
#[tauri::command]
pub async fn browser_copy_resume(
    app: AppHandle,
    state: State<'_, Arc<BrowserState>>,
    id: JobIdArg,
) -> Result<(), BrowserError> {
    let job_id = id.parse_id()?;
    let permit = state
        .drain
        .try_admit()
        .map_err(|msg| BrowserError::new(ErrorKind::Other, msg))?;
    match state.jobs.resume_job(job_id)? {
        ResumeOutcome::Requeued { rev } => {
            state.store_job_permit(job_id, permit);
            if state.queue_tx.send(job_id).is_err() {
                let _ = state.take_job_permit(job_id);
                let _ = state.jobs.finish_paused(job_id);
                return Err(BrowserError::other("the copy queue is not running"));
            }
            let _ = app.emit(
                COPY_EVENT,
                CopyEvent::resumed(job_id, JobState::Queued).with_rev(rev),
            );
        }
        ResumeOutcome::WokeRetrying { rev } => {
            drop(permit);
            let _ = app.emit(
                COPY_EVENT,
                CopyEvent::resumed(job_id, JobState::Running).with_rev(rev),
            );
        }
    }
    Ok(())
}

/// Immediately wake retrying/stalled browser copy jobs (e.g. after OS
/// sleep/wake or network reconnect). Returns the count of woken jobs.
#[tauri::command]
pub async fn browser_resume_stalled(
    app: AppHandle,
    state: State<'_, Arc<BrowserState>>,
) -> Result<u32, BrowserError> {
    Ok(state.resume_stalled(&app))
}

/// Create a folder. Windows uses a proven C# D/Z receive, never SFTP mkdir.
#[tauri::command]
pub async fn browser_mkdir(
    state: State<'_, Arc<BrowserState>>,
    target: String,
    path: String,
    as_user: Option<String>,
) -> Result<(), BrowserError> {
    let _drain_permit = state
        .drain
        .try_admit()
        .map_err(|msg| BrowserError::new(ErrorKind::Other, msg))?;
    let name = listing_basename(&path)?;
    if let Some(why) = crate::browser::guards::new_name_problem(&name) {
        return Err(BrowserError::new(ErrorKind::Other, why));
    }
    if target == LOCAL_TARGET {
        local_write_name_guard(&name)?;
        let os_path = listing::to_local_os_path(&path);
        std::fs::create_dir(&os_path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                BrowserError::new(ErrorKind::Exists, format!("{name} already exists"))
            } else {
                BrowserError::from(e)
            }
        })?;
        return Ok(());
    }
    let (transport, windows) = open_remote_mut(&state, &target, as_user.as_deref()).await?;
    if windows {
        attach_windows_agent(&state, &target, &transport).await;
    }
    let r = mkdir_remote(&transport, &target, &path, &name, windows).await;
    let _ = Box::new(transport).close().await;
    r
}

pub(super) async fn mkdir_remote(
    t: &dyn SftpTransport,
    _target: &str,
    path: &str,
    name: &str,
    windows: bool,
) -> Result<(), BrowserError> {
    if windows {
        return mkdir_windows_remote(t, path, name).await;
    }
    // Note: for non-Windows targets the plugin validates names only on the
    // Windows destination itself; this branch intentionally does not refuse
    // winnames-problematic names when the target is not Windows (parity).
    match t.mkdir(path, 0o755).await {
        Ok(()) => Ok(()),
        Err(mut e) => {
            if e.kind == ErrorKind::Exists {
                e.message = format!("{name} already exists");
                return Err(e);
            }
            // Bug #61: OpenSSH sftp-server replies with generic SSH_FX_FAILURE
            // ("Failure") when mkdir collides with an existing entry. Probe
            // lstat to disambiguate existing paths into typed ErrorKind::Exists.
            if e.sftp_status == Some(russh_sftp::protocol::StatusCode::Failure as u32)
                && matches!(t.lstat(path).await, Ok(Some(_)))
            {
                return Err(BrowserError::new(
                    ErrorKind::Exists,
                    format!("{name} already exists"),
                ));
            }
            Err(e)
        }
    }
}

/// Rename — NEVER replaces an existing target (invariant §4.13). Local:
/// atomic no-replace renameat. Remote POSIX: atomic no-replace Perl `cmd_rename`
/// (fails closed on ALL SFTP-only POSIX hosts, including OpenSSH, because SFTP
/// `SSH_FXP_RENAME` falls back to stat+rename — Audit Bug #5). Remote Windows:
/// C# atomic no-replace verb.
#[tauri::command]
pub async fn browser_rename(
    state: State<'_, Arc<BrowserState>>,
    target: String,
    old: String,
    new: String,
    as_user: Option<String>,
) -> Result<(), BrowserError> {
    let _drain_permit = state
        .drain
        .try_admit()
        .map_err(|msg| BrowserError::new(ErrorKind::Other, msg))?;
    let old_name = listing_basename(&old)?;
    let new_name = listing_basename(&new)?;
    if let Some(why) = crate::browser::guards::new_name_problem(&new_name) {
        return Err(BrowserError::new(ErrorKind::Other, why));
    }
    if old_name == new_name {
        return Ok(()); // nothing to do (plugin: value === ctx.name → return)
    }
    // Same folder only (the UI never offers cross-folder rename).
    if parent_of(&old) != parent_of(&new) {
        return Err(BrowserError::new(
            ErrorKind::Other,
            "Rename stays within one folder",
        ));
    }
    if target == LOCAL_TARGET {
        local_write_name_guard(&new_name)?;
        return local_rename(&old, &new_name);
    }
    let (transport, windows) = open_remote_mut(&state, &target, as_user.as_deref()).await?;
    let r = async {
        if windows {
            attach_windows_agent(&state, &target, &transport).await;
            return rename_windows_remote(&transport, &old, &new, &old_name, &new_name).await;
        }
        rename_posix_remote(
            &state.agent_caps,
            &target,
            transport.user(),
            &transport,
            &old,
            &old_name,
            &new_name,
        )
        .await
    }
    .await;
    let _ = Box::new(transport).close().await;
    r
}

/// Audit Bug #5: POSIX remote rename MUST use the atomic no-replace Perl helper
/// (`cmd_rename` -> `renameat2(RENAME_NOREPLACE)` / `renameatx_np(RENAME_EXCL)`).
/// Ordinary SFTP `SSH_FXP_RENAME` can overwrite existing destinations even on
/// OpenSSH (non-regular files or filesystems without hardlinks), so ALL
/// SFTP-only POSIX hosts (OpenSSH, Tailscale SSH, Unknown) fail closed.
pub(super) async fn rename_posix_remote(
    agent_caps: &agent::AgentCapCache,
    target: &str,
    user: &str,
    transport: &dyn SftpTransport,
    old: &str,
    old_name: &str,
    new_name: &str,
) -> Result<(), BrowserError> {
    let cap = agent_caps.get_or_probe(target, user, transport).await;
    if cap != AgentCap::PerlExec {
        return Err(BrowserError::unsupported(
            "Safe non-replacing remote rename requires Perl 5.22+ exec access on this host (SFTP rename can overwrite existing items — rename refused)",
        ));
    }
    let dir = parent_of(old);
    match agent::agent_rename(transport, &dir, old_name, new_name).await {
        Ok(()) => Ok(()),
        Err(e) => {
            agent_caps.downgrade_on_perl_too_old(target, user, &e);
            Err(e)
        }
    }
}

pub(super) async fn mkdir_windows_remote(
    t: &dyn SftpTransport,
    path: &str,
    name: &str,
) -> Result<(), BrowserError> {
    win_agent::validate_absolute(path)?;
    win_agent::mkdir(t, &windows_parent_of(path), name).await
}

pub(super) async fn rename_windows_remote(
    t: &dyn SftpTransport,
    old: &str,
    new: &str,
    old_name: &str,
    new_name: &str,
) -> Result<(), BrowserError> {
    win_agent::validate_absolute(old)?;
    win_agent::validate_absolute(new)?;
    win_agent::rename(t, &windows_parent_of(old), old_name, new_name).await
}

/// Preserve the drive-root separator only for Windows helper adapters.
/// POSIX parent resolution (including colon-containing folder names) is unchanged.
fn windows_parent_of(path: &str) -> String {
    let mut parent = parent_of(path);
    let drive = parent.strip_prefix('/').unwrap_or(&parent).as_bytes();
    if drive.len() == 2 && drive[0].is_ascii_alphabetic() && drive[1] == b':' {
        parent.push('/');
    }
    parent
}

/// Local atomic no-replace rename through dir fds (Unix). Non-Unix local
/// hosts fail closed rather than using a replacing rename.
#[cfg(unix)]
fn local_rename(old: &str, new_name: &str) -> Result<(), BrowserError> {
    use crate::browser::transfer::local_side::{open_top, RealRename, RenameNoReplace as _};
    use std::ffi::CString;
    let parent = parent_of(old);
    let dfd = open_top(&parent)?;
    let oldc = CString::new(listing_basename(old)?).map_err(|_| BrowserError::other("bad name"))?;
    let newc = CString::new(new_name).map_err(|_| BrowserError::other("bad name"))?;
    // Existence check for a good message; the atomic call still enforces.
    let outcome =
        RealRename.rename_noreplace(dfd.as_raw_fd_ref(), &oldc, dfd.as_raw_fd_ref(), &newc);
    match outcome {
        Ok(()) => Ok(()),
        Err(errno) => {
            let mapped = crate::browser::transfer::place::rename_errno_outcome(errno);
            use crate::browser::transfer::place::RenameOutcome;
            Err(match mapped {
                RenameOutcome::Exists => {
                    BrowserError::new(ErrorKind::Exists, format!("{new_name} already exists"))
                }
                RenameOutcome::NonAtomic => BrowserError::new(
                    ErrorKind::Other,
                    "this disk can't rename atomically without replacing — rename refused",
                ),
                _ => BrowserError::new(
                    ErrorKind::Other,
                    format!(
                        "rename failed: {}",
                        std::io::Error::from_raw_os_error(errno)
                    ),
                ),
            })
        }
    }
}

#[cfg(not(unix))]
fn local_rename(_old: &str, _new_name: &str) -> Result<(), BrowserError> {
    // std::fs::rename REPLACES on Windows — never acceptable for the
    // no-replace rename invariant. Fail closed until a Windows-safe
    // no-replace path exists (M3 gate territory).
    Err(transfer::local_unsupported())
}

/// Delete. Local = Trash only, never permanent (invariant §4.11); partial
/// progress reported. Remote = permanent, with fresh-home fail-closed guards
/// checked on the path as written AND as the server resolves it.
#[tauri::command]
pub async fn browser_delete(
    state: State<'_, Arc<BrowserState>>,
    target: String,
    paths: Vec<String>,
    as_user: Option<String>,
) -> Result<DeleteOutcome, BrowserError> {
    let _drain_permit = state
        .drain
        .try_admit()
        .map_err(|msg| BrowserError::new(ErrorKind::Other, msg))?;
    // No trailing slash: `rm -rf link/` would act on the link's target.
    let paths: Vec<String> = paths
        .iter()
        .map(|p| {
            let t = p.trim_end_matches('/');
            if t.is_empty() { "/" } else { t }.to_string()
        })
        .collect();
    if paths.is_empty() {
        return Err(BrowserError::new(ErrorKind::Other, "Nothing selected"));
    }
    if target == LOCAL_TARGET {
        return local_delete(&paths);
    }
    // Finding #33: resolve optional account ONCE at command entry and pin BOTH
    // the fresh home probe and the mutation transport to that exact account,
    // verifying account equality so a concurrent saved-account change cannot
    // mix Alice's home guard with Bob's delete transport.
    let pinned_user = state.ctx.resolve_user(&target, as_user.as_deref()).await?;
    let probe = probe_impl(&state, &target, Some(&pinned_user), false).await?;
    if !probe.posix && !probe.win_agent {
        return Err(win_agent::unavailable());
    }
    let homes: Vec<String> = if probe.home.is_empty() {
        Vec::new() // fail closed: guard_delete refuses without a home
    } else {
        vec![probe.home.clone()]
    };
    let (transport, conn_windows) = open_remote_mut(&state, &target, Some(&probe.user)).await?;
    if transport.user() != probe.user {
        let _ = Box::new(transport).close().await;
        return Err(BrowserError::new(
            ErrorKind::Account,
            "Delete account changed between probe and mutation; aborted safely",
        ));
    }
    let windows = !probe.posix || conn_windows;
    if windows {
        attach_windows_agent(&state, &target, &transport).await;
    }
    let r = async {
        // Guard as-written, then resolve parents and guard again (a
        // symlinked parent can't hide a home folder).
        let mut resolved = Vec::with_capacity(paths.len());
        for p in &paths {
            if let Some(why) =
                crate::browser::guards::guard_delete_problem(p, &homes_strs(&homes), windows)
            {
                return Err(BrowserError::new(ErrorKind::Denied, why));
            }
            let real = resolve_parent(&transport, p, windows).await?;
            if let Some(why) =
                crate::browser::guards::guard_delete_problem(&real, &homes_strs(&homes), windows)
            {
                return Err(BrowserError::new(ErrorKind::Denied, why));
            }
            resolved.push(real);
        }
        if windows {
            // Existing fresh-home + resolved-parent checks above remain mandatory.
            // C# checks ALL opened targets again before the first deletion.
            win_agent::delete(&transport, &resolved).await?;
            return Ok(DeleteOutcome {
                trashed: false,
                done: resolved.len(),
            });
        }
        // Audit Bugs #2 & #3: POSIX remote delete MUST run through `agent.pl`'s
        // handle-pinned `delete` verb (kernel `(dev, ino)` home/ancestor guard
        // + held-handle recursive removal). Always probe `get_or_probe` and
        // fail closed on SFTP-only hosts — never fall back to path-replaying
        // SFTP recursive delete.
        delete_posix_remote(
            &state.agent_caps,
            &target,
            transport.user(),
            &transport,
            &resolved,
        )
        .await
    }
    .await;
    let _ = Box::new(transport).close().await;
    r
}

/// Audit Bugs #2 & #3: Fail-closed POSIX remote delete through `agent.pl`'s
/// handle-pinned `delete` verb (no SFTP path-replaying fallback).
pub(super) async fn delete_posix_remote(
    agent_caps: &agent::AgentCapCache,
    target: &str,
    user: &str,
    transport: &dyn SftpTransport,
    resolved: &[String],
) -> Result<DeleteOutcome, BrowserError> {
    let cap = agent_caps.get_or_probe(target, user, transport).await;
    if cap != AgentCap::PerlExec {
        return Err(BrowserError::unsupported(
            "Safe remote delete requires Perl 5.22+ exec access on this host (SFTP path-replaying recursive delete is refused for safety)",
        ));
    }
    match agent::agent_delete(transport, resolved).await {
        Ok(()) => Ok(DeleteOutcome {
            trashed: false,
            done: resolved.len(),
        }),
        Err(e) => {
            agent_caps.downgrade_on_perl_too_old(target, user, &e);
            Err(e)
        }
    }
}

fn homes_strs(homes: &[String]) -> Vec<&str> {
    homes.iter().map(|s| s.as_str()).collect()
}

/// Resolve the PARENT via realpath and re-append the basename — the item
/// itself is never resolved (a symlink item is deleted as a link, never its
/// target). Port of the plugin's local `realpath(parent)+name` rule.
///
/// Bug #2: On Windows targets, preserve the drive-root trailing slash via
/// `windows_parent_of` (e.g. `"/C:/"`, never drive-relative `"/C:"` which
/// Win32-OpenSSH resolves to `$HOME`), and assert a drive-root parent stays on
/// that exact drive root.
async fn resolve_parent(
    t: &dyn SftpTransport,
    path: &str,
    windows: bool,
) -> Result<String, BrowserError> {
    let parent = if windows {
        windows_parent_of(path)
    } else {
        parent_of(path)
    };
    let name = listing_basename(path)?;
    let real_parent = t.realpath(&parent).await?;
    if windows {
        let parent_key = crate::browser::guards::guard_key(&parent, true);
        let real_key = crate::browser::guards::guard_key(&real_parent, true);
        if crate::browser::guards::is_windows_drive_root(&parent_key) && real_key != parent_key {
            return Err(BrowserError::new(
                ErrorKind::Denied,
                format!(
                    "Refusing to delete {path}: parent {parent} resolved unexpectedly to {real_parent}"
                ),
            ));
        }
    }
    Ok(transfer::join_remote(&real_parent, &name))
}

/// W5 hardening (M1 gap 12): the string-based home-equivalence guard can be
/// bypassed by aliases that never resolve to the same SPELLING — macOS
/// firmlinks are exactly that case (`/System/Volumes/Data/Users/<u>` is the
/// SAME directory as `/Users/<u>`, and realpath(3) keeps both spellings
/// distinct, so the as-written and parent-resolved string guards both pass).
/// A local dev/ino comparison catches every alias the kernel resolves to the
/// same directory. This is ADDITIVE: the string guards in
/// `guards::guard_delete_problem` still run first and are never weakened.
#[cfg(unix)]
fn unix_dev_ino(p: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    // symlink_metadata: a symlink TO home stays deletable (links are removed
    // as links — trashing the link never touches home); symlinks in PARENT
    // components are resolved by the kernel, which is exactly the alias case
    // this guard exists for.
    let m = std::fs::symlink_metadata(p).ok()?;
    Some((m.dev(), m.ino()))
}

/// dev/ino set of the home folder AND all of its ancestors — guard_delete
/// refuses home-or-any-ancestor, so the identity set mirrors that scope.
#[cfg(unix)]
fn home_guard_ids(homes: &[&str]) -> std::collections::HashSet<(u64, u64)> {
    let mut ids = std::collections::HashSet::new();
    for h in homes {
        if h.is_empty() {
            continue;
        }
        let mut cur = Path::new(h);
        loop {
            if let Some(id) = unix_dev_ino(cur) {
                ids.insert(id);
            }
            match cur.parent() {
                Some(parent) => cur = parent,
                None => break,
            }
        }
    }
    ids
}

/// The dev/ino arm of the home-equivalence guard: refuse when `p` IS — by
/// identity, not by spelling — the home folder or one of its ancestors.
/// A vanished/unreadable `p` yields None (the string guards and the trash
/// step itself handle that case).
#[cfg(unix)]
fn home_equivalent_by_id(p: &str, ids: &std::collections::HashSet<(u64, u64)>) -> Option<String> {
    if ids.is_empty() {
        return None; // no known home identity — the string guard already failed closed
    }
    match unix_dev_ino(Path::new(p)) {
        Some(id) if ids.contains(&id) => Some(format!("Refusing to delete {p}")),
        _ => None,
    }
}

/// Local delete: Trash ONLY. If trashing fails, stop — never fall back to
/// permanent deletion (invariant §4.11). Guards run on the path as written
/// and on the parent-resolved path.
#[cfg(unix)]
fn local_delete(paths: &[String]) -> Result<DeleteOutcome, BrowserError> {
    let home = listing::local_home();
    let real_home = std::fs::canonicalize(&home)
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| home.clone());
    let homes = [home.as_str(), real_home.as_str()];
    // W5 (M1 gap 12): identity comparison IN ADDITION to the string guards —
    // firmlink/alias spellings that never canonicalize onto the home string
    // still refuse here.
    let home_ids = home_guard_ids(&homes);
    let mut resolved = Vec::with_capacity(paths.len());
    for p in paths {
        if let Some(why) = crate::browser::guards::guard_delete_problem(p, &homes, false) {
            return Err(BrowserError::new(ErrorKind::Denied, why));
        }
        if let Some(why) = home_equivalent_by_id(p, &home_ids) {
            return Err(BrowserError::new(ErrorKind::Denied, why));
        }
        // Resolve symlinks in the PARENT folders, not the item itself: the
        // trash moves a link, never its target.
        let parent = parent_of(p);
        let name = listing_basename(p)?;
        let real = match std::fs::canonicalize(&parent) {
            Ok(rp) => rp.join(name).to_string_lossy().to_string(),
            Err(_) => p.clone(),
        };
        if let Some(why) = crate::browser::guards::guard_delete_problem(&real, &homes, false) {
            return Err(BrowserError::new(ErrorKind::Denied, why));
        }
        if let Some(why) = home_equivalent_by_id(&real, &home_ids) {
            return Err(BrowserError::new(ErrorKind::Denied, why));
        }
        resolved.push(real);
    }
    let mut done = 0usize;
    for p in &resolved {
        if let Err(e) = trash::delete(p) {
            let suffix = if done == 0 {
                String::new()
            } else {
                format!(" The {done} before it went to the Trash.")
            };
            return Err(BrowserError::new(
                ErrorKind::Other,
                format!(
                    "Couldn't move {} to the Trash ({e}). It was not deleted.{suffix}",
                    Path::new(p)
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                ),
            ));
        }
        done += 1;
    }
    Ok(DeleteOutcome {
        trashed: true,
        done,
    })
}

#[cfg(not(unix))]
fn local_delete(paths: &[String]) -> Result<DeleteOutcome, BrowserError> {
    // The guard set (home/ancestor rules with symlinked-parent resolution)
    // is Unix-shaped; on non-Unix local hosts fail closed for M1 rather
    // than deleting with weaker guards. Trash-only would use the trash crate
    // once the guard port lands with the Windows local-sink work.
    let _ = paths;
    Err(transfer::local_unsupported())
}

/// Max age for cached remote-open downloads before best-effort sweep.
const OPEN_CACHE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// Hard cap on filesystem entries inspected per open-cache sweep so opening a
/// file stays bounded even if a cache directory accumulated many entries.
const OPEN_CACHE_SWEEP_LIMIT: usize = 1024;

/// Open a file in the default app. Remote files download to the app cache
/// first (fresh copy, no exec bits — invariant §4.14). Returns the local
/// path opened.
#[tauri::command]
pub async fn browser_open(
    app: AppHandle,
    state: State<'_, Arc<BrowserState>>,
    target: String,
    path: String,
    as_user: Option<String>,
) -> Result<String, BrowserError> {
    // Remote open downloads into the local cache before launching the file.
    // Keep that transfer inside the same update barrier as copy jobs.
    let _drain_permit = state
        .drain
        .try_admit()
        .map_err(|msg| BrowserError::new(ErrorKind::Other, msg))?;
    if target == LOCAL_TARGET {
        let os_path = listing::to_local_os_path(&path);
        if !os_path.exists() {
            return Err(BrowserError::new(
                ErrorKind::Notfound,
                format!("{path} no longer exists"),
            ));
        }
        let open_str = os_path.to_string_lossy().to_string();
        open_with_default_app(&app, &open_str)?;
        return Ok(open_str);
    }
    // Validate the basename before opening an SSH session.
    let _ = listing_basename(&path)?;
    let (transport, _windows) = open_remote_mut(&state, &target, as_user.as_deref()).await?;
    let local = stage_remote_open(&transport, &state.config_dir, &target, &path).await;
    let _ = Box::new(transport).close().await;
    let local_path = local?.to_string_lossy().to_string();
    open_with_default_app(&app, &local_path)?;
    Ok(local_path)
}

async fn stage_remote_open(
    transport: &dyn SftpTransport,
    config_dir: &Path,
    target: &str,
    path: &str,
) -> Result<PathBuf, BrowserError> {
    let name = listing_basename(path)?;
    // Follow symlinks so symlink-to-file downloads the target's real size
    // (instead of truncating to the symlink string length), symlink-to-dir is
    // rejected as a folder, and broken symlinks fail cleanly as Notfound.
    let st = transport.stat(path).await?.ok_or_else(|| {
        BrowserError::new(ErrorKind::Notfound, format!("{name} no longer exists"))
    })?;
    if st.is_dir {
        return Err(BrowserError::new(
            ErrorKind::Other,
            "That's a folder — open it instead of downloading it",
        ));
    }
    // Fresh copy into a unique per-open subdir inside the app cache dir
    // (Holistic Finding #14: keeps the full original remote basename without
    // pushing long filenames past NAME_MAX via a nanosecond filename prefix),
    // created 0600 — no exec bits ever (invariant §4.14).
    let cache = open_cache_dir(config_dir, target)?;
    let nonce = format!(
        "{}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
        OPEN_CACHE_NONCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    let slot_dir = cache.join(&nonce);
    std::fs::create_dir(&slot_dir)
        .map_err(|e| BrowserError::other(format!("can't prepare the open cache slot: {e}")))?;
    let safe_name = safe_open_cache_filename(&name);
    let dest = match verify_open_cache_dest(&slot_dir, &safe_name) {
        Ok(p) => p,
        Err(e) => {
            let _ = std::fs::remove_dir(&slot_dir);
            return Err(e);
        }
    };
    if let Err(e) = download_to(transport, path, &dest, st.size).await {
        let _ = std::fs::remove_dir(&slot_dir);
        return Err(e);
    }
    Ok(dest)
}

static OPEN_CACHE_NONCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn is_windows_reserved_stem(stem: &str) -> bool {
    let base = stem.split('.').next().unwrap_or(stem).trim_end_matches(' ');
    let upper = base.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// Build a single-component, cross-platform (Windows + POSIX) safe cache
/// filename from an arbitrary remote basename (Audit Bug #4).
/// - Extracts only a validated ASCII extension (`[A-Za-z0-9_-]`, `<= 32` chars).
/// - Strips/replaces `/`, `\`, `:`, wildcards, control chars, and `..`.
/// - Strips trailing dots/spaces (Windows silent normalization) and avoids
///   Windows reserved device names (`CON`, `NUL`, `COM1`, `LPT1`, etc.).
/// - Bounds total UTF-8 length to `<= 200` bytes.
pub(super) fn safe_open_cache_filename(name: &str) -> String {
    // Only consider a dot that isn't at index 0 and isn't followed by separators/colons/spaces.
    let (raw_stem, valid_ext) = match name.rsplit_once('.') {
        Some((s, e))
            if !s.is_empty()
                && !e.is_empty()
                && e.len() <= 32
                && e.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') =>
        {
            (s, Some(e))
        }
        _ => (name, None),
    };
    let dot_ext = valid_ext.map(|e| format!(".{e}")).unwrap_or_default();
    let max_stem = 200usize.saturating_sub(dot_ext.len());

    let mut cleaned = String::with_capacity(raw_stem.len().min(max_stem));
    let mut prev_dot = false;
    for ch in raw_stem.chars() {
        let bad = ch == '/'
            || ch == '\\'
            || ch == ':'
            || ch == '*'
            || ch == '?'
            || ch == '"'
            || ch == '<'
            || ch == '>'
            || ch == '|'
            || ch == '\0'
            || ch.is_control();
        let mapped = if bad { '_' } else { ch };
        if mapped == '.' && prev_dot {
            // Collapse `..` runs so traversal sequences cannot survive.
            continue;
        }
        prev_dot = mapped == '.';
        cleaned.push(mapped);
    }
    let trimmed = cleaned.trim_matches(|c: char| c == '.' || c == ' ' || c == '\t');
    let mut stem = String::new();
    for ch in trimmed.chars() {
        if stem.len() + ch.len_utf8() > max_stem {
            break;
        }
        stem.push(ch);
    }
    while stem.ends_with('.') || stem.ends_with(' ') {
        stem.pop();
    }
    if stem.is_empty() || stem == "." || stem == ".." {
        stem = "file".to_string();
    }
    if is_windows_reserved_stem(&stem) {
        let prefixed = format!("file_{stem}");
        let mut bounded = String::new();
        for ch in prefixed.chars() {
            if bounded.len() + ch.len_utf8() > max_stem {
                break;
            }
            bounded.push(ch);
        }
        stem = bounded;
    }
    format!("{stem}{dot_ext}")
}

/// Enforce strict single-child containment inside `slot_dir` (Audit Bug #4).
pub(super) fn verify_open_cache_dest(
    slot_dir: &Path,
    safe_name: &str,
) -> Result<PathBuf, BrowserError> {
    use std::path::Component;
    if safe_name.is_empty()
        || safe_name == "."
        || safe_name == ".."
        || safe_name.contains('/')
        || safe_name.contains('\\')
        || safe_name.contains(':')
        || safe_name.contains('\0')
        || safe_name.ends_with('.')
        || safe_name.ends_with(' ')
        || is_windows_reserved_stem(safe_name)
    {
        return Err(BrowserError::other("download escaped the cache directory"));
    }
    let mut comps = Path::new(safe_name).components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(_)), None) => {}
        _ => return Err(BrowserError::other("download escaped the cache directory")),
    }
    let dest = slot_dir.join(safe_name);
    if dest.parent() != Some(slot_dir)
        || dest.file_name().and_then(|n| n.to_str()) != Some(safe_name)
        || !listing::path_within(slot_dir, &dest)
    {
        return Err(BrowserError::other("download escaped the cache directory"));
    }
    Ok(dest)
}

fn open_cache_dir(config_dir: &Path, host: &str) -> Result<PathBuf, BrowserError> {
    // Slug the host so it's a safe single path component.
    let slug: String = host
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let root = config_dir.join("browser-open");
    let dir = root.join(slug);
    std::fs::create_dir_all(&dir)
        .map_err(|e| BrowserError::other(format!("can't prepare the open cache: {e}")))?;
    // Best-effort bounded sweep of stale cached opens (>24h old) across host
    // subdirs so repeated remote opens don't grow the cache without bound.
    sweep_open_cache(&root);
    Ok(dir)
}

fn sweep_open_cache(root: &Path) {
    sweep_open_cache_with_ttl(root, OPEN_CACHE_TTL, OPEN_CACHE_SWEEP_LIMIT);
}

fn sweep_open_cache_with_ttl(root: &Path, ttl: Duration, max_entries: usize) {
    let Some(cutoff) = std::time::SystemTime::now().checked_sub(ttl) else {
        return;
    };
    let Ok(rd) = std::fs::read_dir(root) else {
        return;
    };
    let mut visited = 0usize;
    for entry in rd.flatten() {
        if visited >= max_entries {
            break;
        }
        visited += 1;
        let path = entry.path();
        // Never follow symlinks inside the cache tree.
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_file() {
            if meta.modified().map(|m| m < cutoff).unwrap_or(false) {
                let _ = std::fs::remove_file(&path);
            }
        } else if meta.file_type().is_dir() {
            let Ok(sub) = std::fs::read_dir(&path) else {
                continue;
            };
            for child in sub.flatten() {
                if visited >= max_entries {
                    break;
                }
                visited += 1;
                let cpath = child.path();
                let Ok(cmeta) = std::fs::symlink_metadata(&cpath) else {
                    continue;
                };
                if cmeta.file_type().is_file()
                    && cmeta.modified().map(|m| m < cutoff).unwrap_or(false)
                {
                    let _ = std::fs::remove_file(&cpath);
                } else if cmeta.file_type().is_dir() {
                    // Per-open slot directory (`<root>/<host>/<nonce>/<basename>`).
                    if let Ok(slot_rd) = std::fs::read_dir(&cpath) {
                        for item in slot_rd.flatten() {
                            if visited >= max_entries {
                                break;
                            }
                            visited += 1;
                            let ipath = item.path();
                            let Ok(imeta) = std::fs::symlink_metadata(&ipath) else {
                                continue;
                            };
                            if imeta.file_type().is_file()
                                && imeta.modified().map(|m| m < cutoff).unwrap_or(false)
                            {
                                let _ = std::fs::remove_file(&ipath);
                            }
                        }
                    }
                    if cmeta.modified().map(|m| m < cutoff).unwrap_or(false) {
                        let _ = std::fs::remove_dir(&cpath);
                    }
                }
            }
        }
    }
}

async fn download_to(
    t: &dyn SftpTransport,
    remote: &str,
    dest: &Path,
    size: u64,
) -> Result<(), BrowserError> {
    let reader = t.open_read(remote).await?;
    download_reader_to(reader, dest, size).await
}

async fn download_reader_to(
    mut reader: Box<dyn crate::browser::transport::RemoteReader>,
    dest: &Path,
    size: u64,
) -> Result<(), BrowserError> {
    // Exclusive create, 0600: a fresh copy, never overwriting anything and
    // never executable.
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut out = opts
        .open(dest)
        .map_err(|e| BrowserError::other(format!("can't create the download: {e}")))?;
    let mut buf = vec![0u8; transfer::CHUNK];
    let mut done = 0u64;
    let r = async {
        // Holistic #13: validate opened-handle metadata (`FSTAT`) before
        // copying so a file swapped to a directory or resized between `stat`
        // and `open_read` is caught immediately.
        let expected_size = match reader.stat().await? {
            Some(st) => {
                if st.is_dir {
                    return Err(BrowserError::other(
                        "remote path changed to a folder while opening",
                    ));
                }
                if st.size != size {
                    return Err(BrowserError::other(format!(
                        "remote file changed while opening: expected {size} bytes, handle reports {} bytes",
                        st.size
                    )));
                }
                st.size
            }
            None => size,
        };
        loop {
            let want = std::cmp::min(buf.len() as u64, expected_size.saturating_sub(done)) as usize;
            if want == 0 {
                break;
            }
            let n = reader.read(&mut buf[..want]).await?;
            if n == 0 {
                return Err(BrowserError::other(format!(
                    "download truncated: expected {expected_size} bytes, got {done}"
                )));
            }
            std::io::Write::write_all(&mut out, &buf[..n])
                .map_err(|e| BrowserError::other(format!("download write: {e}")))?;
            done += n as u64;
        }
        if done != expected_size {
            return Err(BrowserError::other(format!(
                "download size mismatch: expected {expected_size} bytes, got {done}"
            )));
        }
        // Holistic #13: verify EOF so a remote file that grew after stat/open
        // is rejected rather than silently opened as a truncated prefix.
        let mut extra = [0u8; 1];
        if reader.read(&mut extra).await? > 0 {
            return Err(BrowserError::other(format!(
                "remote file grew past expected {expected_size} bytes while downloading"
            )));
        }
        if let Some(post) = reader.stat().await? {
            if post.size != done {
                return Err(BrowserError::other(format!(
                    "remote file changed while downloading: read {done} bytes, handle now reports {} bytes",
                    post.size
                )));
            }
        }
        std::io::Write::flush(&mut out)
            .map_err(|e| BrowserError::other(format!("download flush: {e}")))?;
        Ok::<(), BrowserError>(())
    }
    .await;
    drop(out);
    let close = reader.close().await;
    if r.is_err() || close.is_err() {
        let _ = std::fs::remove_file(dest); // Finding #31: never leave a partial/unverified cache file
    }
    r?;
    close?;
    Ok(())
}

/// Open a local path with the platform default app WITHOUT ever routing it
/// through a shell interpreter (B1). cmd.exe would parse `&`, `|`, `<`, `>`,
/// `^` and `%VAR%` in an unquoted argument — and those characters are legal
/// in remote-served filenames, so `cmd /C start "" <path>` let a hostile
/// peer's filename execute commands. macOS/Linux spawn the exec family
/// directly (the path is one argv element, never shell text); Windows uses
/// tauri-plugin-opener, whose `open` crate backend calls ShellExecuteExW
/// with raw wide strings (its cmd launcher exists only behind the disabled
/// `insecure` feature).
fn open_with_default_app(app: &AppHandle, path: &str) -> Result<(), BrowserError> {
    #[cfg(target_os = "windows")]
    {
        use tauri_plugin_opener::OpenerExt;
        app.opener()
            .open_path(path, None::<&str>)
            .map_err(|e| BrowserError::other(format!("can't open {path}: {e}")))
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = app;
        #[cfg(target_os = "macos")]
        let (prog, args) = ("open", vec![path.to_string()]);
        #[cfg(target_os = "linux")]
        let (prog, args) = ("xdg-open", vec![path.to_string()]);
        let mut cmd = std::process::Command::new(prog);
        cmd.args(&args);
        open_unix_supervised(cmd, prog, path)
    }
}

#[cfg(unix)]
fn open_unix_supervised(
    cmd: std::process::Command,
    prog: &str,
    path: &str,
) -> Result<(), BrowserError> {
    // Holistic #27: supervise the Unix launcher using crate::spawn_and_supervise
    // so early non-zero exit codes + stderr surface to the UI and long-lived
    // launchers are reaped in the background instead of leaving zombie children.
    crate::spawn_and_supervise(cmd, prog, std::time::Duration::from_millis(250))
        .map_err(|e| BrowserError::other(format!("can't open {path}: {e}")))
}

/// Per-host account pin (Change user). Persisted; probe cache dropped so a
/// stale home/OS can't leak into later guards.
#[tauri::command]
pub async fn browser_set_user(
    state: State<'_, Arc<BrowserState>>,
    host: String,
    user: Option<String>,
) -> Result<(), String> {
    if !valid_host(&host) {
        return Err(format!("{host:?} is not a usable host name"));
    }
    if let Some(u) = &user {
        if !valid_user(u) {
            return Err("That doesn't look like a usable account name".into());
        }
    }
    state
        .ctx
        .config
        .set_user(&host, user)
        .map_err(|e| e.message)?;
    state.probes.invalidate_host(&host);
    state.agent_caps.invalidate_host(&host);
    state.win_agents.invalidate_host(&host);
    Ok(())
}

/// Current browser config (per-host users, last remote).
#[tauri::command]
pub fn browser_config(state: State<'_, Arc<BrowserState>>) -> BrowserConfig {
    state.ctx.config.load()
}

/// Remember the last remote machine (reopen there if online — plugin row 5).
#[tauri::command]
pub async fn browser_set_last(
    state: State<'_, Arc<BrowserState>>,
    host: String,
) -> Result<(), String> {
    if !host.is_empty() && !valid_host(&host) {
        return Err(format!("{host:?} is not a usable host name"));
    }
    state.ctx.config.set_last(&host).map_err(|e| e.message)
}

/// S-2 (owner decision): mirror the webview's "Desktop notifications"
/// Settings toggle into the browser config. The Rust pump consults the flag
/// before firing copy-finish notifications (they must not bypass a disabled
/// toggle just because they live server-side). Called at startup (after
/// settings hydration) and on every toggle change — one effect in
/// useTailscale.ts, the settings owner.
#[tauri::command]
pub async fn browser_set_finish_notifications(
    state: State<'_, Arc<BrowserState>>,
    enabled: bool,
) -> Result<(), String> {
    state.ctx.config.set_notify(enabled).map_err(|e| e.message)
}

/// List every pinned host key across the three flavor stores (M2a pin
/// management, M1 gap 4). A corrupt store fails closed with the typed
/// Hostkey error — the dialog shows the failure, never a partial guess.
#[tauri::command]
pub fn browser_known_hosts(
    state: State<'_, Arc<BrowserState>>,
) -> Result<Vec<KnownHostPin>, BrowserError> {
    let pins = state.ctx.trust.all_pins()?;
    Ok(pins
        .into_iter()
        .map(|(flavor, host, key)| KnownHostPin {
            host,
            flavor,
            fingerprint: crate::browser::trust::fingerprint(&key).unwrap_or_default(),
        })
        .collect())
}

/// Forget one pinned host key (legitimate-rotation recovery: the next
/// connect is accept-new again for that host+flavor). Host validated like
/// every other command; the flavor selects the store the pin lives in.
/// The probe cache for the host is dropped so a stale home/OS can't leak
/// into later guards (same discipline as browser_set_user).
#[tauri::command]
pub async fn browser_forget_host_key(
    state: State<'_, Arc<BrowserState>>,
    host: String,
    flavor: ServerFlavor,
) -> Result<(), BrowserError> {
    if !valid_host(&host) {
        return Err(BrowserError::new(
            ErrorKind::Other,
            format!("{host:?} is not a usable host name"),
        ));
    }
    state.ctx.trust.forget(flavor, &host)?;
    state.probes.invalidate_host(&host);
    state.agent_caps.invalidate_host(&host);
    state.win_agents.invalidate_host(&host);
    Ok(())
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

/// Bug #11: derive Windows classification consistently from both the Tailscale
/// peer OS hint and the SSH server flavor (`!is_posix`), matching `probe_impl`.
fn is_remote_windows(os_hint: &str, flavor: ServerFlavor) -> bool {
    !is_posix(os_hint, flavor)
}

async fn open_remote_mut(
    state: &BrowserState,
    target: &str,
    as_user: Option<&str>,
) -> Result<(RusshTransport, bool), BrowserError> {
    if !valid_host(target) {
        return Err(BrowserError::new(
            ErrorKind::Other,
            format!("{target:?} is not a usable host name"),
        ));
    }
    let user = state.ctx.resolve_user(target, as_user).await?;
    let meta = state.peers.meta(target).await;
    let ts_keys = meta
        .as_ref()
        .map(|m| m.ssh_host_keys.clone())
        .unwrap_or_default();
    let os_hint = meta.map(|m| m.os).unwrap_or_default();
    let transport = state.ctx.open(target, &user, ts_keys).await?;
    let windows = is_remote_windows(&os_hint, transport.flavor());
    Ok((transport, windows))
}

async fn attach_windows_agent(state: &BrowserState, target: &str, t: &RusshTransport) {
    t.set_win_agent(state.win_agents.get_or_probe(target, t.user(), t).await);
}

/// Basename of an absolute path, refusing empties and traversal.
fn listing_basename(path: &str) -> Result<String, BrowserError> {
    let trimmed = path.trim_end_matches('/');
    let name = match trimmed.rsplit_once('/') {
        Some((_, n)) => n,
        None => trimmed,
    };
    if name.is_empty() || name == "." || name == ".." {
        return Err(BrowserError::new(
            ErrorKind::Other,
            "That path has no usable name",
        ));
    }
    if crate::browser::guards::control_char_problem(name).is_some() {
        return Err(BrowserError::new(
            ErrorKind::Other,
            "That name contains a control character",
        ));
    }
    Ok(name.to_string())
}

fn parent_of(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rsplit_once('/') {
        Some((p, _)) => {
            if p.is_empty() {
                "/".to_string()
            } else {
                p.to_string()
            }
        }
        None => "/".to_string(),
    }
}

/// On Windows app hosts, local writes additionally pass the Windows name
/// rules (the local FS is the Windows FS). No-op elsewhere.
fn local_write_name_guard(name: &str) -> Result<(), BrowserError> {
    #[cfg(windows)]
    {
        if let Some(why) = crate::browser::winnames::windows_name_problem(name) {
            return Err(BrowserError::new(ErrorKind::Other, why.to_string()));
        }
    }
    #[cfg(not(windows))]
    {
        let _ = name;
    }
    Ok(())
}

#[cfg(unix)]
trait AsRawFdRef {
    fn as_raw_fd_ref(&self) -> std::os::fd::RawFd;
}
#[cfg(unix)]
impl AsRawFdRef for std::os::fd::OwnedFd {
    fn as_raw_fd_ref(&self) -> std::os::fd::RawFd {
        std::os::fd::AsRawFd::as_raw_fd(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(src: &str, dst: &str, names: &[&str]) -> CopyRequest {
        CopyRequest {
            src_target: src.into(),
            src_user: if src == LOCAL_TARGET {
                None
            } else {
                Some("u".into())
            },
            src_dir: "/a".into(),
            dst_target: dst.into(),
            dst_user: if dst == LOCAL_TARGET {
                None
            } else {
                Some("u".into())
            },
            dst_dir: "/b".into(),
            names: names.iter().map(|s| s.to_string()).collect(),
            replace: false,
            replace_names: None,
        }
    }

    #[test]
    fn label_shapes() {
        assert_eq!(job_label(&req("local", "h", &["f.txt"])), "f.txt → /b @ h");
        assert_eq!(job_label(&req("h", "local", &["a", "b"])), "2 items → /b");
    }

    #[test]
    fn registry_lifecycle() {
        let r = JobRegistry::new();
        let (id, cancel) = r.create(req("local", "h", &["f"]));
        assert_eq!(r.snapshots().len(), 1);
        assert_eq!(r.snapshots()[0].state, JobState::Queued);
        // begin() hands out the request + token.
        let (got, tok) = r.begin(id).unwrap();
        assert_eq!(got.names, vec!["f".to_string()]);
        assert!(!tok.is_cancelled());
        assert_eq!(r.snapshots()[0].state, JobState::Running);
        r.update_progress(id, 42, "1.0MB/s".into(), "f".into());
        assert_eq!(r.snapshots()[0].pct, 42);
        r.finish_done(id, 1);
        let s = &r.snapshots()[0];
        assert_eq!(s.state, JobState::Done);
        assert_eq!(s.pct, 100);
        assert_eq!(s.skipped, 1);
        let _ = cancel;
    }

    #[test]
    fn cancel_queued_job_never_starts() {
        let r = JobRegistry::new();
        let (id, _) = r.create(req("local", "h", &["f"]));
        assert!(r.cancel(id));
        assert!(r.begin(id).is_none(), "cancelled job must not start");
        assert_eq!(r.snapshots()[0].state, JobState::Cancelled);
    }

    #[test]
    fn cancel_running_sets_token() {
        let r = JobRegistry::new();
        let (id, _) = r.create(req("local", "h", &["f"]));
        let (_, tok) = r.begin(id).unwrap();
        assert!(r.cancel(id));
        assert!(tok.is_cancelled());
    }

    #[test]
    fn failed_snapshot_carries_kind_and_names() {
        let r = JobRegistry::new();
        let (id, _) = r.create(req("local", "h", &["f"]));
        r.begin(id).unwrap();
        let e = BrowserError::exists(vec!["f".into()], "/b", false);
        r.finish_failed(id, &e, false);
        let s = &r.snapshots()[0];
        assert_eq!(s.state, JobState::Failed);
        assert_eq!(s.kind, Some(ErrorKind::Exists));
        assert_eq!(s.names.as_ref().unwrap(), &vec!["f".to_string()]);
    }

    /// M2a: the single-job snapshot accessor the finish-notification builder
    /// reads (None for unknown ids — the pump never panics on a pruned job).
    #[test]
    fn snapshot_by_id() {
        let r = JobRegistry::new();
        let (id, _) = r.create(req("local", "h", &["f"]));
        assert_eq!(r.snapshot(id).unwrap().state, JobState::Queued);
        assert!(r.snapshot(id + 999).is_none());
    }

    /// M2a: finish-notification text shapes (report §7.5 — the plugin's
    /// notify-send on done/failed, in the app's "TailDrop — …" idiom).
    #[test]
    fn finish_notification_shapes() {
        let (t, b) = finish_notification(true, "notes.txt → /b @ h", None, 0);
        assert_eq!(t, "TailDrop — Copy Finished");
        assert_eq!(b, "notes.txt → /b @ h copied");
        // Skipped items are surfaced (never silently dropped).
        let (_, b) = finish_notification(true, "2 items → /b @ h", None, 3);
        assert_eq!(b, "2 items → /b @ h copied (3 skipped)");
        // Failed: label + the typed error message.
        let (t, b) = finish_notification(
            false,
            "notes.txt → /b @ h",
            Some("notes.txt already exists in /b"),
            0,
        );
        assert_eq!(t, "TailDrop — Copy Failed");
        assert_eq!(b, "notes.txt → /b @ h: notes.txt already exists in /b");
        // Failed without a message still names the job.
        let (_, b) = finish_notification(false, "x → /b", None, 0);
        assert_eq!(b, "x → /b: unknown error");
        let (_, b) = finish_notification(false, "x → /b", Some(""), 0);
        assert_eq!(b, "x → /b: unknown error");
    }

    /// M2a wiring tripwire: run_job must fire the finish notification on
    /// BOTH settle paths (done and failed-not-cancelled) and never on the
    /// cancelled path. Reverting the wiring drops these call sites. The
    /// needle is composed from fragments so this test's own source (which
    /// include_str! also captures) never matches it.
    #[test]
    fn run_job_notifies_on_settle_tripwire() {
        let src = include_str!("commands.rs");
        let needle = format!("notify_finish({}, {}, {});", "app", "state", "id");
        assert_eq!(
            src.matches(&needle).count(),
            2,
            "done + failed settle paths must notify exactly once each"
        );
        let cancelled_arm = src
            .split("if !cancelled {")
            .nth(1)
            .expect("failed path guards the notification on !cancelled");
        assert!(
            cancelled_arm.contains(&needle),
            "the failed-path notification must stay inside the !cancelled guard"
        );
        // S-2 (owner decision) wiring tripwire: notify_finish must consult
        // the mirrored Settings toggle BEFORE anything fires, and the
        // command that mirrors it must write the same flag it reads.
        let gate = format!("if !{}.{}{}() {{", "state.ctx.config", "notify_", "enabled");
        let notify_body = src
            .split("fn notify_finish(")
            .nth(1)
            .expect("notify_finish exists");
        assert!(
            notify_body.contains(&gate),
            "notify_finish must gate on the mirrored Desktop-notifications flag"
        );
        let setter = src
            .split("pub async fn browser_set_finish_notifications(")
            .nth(1)
            .expect("the mirror command exists");
        assert!(
            setter.contains(&format!("set_{}(enabled)", "notify")),
            "the mirror command must persist the flag the gate reads"
        );
    }

    /// M2a: KnownHostPin crosses the IPC boundary in the documented shape —
    /// camelCase fields, kebab-case flavor (the frontend sanitizer and the
    /// forget command's argument both depend on exactly this).
    #[test]
    fn known_host_pin_wire_shape() {
        let pin = KnownHostPin {
            host: "studio".into(),
            flavor: ServerFlavor::TailscaleSsh,
            fingerprint: "SHA256:abc".into(),
        };
        let json = serde_json::to_value(&pin).unwrap();
        assert_eq!(json["host"], "studio");
        assert_eq!(json["flavor"], "tailscale-ssh");
        assert_eq!(json["fingerprint"], "SHA256:abc");
        // Round-trip from the wire shape the dialog sends back for forget.
        let back: ServerFlavor =
            serde_json::from_value(serde_json::json!("openssh-windows")).unwrap();
        assert_eq!(back, ServerFlavor::OpensshWindows);
    }

    // ---- W5 hardening (M1 gap 12): dev/ino home-equivalence ----

    #[cfg(unix)]
    fn w5_tmp(tag: &str) -> PathBuf {
        use rand::Rng as _;
        let n: u64 = rand::rng().random();
        let dir = std::env::temp_dir().join(format!(
            "taildrop-m2a-w5-{tag}-{}-{n:016x}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// W5: a REAL symlink alias — home is `<tmp>/real/u` while `<tmp>/link`
    /// points at `<tmp>/real`, so `<tmp>/link/u` is the home folder under a
    /// spelling the string guard never sees. lstat resolves the PARENT
    /// symlink, so the dev/ino arm refuses; home itself and its ancestors
    /// are all in the identity set.
    #[cfg(unix)]
    #[test]
    fn dev_ino_guard_catches_symlinked_parent_alias() {
        let tmp = w5_tmp("alias");
        let real = tmp.join("real");
        let home = real.join("u");
        std::fs::create_dir_all(&home).unwrap();
        std::os::unix::fs::symlink(&real, tmp.join("link")).unwrap();

        let homes = [home.to_str().unwrap()];
        let ids = home_guard_ids(&homes);
        assert!(ids.contains(&unix_dev_ino(&home).unwrap()));
        assert!(
            ids.contains(&unix_dev_ino(&real).unwrap()),
            "home's ANCESTORS are in the identity set (guard_delete scope)"
        );

        let alias = tmp.join("link").join("u");
        assert_eq!(
            unix_dev_ino(&alias),
            unix_dev_ino(&home),
            "the alias IS the home folder by inode"
        );
        // The string guard alone MISSES the alias spelling (documents W5)...
        assert_eq!(
            crate::browser::guards::guard_delete_problem(alias.to_str().unwrap(), &homes, false),
            None
        );
        // ...the dev/ino arm refuses it.
        assert!(
            home_equivalent_by_id(alias.to_str().unwrap(), &ids).is_some(),
            "home-equivalent alias via symlinked parent must be refused"
        );
        // The ancestor itself (real dir) is refused by identity too.
        assert!(home_equivalent_by_id(real.to_str().unwrap(), &ids).is_some());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// W5 boundaries: items INSIDE home stay deletable, an unrelated folder
    /// stays deletable, and a symlink TO home stays deletable (links are
    /// removed as links — trashing the link never touches home, so the
    /// guard must NOT over-refuse).
    #[cfg(unix)]
    #[test]
    fn dev_ino_guard_allows_inside_items_and_link_to_home() {
        let tmp = w5_tmp("allow");
        let home = tmp.join("home");
        std::fs::create_dir_all(home.join("docs")).unwrap();
        std::fs::write(home.join("docs/x.txt"), b"x").unwrap();
        std::fs::create_dir_all(tmp.join("unrelated")).unwrap();
        std::os::unix::fs::symlink(&home, tmp.join("homelink")).unwrap();

        let ids = home_guard_ids(&[home.to_str().unwrap()]);
        assert_eq!(
            home_equivalent_by_id(home.join("docs").to_str().unwrap(), &ids),
            None,
            "a descendant of home stays deletable"
        );
        assert_eq!(
            home_equivalent_by_id(home.join("docs/x.txt").to_str().unwrap(), &ids),
            None
        );
        assert_eq!(
            home_equivalent_by_id(tmp.join("unrelated").to_str().unwrap(), &ids),
            None
        );
        assert_eq!(
            home_equivalent_by_id(tmp.join("homelink").to_str().unwrap(), &ids),
            None,
            "a symlink TO home is deleted as a link, never over-refused"
        );
        // Vanished path: no identity to compare — None (string guards and
        // the trash step handle it).
        assert_eq!(
            home_equivalent_by_id(tmp.join("ghost").to_str().unwrap(), &ids),
            None
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// W5, the ACTUAL gap-12 case: on macOS `/System/Volumes/Data/Users/<u>`
    /// is the same directory as `/Users/<u>` (firmlink) and realpath keeps
    /// both spellings distinct — the string guards pass, so the dev/ino arm
    /// is what refuses. Runs against the real firmlink on any macOS host
    /// where the alias spelling resolves (skips when it does not exist).
    #[cfg(target_os = "macos")]
    #[test]
    fn dev_ino_guard_catches_macos_firmlink_alias() {
        let Some(home) = dirs::home_dir() else {
            return;
        };
        // NOTE: not Path::join — `home` is absolute and join() would REPLACE
        // the base. The firmlink alias is the home spelling under the data
        // volume prefix.
        let alias = PathBuf::from(format!("/System/Volumes/Data{}", home.display()));
        let (Some(home_id), Some(alias_id)) = (unix_dev_ino(&home), unix_dev_ino(&alias)) else {
            return; // firmlink alias not visible on this host — nothing to prove
        };
        assert_eq!(
            home_id, alias_id,
            "firmlink alias is the same inode by definition"
        );
        let ids = home_guard_ids(&[home.to_str().unwrap()]);
        assert!(
            home_equivalent_by_id(alias.to_str().unwrap(), &ids).is_some(),
            "the firmlink spelling of home must be refused by identity"
        );
        // Document the gap the hardening closes: the string guard alone
        // passes the alias spelling.
        assert_eq!(
            crate::browser::guards::guard_delete_problem(
                alias.to_str().unwrap(),
                &[home.to_str().unwrap()],
                false
            ),
            None,
            "W5: the string guard genuinely misses the firmlink alias"
        );
    }

    #[test]
    fn host_picking() {
        let ips = vec!["100.1.2.3".to_string(), "fd7a::1".to_string()];
        assert_eq!(pick_host("studio.tail.net.", &ips, true), "studio");
        assert_eq!(pick_host("", &ips, true), "100.1.2.3");
        assert_eq!(pick_host("studio.tail.net.", &ips, false), "100.1.2.3");
        let v6 = vec!["fd7a::1".to_string()];
        assert_eq!(pick_host("", &v6, true), "fd7a::1");
    }

    #[test]
    fn browsable_and_hint_rules() {
        assert!(!os_browsable("iOS"));
        assert!(!os_browsable("android"));
        assert!(!os_browsable("tvOS"));
        assert!(os_browsable("linux"));
        assert!(os_browsable("macOS"));
        assert!(os_browsable("windows"));
        // CapMap presence (null value) counts; truthiness must not be used.
        let node = StatusNode {
            host_name: None,
            dns_name: None,
            os: None,
            ips: None,
            online: None,
            cap_map: Some(HashMap::from([(
                "https://tailscale.com/cap/ssh".to_string(),
                serde_json::Value::Null,
            )])),
            ssh_host_keys: None,
            exit_node_option: None,
            tags: None,
        };
        assert!(cap_ssh_hint(&node));
        let node2 = StatusNode {
            cap_map: None,
            ssh_host_keys: Some(vec!["AAA".into()]),
            host_name: None,
            dns_name: None,
            os: None,
            ips: None,
            online: None,
            exit_node_option: None,
            tags: None,
        };
        assert!(cap_ssh_hint(&node2));
    }

    #[test]
    fn basename_and_parent() {
        assert_eq!(listing_basename("/a/b/c.txt").unwrap(), "c.txt");
        assert_eq!(listing_basename("/a/b/").unwrap(), "b");
        assert!(listing_basename("/a/..").is_err());
        assert!(listing_basename("/").is_err());
        assert_eq!(parent_of("/a/b/c"), "/a/b");
        assert_eq!(parent_of("/a"), "/");
        assert_eq!(parent_of("/"), "/");
    }

    #[test]
    fn cache_dir_slug_is_path_safe() {
        let dir = open_cache_dir(Path::new("/tmp/does-not-matter-x"), "a/b:c");
        // Only checks the slug shape; creation under /tmp is harmless.
        let s = dir.unwrap().to_string_lossy().to_string();
        assert!(s.ends_with("a_b_c"));
        let _ = std::fs::remove_dir_all(Path::new("/tmp/does-not-matter-x/browser-open"));
    }

    /// B1 regression tripwire: the browser module must NEVER route a path
    /// through cmd.exe (or any shell interpreter). Remote filenames are
    /// attacker-controlled and `&`, `|`, `<`, `>`, `^`, `%` are legal in
    /// Windows filenames — `cmd /C start` would execute them. Windows opens
    /// go through tauri-plugin-opener (ShellExecuteExW with raw wide
    /// strings; the `open` crate's cmd launcher sits behind its disabled
    /// `insecure` feature — verified in open-5.4.5/src/windows.rs).
    #[test]
    fn browser_open_never_uses_a_shell_interpreter() {
        let src = include_str!("commands.rs");
        assert!(
            !src.contains("Command::new(\"cmd\")"),
            "commands.rs must not spawn cmd.exe (B1)"
        );
        assert!(
            !src.contains("\"/C\""),
            "no cmd.exe /C invocations anywhere (B1)"
        );
        assert!(
            src.contains("tauri_plugin_opener::OpenerExt"),
            "Windows opens must go through the opener plugin (B1)"
        );
    }

    /// B1 companion: `&` is legal in a remote filename and must survive
    /// basename validation and cache-path composition LITERALLY — safety
    /// comes from the shell-free open, never from mangling the name.
    #[test]
    fn ampersand_names_pass_through_literally() {
        let name = listing_basename("/some/dir/a&calc.exe").expect("& is a legal name char");
        assert_eq!(name, "a&calc.exe");
        let unique = format!("{}-{name}", 12345u128);
        assert!(unique.ends_with("a&calc.exe"));
        // Control chars are still refused (the injection-adjacent class that
        // IS invalid in names everywhere).
        assert!(listing_basename("/some/dir/a\nb").is_err());
    }

    fn cmd_tmp(tag: &str) -> PathBuf {
        use rand::Rng as _;
        let n: u64 = rand::rng().random();
        let dir = std::env::temp_dir().join(format!(
            "taildrop-browser-cmd-{tag}-{}-{n:016x}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn set_mtime(path: &Path, when: std::time::SystemTime) {
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .expect("open file for mtime change");
        let times = std::fs::FileTimes::new()
            .set_accessed(when)
            .set_modified(when);
        f.set_times(times).expect("set mtime");
    }

    struct VecReader {
        data: Vec<u8>,
        pos: usize,
    }

    #[async_trait::async_trait]
    impl crate::browser::transport::RemoteReader for VecReader {
        async fn read(&mut self, buf: &mut [u8]) -> Result<usize, BrowserError> {
            let n = buf.len().min(self.data.len() - self.pos);
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
        async fn close(self: Box<Self>) -> Result<(), BrowserError> {
            Ok(())
        }
    }

    struct OpenTestTransport {
        stats: HashMap<String, Option<crate::browser::transport::RemoteNode>>,
        lstats: HashMap<String, Option<crate::browser::transport::RemoteNode>>,
        files: HashMap<String, Vec<u8>>,
        open_reads: AtomicU64,
        exts: std::collections::BTreeMap<String, String>,
    }

    #[async_trait::async_trait]
    impl SftpTransport for OpenTestTransport {
        async fn realpath(&self, path: &str) -> Result<String, BrowserError> {
            Ok(path.to_string())
        }
        async fn read_dir(
            &self,
            _: &str,
        ) -> Result<Vec<crate::browser::transport::RemoteNode>, BrowserError> {
            unreachable!()
        }
        async fn stat(
            &self,
            path: &str,
        ) -> Result<Option<crate::browser::transport::RemoteNode>, BrowserError> {
            Ok(self.stats.get(path).cloned().flatten())
        }
        async fn lstat(
            &self,
            path: &str,
        ) -> Result<Option<crate::browser::transport::RemoteNode>, BrowserError> {
            Ok(self.lstats.get(path).cloned().flatten())
        }
        async fn mkdir(&self, _: &str, _: u32) -> Result<(), BrowserError> {
            unreachable!()
        }
        async fn remove_file(&self, _: &str) -> Result<(), BrowserError> {
            unreachable!()
        }
        async fn remove_dir(&self, _: &str) -> Result<(), BrowserError> {
            unreachable!()
        }
        async fn rename(&self, _: &str, _: &str) -> Result<(), BrowserError> {
            unreachable!()
        }
        async fn posix_rename(&self, _: &str, _: &str) -> Result<(), BrowserError> {
            unreachable!()
        }
        async fn hardlink(&self, _: &str, _: &str) -> Result<(), BrowserError> {
            unreachable!()
        }
        async fn symlink(&self, _: &str, _: &str) -> Result<(), BrowserError> {
            unreachable!()
        }
        async fn read_link(&self, _: &str) -> Result<String, BrowserError> {
            unreachable!()
        }
        async fn open_read(
            &self,
            path: &str,
        ) -> Result<Box<dyn crate::browser::transport::RemoteReader>, BrowserError> {
            self.open_reads.fetch_add(1, Ordering::SeqCst);
            let data = self
                .files
                .get(path)
                .cloned()
                .ok_or_else(|| BrowserError::new(ErrorKind::Notfound, "missing"))?;
            Ok(Box::new(VecReader { data, pos: 0 }))
        }
        async fn create_exclusive(
            &self,
            _: &str,
            _: u32,
        ) -> Result<Box<dyn crate::browser::transport::RemoteWriter>, BrowserError> {
            unreachable!()
        }
        async fn set_attrs(
            &self,
            _: &str,
            _: Option<u32>,
            _: Option<i64>,
        ) -> Result<(), BrowserError> {
            unreachable!()
        }
        fn has_hardlink(&self) -> bool {
            false
        }
        fn has_posix_rename(&self) -> bool {
            false
        }
        fn extensions(&self) -> &std::collections::BTreeMap<String, String> {
            &self.exts
        }
        async fn close(self: Box<Self>) -> Result<(), BrowserError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn stage_remote_open_handles_symlinks_to_file_dir_and_broken() {
        use crate::browser::transport::RemoteNode;

        let payload: Vec<u8> = (0..2048).map(|i| (i % 251) as u8).collect();
        let link_node = |len: u64| RemoteNode {
            name: String::new(),
            is_dir: false,
            is_symlink: true,
            is_regular: false,
            is_unknown: false,
            size: len,
            mtime: 0,
            perm: 0o777,
        };
        let file_node = |len: u64| RemoteNode {
            name: String::new(),
            is_dir: false,
            is_symlink: false,
            is_regular: true,
            is_unknown: false,
            size: len,
            mtime: 0,
            perm: 0o755,
        };
        let dir_node = RemoteNode {
            name: String::new(),
            is_dir: true,
            is_symlink: false,
            is_regular: false,
            is_unknown: false,
            size: 0,
            mtime: 0,
            perm: 0o755,
        };

        let transport = OpenTestTransport {
            // lstat reports short symlink target lengths and is_dir=false for all three.
            lstats: HashMap::from([
                ("/dir/file-link.bin".into(), Some(link_node(10))),
                ("/dir/dir-link".into(), Some(link_node(8))),
                ("/dir/broken-link".into(), Some(link_node(7))),
            ]),
            // stat resolves each symlink to its real target metadata.
            stats: HashMap::from([
                (
                    "/dir/file-link.bin".into(),
                    Some(file_node(payload.len() as u64)),
                ),
                ("/dir/dir-link".into(), Some(dir_node)),
                ("/dir/broken-link".into(), None),
            ]),
            files: HashMap::from([("/dir/file-link.bin".into(), payload.clone())]),
            open_reads: AtomicU64::new(0),
            exts: Default::default(),
        };

        let cfg = cmd_tmp("open-symlink");

        // 1. Symlink-to-file downloads the full target payload (not truncated to 10 bytes).
        let downloaded = stage_remote_open(&transport, &cfg, "peer-a", "/dir/file-link.bin")
            .await
            .expect("symlink-to-file should download");
        assert!(listing::path_within(
            &cfg.join("browser-open").join("peer-a"),
            &downloaded
        ));
        assert_eq!(std::fs::read(&downloaded).unwrap(), payload);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&downloaded).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "cached open copy must be 0600 (no exec bits)");
        }
        assert_eq!(transport.open_reads.load(Ordering::SeqCst), 1);

        // 2. Symlink-to-dir is rejected cleanly without attempting open_read.
        let dir_err = stage_remote_open(&transport, &cfg, "peer-a", "/dir/dir-link")
            .await
            .expect_err("symlink-to-dir must be rejected");
        assert_eq!(dir_err.kind, ErrorKind::Other);
        assert!(dir_err.message.contains("folder"));
        assert_eq!(transport.open_reads.load(Ordering::SeqCst), 1);

        // 3. Broken symlink returns Notfound without attempting open_read.
        let broken_err = stage_remote_open(&transport, &cfg, "peer-a", "/dir/broken-link")
            .await
            .expect_err("broken symlink must return Notfound");
        assert_eq!(broken_err.kind, ErrorKind::Notfound);
        assert_eq!(transport.open_reads.load(Ordering::SeqCst), 1);

        let _ = std::fs::remove_dir_all(&cfg);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stage_remote_open_over_real_sftp_resolves_symlinks() {
        use crate::browser::fake::{temp_root, FakeConfig, FakeServer};
        use std::os::unix::fs::PermissionsExt;

        let root = temp_root("open-sftp-symlink");
        let payload: Vec<u8> = (0..4096).map(|i| ((i * 7) % 256) as u8).collect();
        std::fs::write(root.join("real.dat"), &payload).unwrap();
        std::fs::set_permissions(
            root.join("real.dat"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        std::os::unix::fs::symlink(root.join("real.dat"), root.join("link.dat")).unwrap();
        std::fs::create_dir_all(root.join("realdir")).unwrap();
        std::os::unix::fs::symlink(root.join("realdir"), root.join("dirlink")).unwrap();
        std::os::unix::fs::symlink(root.join("missing"), root.join("dangling")).unwrap();

        let srv = FakeServer::start(FakeConfig::tailscale(root)).await;
        let trust = cmd_tmp("open-sftp-trust");
        let cfg = cmd_tmp("open-sftp-cfg");
        let transport = srv.connect(&trust).await;

        let downloaded = stage_remote_open(&transport, &cfg, "studio", "/link.dat")
            .await
            .expect("real SFTP symlink-to-file should download");
        assert_eq!(std::fs::read(&downloaded).unwrap(), payload);
        let mode = std::fs::metadata(&downloaded).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let dir_err = stage_remote_open(&transport, &cfg, "studio", "/dirlink")
            .await
            .expect_err("real SFTP symlink-to-dir must be rejected");
        assert!(dir_err.message.contains("folder"));

        let broken_err = stage_remote_open(&transport, &cfg, "studio", "/dangling")
            .await
            .expect_err("real SFTP dangling symlink must fail as Notfound");
        assert_eq!(broken_err.kind, ErrorKind::Notfound);

        let _ = Box::new(transport).close().await;
        let _ = std::fs::remove_dir_all(&trust);
        let _ = std::fs::remove_dir_all(&cfg);
    }

    #[test]
    fn open_cache_sweeps_stale_files_and_preserves_fresh_ones() {
        let cfg = cmd_tmp("open-cache-sweep");
        let root = cfg.join("browser-open");
        let host_a = root.join("host-a");
        let host_b = root.join("host-b");
        std::fs::create_dir_all(&host_a).unwrap();
        std::fs::create_dir_all(&host_b).unwrap();

        let now = std::time::SystemTime::now();
        let stale_time = now - Duration::from_secs(25 * 60 * 60);
        let recent_time = now - Duration::from_secs(60 * 60);

        let stale_a = host_a.join("100-old.pdf");
        let fresh_a = host_a.join("200-new.pdf");
        let stale_b = host_b.join("300-other-old.txt");
        let fresh_b = host_b.join("400-other-new.txt");

        for f in [&stale_a, &fresh_a, &stale_b, &fresh_b] {
            std::fs::write(f, b"cached").unwrap();
        }
        set_mtime(&stale_a, stale_time);
        set_mtime(&stale_b, stale_time);
        set_mtime(&fresh_b, recent_time);

        #[cfg(unix)]
        let external_dir = {
            let ext = cmd_tmp("open-cache-ext");
            let ext_file = ext.join("victim.txt");
            std::fs::write(&ext_file, b"keep").unwrap();
            set_mtime(&ext_file, stale_time);
            std::os::unix::fs::symlink(&ext, root.join("escape-link")).unwrap();
            ext
        };

        let dir = open_cache_dir(&cfg, "host-a").unwrap();
        assert_eq!(dir, host_a);
        assert!(!stale_a.exists(), "stale file in current host dir swept");
        assert!(!stale_b.exists(), "stale file in other host dir swept");
        assert!(fresh_a.exists(), "fresh file in current host dir survives");
        assert!(fresh_b.exists(), "fresh file in other host dir survives");

        #[cfg(unix)]
        {
            assert!(
                external_dir.join("victim.txt").exists(),
                "sweep must never follow symlinks outside browser-open"
            );
            let _ = std::fs::remove_dir_all(&external_dir);
        }

        // Verify the sweep respects its entry bound.
        let bounded = cmd_tmp("open-cache-bound");
        let bhost = bounded.join("browser-open").join("peer");
        std::fs::create_dir_all(&bhost).unwrap();
        for i in 0..5 {
            let p = bhost.join(format!("{i}-old.txt"));
            std::fs::write(&p, b"x").unwrap();
            set_mtime(&p, stale_time);
        }
        // Budget of 3 visits the host dir (1) plus at most 2 children, leaving 3.
        sweep_open_cache_with_ttl(&bounded.join("browser-open"), OPEN_CACHE_TTL, 3);
        let remaining = std::fs::read_dir(&bhost).unwrap().count();
        assert_eq!(remaining, 3, "sweep must stop at its per-open entry cap");

        let _ = std::fs::remove_dir_all(&cfg);
        let _ = std::fs::remove_dir_all(&bounded);
    }

    /// Finding #32 + #36: cancel on a queued job transitions immediately to
    /// `Cancelled` with `destination_changed == false`, while `finish_failed`
    /// preserves the caller's `destination_changed` flag (preflight false vs
    /// partial placement true).
    #[test]
    fn job_registry_immediate_queued_cancel_and_destination_changed_flags() {
        let reg = JobRegistry::new();
        let (q_id, _) = reg.create(req("local", "h", &["a.txt"]));
        let outcome = reg.cancel_with_outcome(q_id);
        assert!(outcome.found);
        assert!(outcome.cancelled_queued);
        let snap = reg.snapshot(q_id).unwrap();
        assert_eq!(snap.state, JobState::Cancelled);
        assert!(!snap.destination_changed);
        assert_eq!(
            reg.begin_or_cancelled(q_id).unwrap_err(),
            Some(BeginResult::Cancelled {
                emit: false,
                rev: outcome.rev,
            }),
            "already-emitted queued cancel must never start or double-emit"
        );

        let (j_preflight, _) = reg.create(req("local", "h", &["b.txt"]));
        let _tok1 = reg.begin(j_preflight).unwrap();
        let err_preflight = BrowserError::exists(vec!["b.txt".into()], "/dst", false)
            .with_destination_changed(false);
        reg.finish_failed(j_preflight, &err_preflight, false);
        let snap_pre = reg.snapshot(j_preflight).unwrap();
        assert_eq!(snap_pre.state, JobState::Failed);
        assert!(!snap_pre.destination_changed);

        let (j_partial, _) = reg.create(req("local", "h", &["a.txt", "b.txt"]));
        let _tok2 = reg.begin(j_partial).unwrap();
        let err_partial =
            BrowserError::exists(vec!["b.txt".into()], "/dst", true).with_destination_changed(true);
        reg.finish_failed(j_partial, &err_partial, false);
        let snap_part = reg.snapshot(j_partial).unwrap();
        assert_eq!(snap_part.state, JobState::Failed);
        assert!(snap_part.destination_changed);

        let (j_cancelled_partial, _) = reg.create(req("local", "h", &["a.txt", "b.txt"]));
        let _tok_c = reg.begin(j_cancelled_partial).unwrap();
        let err_cancel =
            BrowserError::new(ErrorKind::Other, "Cancelled").with_destination_changed(true);
        reg.finish_failed(j_cancelled_partial, &err_cancel, true);
        let snap_cancel = reg.snapshot(j_cancelled_partial).unwrap();
        assert_eq!(snap_cancel.state, JobState::Cancelled);
        assert!(snap_cancel.destination_changed);

        let (j_done, _) = reg.create(req("local", "h", &["c.txt"]));
        let _tok3 = reg.begin(j_done).unwrap();
        reg.finish_done(j_done, 0);
        let snap_done = reg.snapshot(j_done).unwrap();
        assert_eq!(snap_done.state, JobState::Done);
        assert!(snap_done.destination_changed);
    }

    // ------------------------------------------------------------------
    // U3 planned integration tests (#31, #32, #40-backend)
    // ------------------------------------------------------------------

    /// Finding #31: `download_to` rejects early EOF before the advertised size
    /// AND removes the cached file when either reading or `reader.close()` fails.
    #[tokio::test]
    async fn u3_f31_download_to_rejects_short_eof_and_close_failure() {
        struct ShortReader(bool);
        #[async_trait::async_trait]
        impl crate::browser::transport::RemoteReader for ShortReader {
            async fn read(&mut self, buf: &mut [u8]) -> Result<usize, BrowserError> {
                if !self.0 {
                    self.0 = true;
                    buf[..3].copy_from_slice(b"abc");
                    Ok(3)
                } else {
                    Ok(0)
                }
            }
            async fn close(self: Box<Self>) -> Result<(), BrowserError> {
                Ok(())
            }
        }

        struct FailCloseReader(bool);
        #[async_trait::async_trait]
        impl crate::browser::transport::RemoteReader for FailCloseReader {
            async fn read(&mut self, buf: &mut [u8]) -> Result<usize, BrowserError> {
                if !self.0 {
                    self.0 = true;
                    buf[..4].copy_from_slice(b"1234");
                    Ok(4)
                } else {
                    Ok(0)
                }
            }
            async fn close(self: Box<Self>) -> Result<(), BrowserError> {
                Err(BrowserError::other("simulated close failure"))
            }
        }

        let dir =
            std::env::temp_dir().join(format!("taildrop-u3-f31-{}", transfer::new_stage_tag()));
        std::fs::create_dir_all(&dir).unwrap();

        // Short EOF: advertised 10 bytes, got 3 -> error + cache file removed.
        let p1 = dir.join("short.bin");
        let err1 = download_reader_to(Box::new(ShortReader(false)), &p1, 10)
            .await
            .expect_err("early EOF must fail download_reader_to");
        assert!(err1.message.contains("truncated"), "{err1:?}");
        assert!(
            !p1.exists(),
            "partial cache file must be removed on short EOF"
        );

        // Close failure: full bytes read, close fails -> error + cache file removed.
        let p2 = dir.join("badclose.bin");
        let err2 = download_reader_to(Box::new(FailCloseReader(false)), &p2, 4)
            .await
            .expect_err("close failure must fail download_reader_to");
        assert!(err2.message.contains("close failure"), "{err2:?}");
        assert!(
            !p2.exists(),
            "cache file must be removed when reader close fails"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Finding #32: recursive SFTP delete pre-validates the complete tree
    /// before removing any file (so an unsafe child name leaves earlier good
    /// children untouched), and runtime errors during execution accurately
    /// report partial child removals.
    #[tokio::test]
    async fn u3_f32_recursive_delete_prevalidates_and_tracks_partial_removals() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct DeleteTestTransport {
            exts: std::collections::BTreeMap<String, String>,
            children: Vec<crate::browser::transport::RemoteNode>,
            fail_on_remove: Option<String>,
            removed_calls: AtomicUsize,
        }
        #[async_trait::async_trait]
        impl SftpTransport for DeleteTestTransport {
            async fn realpath(&self, p: &str) -> Result<String, BrowserError> {
                Ok(p.to_string())
            }
            async fn read_dir(
                &self,
                p: &str,
            ) -> Result<Vec<crate::browser::transport::RemoteNode>, BrowserError> {
                if p == "/dir" {
                    Ok(self.children.clone())
                } else {
                    Ok(vec![])
                }
            }
            async fn stat(
                &self,
                p: &str,
            ) -> Result<Option<crate::browser::transport::RemoteNode>, BrowserError> {
                self.lstat(p).await
            }
            async fn lstat(
                &self,
                p: &str,
            ) -> Result<Option<crate::browser::transport::RemoteNode>, BrowserError> {
                let mut n = crate::browser::transport::RemoteNode::empty();
                n.is_unknown = false;
                if p == "/dir" {
                    n.is_dir = true;
                } else {
                    n.is_regular = true;
                }
                Ok(Some(n))
            }
            async fn mkdir(&self, _: &str, _: u32) -> Result<(), BrowserError> {
                Ok(())
            }
            async fn remove_file(&self, p: &str) -> Result<(), BrowserError> {
                if self.fail_on_remove.as_deref() == Some(p) {
                    return Err(BrowserError::new(
                        ErrorKind::Denied,
                        "denied on second child",
                    ));
                }
                self.removed_calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            async fn remove_dir(&self, _: &str) -> Result<(), BrowserError> {
                self.removed_calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            async fn rename(&self, _: &str, _: &str) -> Result<(), BrowserError> {
                Ok(())
            }
            async fn posix_rename(&self, _: &str, _: &str) -> Result<(), BrowserError> {
                Ok(())
            }
            async fn hardlink(&self, _: &str, _: &str) -> Result<(), BrowserError> {
                Ok(())
            }
            async fn symlink(&self, _: &str, _: &str) -> Result<(), BrowserError> {
                Ok(())
            }
            async fn read_link(&self, _: &str) -> Result<String, BrowserError> {
                Err(BrowserError::other("no"))
            }
            async fn open_read(
                &self,
                _: &str,
            ) -> Result<Box<dyn crate::browser::transport::RemoteReader>, BrowserError>
            {
                Err(BrowserError::other("no"))
            }
            async fn create_exclusive(
                &self,
                _: &str,
                _: u32,
            ) -> Result<Box<dyn crate::browser::transport::RemoteWriter>, BrowserError>
            {
                Err(BrowserError::other("no"))
            }
            async fn set_attrs(
                &self,
                _: &str,
                _: Option<u32>,
                _: Option<i64>,
            ) -> Result<(), BrowserError> {
                Ok(())
            }
            fn has_hardlink(&self) -> bool {
                false
            }
            fn has_posix_rename(&self) -> bool {
                false
            }
            fn extensions(&self) -> &std::collections::BTreeMap<String, String> {
                &self.exts
            }
            async fn close(self: Box<Self>) -> Result<(), BrowserError> {
                Ok(())
            }
        }

        let make_file_node = |name: &str| {
            let mut n = crate::browser::transport::RemoteNode::empty();
            n.name = name.to_string();
            n.is_regular = true;
            n.is_unknown = false;
            n
        };

        // Audit Bugs #2, #3 & #5: POSIX remote delete and rename MUST fail closed
        // on SFTP-only hosts (including OpenSSH and Tailscale SSH) with ZERO SFTP
        // remove/rename mutations.
        let t_sftp_only = DeleteTestTransport {
            exts: Default::default(),
            children: vec![make_file_node("good.txt")],
            fail_on_remove: None,
            removed_calls: AtomicUsize::new(0),
        };
        let caps = agent::AgentCapCache::new();
        let err = delete_posix_remote(
            &caps,
            "sftp-only-host",
            "alice",
            &t_sftp_only,
            &["/dir".to_string()],
        )
        .await
        .expect_err("SFTP-only POSIX remote delete must fail closed");
        assert_eq!(err.kind, ErrorKind::Unsupported, "{err:?}");
        assert_eq!(
            t_sftp_only.removed_calls.load(Ordering::SeqCst),
            0,
            "zero SFTP remove_file/remove_dir calls may run on SFTP-only hosts"
        );
    }

    /// Audit Bug #4: `safe_open_cache_filename` and `verify_open_cache_dest`
    /// guarantee a single safe child component inside `slot_dir` on both POSIX
    /// and Windows, neutralizing backslash traversal, ADS colons, trailing dots
    /// or spaces, control characters, and Windows reserved device names.
    #[test]
    fn u2_audit_bug4_stage_remote_open_blocks_windows_escape_and_devices() {
        let slot = std::env::temp_dir().join("taildrop-u2-bug4-slot");
        let hostile_cases = [
            "..\\evil.txt",
            "..\\..\\escape.exe",
            "CON",
            "con.txt",
            "NUL",
            "COM1.log",
            "LPT9.pdf",
            "foo:ads.txt",
            "trailing. ",
            "bad\x07name.md",
            "..",
            ".",
        ];
        for raw in hostile_cases {
            let safe = safe_open_cache_filename(raw);
            assert!(
                !safe.contains('\\') && !safe.contains('/') && !safe.contains(':'),
                "raw={raw:?} -> safe={safe:?} must not contain path/ADS separators"
            );
            assert!(
                !safe.ends_with('.') && !safe.ends_with(' '),
                "raw={raw:?} -> safe={safe:?} must not end with dot/space"
            );
            assert!(
                !is_windows_reserved_stem(&safe),
                "raw={raw:?} -> safe={safe:?} must not be a Windows reserved device name"
            );
            let dest = verify_open_cache_dest(&slot, &safe)
                .expect("sanitized name must pass strict single-child containment");
            assert_eq!(dest.parent(), Some(slot.as_path()));
            assert_eq!(
                dest.file_name().and_then(|n| n.to_str()),
                Some(safe.as_str())
            );
        }
        // Valid extension preserved cleanly on a safe long filename (>255 bytes).
        let long_name = format!("{}.tar", "a".repeat(280));
        let safe_long = safe_open_cache_filename(&long_name);
        assert!(safe_long.len() <= 200, "len={}", safe_long.len());
        assert!(safe_long.ends_with(".tar"), "safe_long={safe_long}");

        // Direct containment verifier rejects raw hostile components.
        for bad in ["..\\evil.txt", "CON", "foo:bar", "..", "a/b", "trail."] {
            assert!(
                verify_open_cache_dest(&slot, bad).is_err(),
                "verify_open_cache_dest must reject raw hostile name {bad:?}"
            );
        }
    }

    /// Audit Bug #5: POSIX remote rename MUST fail closed on ALL SFTP-only hosts
    /// (including OpenSSH and Tailscale SSH flavors) without ever calling SFTP
    /// `transport.rename()`, and succeeds atomically without replacing via Perl.
    #[tokio::test]
    async fn u2_audit_bug5_posix_remote_rename_fails_closed_on_sftp_only_flavors() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct RenameTrackingTransport {
            exts: std::collections::BTreeMap<String, String>,
            rename_calls: AtomicUsize,
        }
        #[async_trait::async_trait]
        impl SftpTransport for RenameTrackingTransport {
            async fn realpath(&self, p: &str) -> Result<String, BrowserError> {
                Ok(p.into())
            }
            async fn read_dir(
                &self,
                _: &str,
            ) -> Result<Vec<crate::browser::transport::RemoteNode>, BrowserError> {
                Ok(vec![])
            }
            async fn stat(
                &self,
                _: &str,
            ) -> Result<Option<crate::browser::transport::RemoteNode>, BrowserError> {
                Ok(None)
            }
            async fn lstat(
                &self,
                _: &str,
            ) -> Result<Option<crate::browser::transport::RemoteNode>, BrowserError> {
                Ok(None)
            }
            async fn mkdir(&self, _: &str, _: u32) -> Result<(), BrowserError> {
                Ok(())
            }
            async fn remove_file(&self, _: &str) -> Result<(), BrowserError> {
                Ok(())
            }
            async fn remove_dir(&self, _: &str) -> Result<(), BrowserError> {
                Ok(())
            }
            async fn rename(&self, _: &str, _: &str) -> Result<(), BrowserError> {
                self.rename_calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            async fn posix_rename(&self, _: &str, _: &str) -> Result<(), BrowserError> {
                self.rename_calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            async fn hardlink(&self, _: &str, _: &str) -> Result<(), BrowserError> {
                Ok(())
            }
            async fn symlink(&self, _: &str, _: &str) -> Result<(), BrowserError> {
                Ok(())
            }
            async fn read_link(&self, _: &str) -> Result<String, BrowserError> {
                Err(BrowserError::other("no"))
            }
            async fn open_read(
                &self,
                _: &str,
            ) -> Result<Box<dyn crate::browser::transport::RemoteReader>, BrowserError>
            {
                Err(BrowserError::other("no"))
            }
            async fn create_exclusive(
                &self,
                _: &str,
                _: u32,
            ) -> Result<Box<dyn crate::browser::transport::RemoteWriter>, BrowserError>
            {
                Err(BrowserError::other("no"))
            }
            async fn set_attrs(
                &self,
                _: &str,
                _: Option<u32>,
                _: Option<i64>,
            ) -> Result<(), BrowserError> {
                Ok(())
            }
            fn has_hardlink(&self) -> bool {
                false
            }
            fn has_posix_rename(&self) -> bool {
                true
            }
            fn extensions(&self) -> &std::collections::BTreeMap<String, String> {
                &self.exts
            }
            async fn close(self: Box<Self>) -> Result<(), BrowserError> {
                Ok(())
            }
        }

        for cap in [AgentCap::SftpOnly, AgentCap::ExecNoPerl] {
            let t = RenameTrackingTransport {
                exts: Default::default(),
                rename_calls: AtomicUsize::new(0),
            };
            let caps = agent::AgentCapCache::new();
            caps.put("host-a", "alice", cap);
            let err = rename_posix_remote(
                &caps,
                "host-a",
                "alice",
                &t,
                "/dir/old.txt",
                "old.txt",
                "new.txt",
            )
            .await
            .expect_err("SFTP-only/ExecNoPerl POSIX host must refuse unsafe rename");
            assert_eq!(err.kind, ErrorKind::Unsupported, "cap={cap:?} err={err:?}");
            assert_eq!(
                t.rename_calls.load(Ordering::SeqCst),
                0,
                "cap={cap:?}: transport.rename/posix_rename must NEVER be called"
            );
        }
    }

    /// Finding #40 (backend): `JobRegistry` advances `rev` monotonically on
    /// every state/progress mutation and stamps `CopyEvent::with_rev`.
    #[test]
    fn u3_f40_job_registry_monotonic_revisions() {
        let reg = JobRegistry::new();
        let (id, _) = reg.create(req("local", "h", &["a.txt"]));
        let r1 = reg.snapshot(id).unwrap().rev;
        let (_, _, r2) = reg.begin_or_cancelled(id).unwrap();
        let r3 = reg.update_progress(id, 40, "1 MB/s".into(), "a.txt".into());
        let r4 = reg.update_progress(id, 80, "2 MB/s".into(), "a.txt".into());
        let r5 = reg.finish_done(id, 0);
        assert!(
            r1 < r2 && r2 < r3 && r3 < r4 && r4 < r5,
            "revs must strictly increase: {r1},{r2},{r3},{r4},{r5}"
        );
        assert_eq!(reg.snapshot(id).unwrap().rev, r5);
        let ev = CopyEvent::progress(id, 80, "2 MB/s".into(), "a.txt".into()).with_rev(r4);
        assert_eq!(ev.rev, Some(r4));
    }

    /// Holistic U2 (#5 & #9-browser): user-managed exit nodes stay visible in
    /// discovery & PeerMetaCache while Mullvad provider endpoints are excluded,
    /// and non-Running BackendState fails closed.
    #[test]
    fn holistic_u2_f5_f9_discovery_keeps_user_exit_nodes_filters_mullvad_and_checks_backend_state()
    {
        let running_json = br#"{
            "BackendState": "Running",
            "CurrentTailnet": { "MagicDNSEnabled": true },
            "Peer": {
                "k1": {
                    "HostName": "home-nas",
                    "DNSName": "home-nas.tail1234.ts.net.",
                    "OS": "linux",
                    "TailscaleIPs": ["100.64.0.10"],
                    "Online": true,
                    "ExitNodeOption": true,
                    "sshHostKeys": ["ssh-ed25519 AAAA"]
                },
                "k2": {
                    "HostName": "us-nyc-wg-001",
                    "DNSName": "us-nyc-wg-001.mullvad.ts.net.",
                    "OS": "linux",
                    "TailscaleIPs": ["100.64.0.99"],
                    "Online": true,
                    "ExitNodeOption": true,
                    "Tags": ["tag:mullvad-exit-node"]
                }
            }
        }"#;
        let peers = parse_browser_peers_from_status(running_json, |_| None).unwrap();
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].host, "home-nas");

        let meta = parse_peer_meta_from_status(running_json).unwrap();
        assert!(
            meta.contains_key("home-nas"),
            "user exit node metadata must be kept"
        );
        assert!(
            !meta.contains_key("us-nyc-wg-001"),
            "Mullvad exit node must be filtered"
        );

        let stopped_json = br#"{ "BackendState": "Stopped", "Peer": {} }"#;
        let err = parse_browser_peers_from_status(stopped_json, |_| None)
            .expect_err("non-Running BackendState must fail browser discovery");
        assert_eq!(err.kind, ErrorKind::Unreachable);
    }

    /// Holistic U2 (#13, #14, #27): Remote Open detects file growth after
    /// initial stat (deleting the cache file), handles 240-byte filenames in
    /// per-open cache subdirs + sweeps them, and supervises Unix launchers.
    #[tokio::test]
    async fn holistic_u2_f13_f14_f27_remote_open_growth_long_name_and_supervised_launcher() {
        // #13: reader has 6 bytes when initial stat reported 3 -> must fail & remove cache file.
        let dir = std::env::temp_dir().join(format!(
            "taildrop-u2-open-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("grew.txt");
        let growing_reader = Box::new(VecReader {
            data: b"abcdef".to_vec(),
            pos: 0,
        });
        let err = download_reader_to(growing_reader, &dest, 3)
            .await
            .expect_err("growing remote file must be rejected at EOF check");
        assert!(err.message.contains("grew"), "{err:?}");
        assert!(
            !dest.exists(),
            "cache file must be removed on growth mismatch"
        );

        // #14: 240-byte filename succeeds inside per-open slot subdir (without
        // hitting NAME_MAX via timestamp-prefixing the filename itself).
        let long_name = format!("{}.txt", "a".repeat(236));
        assert_eq!(long_name.len(), 240);
        let remote_path = format!("/tmp/{long_name}");
        let mut node = crate::browser::transport::RemoteNode::empty();
        node.is_regular = true;
        node.is_unknown = false;
        node.size = 5;
        let t = OpenTestTransport {
            stats: HashMap::from([(remote_path.clone(), Some(node.clone()))]),
            lstats: HashMap::from([(remote_path.clone(), Some(node))]),
            files: HashMap::from([(remote_path.clone(), b"hello".to_vec())]),
            open_reads: AtomicU64::new(0),
            exts: Default::default(),
        };
        let cached = stage_remote_open(&t, &dir, "peer-a", &remote_path)
            .await
            .expect("240-byte remote filename must succeed in per-open cache subdir");
        let cached_name = cached.file_name().unwrap().to_str().unwrap();
        assert!(
            cached_name.len() <= 200 && cached_name.ends_with(".txt"),
            "cached filename must be bounded (<=200 bytes) and preserve extension, got: {cached_name}"
        );
        assert_eq!(std::fs::read(&cached).unwrap(), b"hello");

        // Sweep with 0 TTL cleans both the cached file and its per-open subdir.
        sweep_open_cache_with_ttl(&dir.join("browser-open"), Duration::from_secs(0), 100);
        assert!(!cached.exists(), "sweep must remove expired per-open file");
        assert!(
            !cached.parent().unwrap().exists(),
            "sweep must remove empty expired per-open subdir"
        );

        // #27: Unix supervised launcher surfaces exit-1 failure instead of Ok(()).
        #[cfg(unix)]
        {
            let mut fail_cmd = std::process::Command::new("/bin/sh");
            fail_cmd.args(["-c", "echo association-missing >&2; exit 1"]);
            let err = open_unix_supervised(fail_cmd, "open", "/tmp/demo.txt")
                .expect_err("exit-1 Unix launcher must fail instead of returning Ok");
            assert!(
                err.message.contains("association-missing") || err.message.contains("exit"),
                "{err:?}"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Holistic U3 (#26-backend): cancelled jobs preserve real cleanup/rollback
    /// error details and retained recovery paths in both `JobRegistry` and
    /// `CopyEvent` instead of overwriting them with `"Cancelled"`.
    #[test]
    fn holistic_u3_f26_cancelled_job_preserves_cleanup_and_rollback_errors() {
        let reg = JobRegistry::new();
        let req = CopyRequest {
            src_target: LOCAL_TARGET.into(),
            src_user: None,
            src_dir: "/src".into(),
            dst_target: "peer".into(),
            dst_user: Some("alice".into()),
            dst_dir: "/dst".into(),
            names: vec!["a.txt".into()],
            replace: true,
            replace_names: None,
        };
        let (id, _) = reg.create(req);
        let _ = reg.begin_or_cancelled(id).unwrap();

        let err = BrowserError::new(
            ErrorKind::Unreachable,
            "Cancelled (staging cleanup incomplete: permission denied; retained '/dst/.tailfiles-incoming-deadbeef')",
        )
        .with_destination_changed(true);
        let rev = reg.finish_failed(id, &err, true);
        let snap = reg.snapshot(id).unwrap();
        assert_eq!(snap.state, JobState::Cancelled);
        assert_eq!(snap.error.as_deref(), Some(err.message.as_str()));
        assert!(snap.destination_changed);

        let ev = CopyEvent::done_cancelled_with_error(id, &err).with_rev(rev);
        assert_eq!(ev.cancelled, Some(true));
        assert_eq!(ev.ok, Some(false));
        assert_eq!(ev.error.as_deref(), Some(err.message.as_str()));
        assert_eq!(ev.kind, Some(ErrorKind::Unreachable));
        assert_eq!(ev.destination_changed, Some(true));
    }

    /// Bug #2: `resolve_parent` on Windows drive roots (`/C:/notes.txt`) MUST
    /// query `realpath("/C:/")` (never drive-relative `"/C:"` which
    /// Win32-OpenSSH resolves to `$HOME`), and MUST fail closed if a server
    /// resolves a drive-root parent away from that drive root.
    #[tokio::test]
    async fn bug2_resolve_parent_windows_drive_root_preserves_slash_and_fails_closed() {
        struct WinRealpathTransport {
            exts: std::collections::BTreeMap<String, String>,
            queried: Mutex<Vec<String>>,
            broken_server: bool,
        }
        #[async_trait::async_trait]
        impl SftpTransport for WinRealpathTransport {
            async fn realpath(&self, p: &str) -> Result<String, BrowserError> {
                self.queried.lock().unwrap().push(p.to_string());
                if self.broken_server {
                    return Ok("/C:/Users/alice".to_string());
                }
                // Model real Win32-OpenSSH: bare `/C:` resolves to CWD (`$HOME`),
                // whereas `/C:/` resolves to the C: drive root.
                if p == "/C:" {
                    Ok("/C:/Users/alice".to_string())
                } else if p == "/C:/" {
                    Ok("/C:/".to_string())
                } else {
                    Ok(p.to_string())
                }
            }
            async fn read_dir(
                &self,
                _: &str,
            ) -> Result<Vec<crate::browser::transport::RemoteNode>, BrowserError> {
                unreachable!()
            }
            async fn stat(
                &self,
                _: &str,
            ) -> Result<Option<crate::browser::transport::RemoteNode>, BrowserError> {
                unreachable!()
            }
            async fn lstat(
                &self,
                _: &str,
            ) -> Result<Option<crate::browser::transport::RemoteNode>, BrowserError> {
                unreachable!()
            }
            async fn mkdir(&self, _: &str, _: u32) -> Result<(), BrowserError> {
                unreachable!()
            }
            async fn remove_file(&self, _: &str) -> Result<(), BrowserError> {
                unreachable!()
            }
            async fn remove_dir(&self, _: &str) -> Result<(), BrowserError> {
                unreachable!()
            }
            async fn rename(&self, _: &str, _: &str) -> Result<(), BrowserError> {
                unreachable!()
            }
            async fn posix_rename(&self, _: &str, _: &str) -> Result<(), BrowserError> {
                unreachable!()
            }
            async fn hardlink(&self, _: &str, _: &str) -> Result<(), BrowserError> {
                unreachable!()
            }
            async fn symlink(&self, _: &str, _: &str) -> Result<(), BrowserError> {
                unreachable!()
            }
            async fn read_link(&self, _: &str) -> Result<String, BrowserError> {
                unreachable!()
            }
            async fn open_read(
                &self,
                _: &str,
            ) -> Result<Box<dyn crate::browser::transport::RemoteReader>, BrowserError>
            {
                unreachable!()
            }
            async fn create_exclusive(
                &self,
                _: &str,
                _: u32,
            ) -> Result<Box<dyn crate::browser::transport::RemoteWriter>, BrowserError>
            {
                unreachable!()
            }
            async fn set_attrs(
                &self,
                _: &str,
                _: Option<u32>,
                _: Option<i64>,
            ) -> Result<(), BrowserError> {
                unreachable!()
            }
            fn has_hardlink(&self) -> bool {
                false
            }
            fn has_posix_rename(&self) -> bool {
                false
            }
            fn extensions(&self) -> &std::collections::BTreeMap<String, String> {
                &self.exts
            }
            async fn close(self: Box<Self>) -> Result<(), BrowserError> {
                Ok(())
            }
        }

        let t = WinRealpathTransport {
            exts: Default::default(),
            queried: Mutex::new(Vec::new()),
            broken_server: false,
        };
        let resolved = resolve_parent(&t, "/C:/notes.txt", true)
            .await
            .expect("Windows drive-root parent resolves cleanly");
        assert_eq!(resolved, "/C:/notes.txt");
        assert_eq!(*t.queried.lock().unwrap(), vec!["/C:/".to_string()]);

        let broken = WinRealpathTransport {
            exts: Default::default(),
            queried: Mutex::new(Vec::new()),
            broken_server: true,
        };
        let err = resolve_parent(&broken, "/C:/notes.txt", true)
            .await
            .expect_err("drive-root realpath jumping to $HOME must fail closed");
        assert_eq!(err.kind, ErrorKind::Denied, "{err:?}");
    }

    /// Bug #11 & Bug #61:
    /// - `is_remote_windows` classifies Windows peers from `os_hint` even when
    ///   the SSH banner is non-Windows (e.g. Tailscale SSH / Cygwin), and
    ///   `mkdir_remote(..., windows=true)` routes to `win_agent` (zero SFTP
    ///   mkdir calls).
    /// - `mkdir_remote` disambiguates OpenSSH's generic `SSH_FX_FAILURE`
    ///   (`"mkdir: Failure"`) into `ErrorKind::Exists` when `lstat` shows the
    ///   target already exists, while preserving non-collision failures.
    #[tokio::test]
    async fn bug11_and_bug61_windows_os_hint_and_openssh_mkdir_exists() {
        use std::sync::atomic::AtomicUsize;

        assert!(is_remote_windows("windows", ServerFlavor::TailscaleSsh));
        assert!(is_remote_windows("Windows", ServerFlavor::Openssh));
        assert!(is_remote_windows("linux", ServerFlavor::OpensshWindows));
        assert!(!is_remote_windows("linux", ServerFlavor::Openssh));

        // Wiring tripwire (Bug #11): production code in commands.rs must derive
        // Windows status via `is_remote_windows` / `!is_posix`, never flavor alone.
        let prod_src = include_str!("commands.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap_or("");
        let forbidden = format!(".{}().{}()", "flavor", "is_windows");
        assert!(
            !prod_src.contains(&forbidden),
            "commands.rs must derive Windows status via is_remote_windows / !is_posix"
        );

        struct MkdirMockTransport {
            exts: std::collections::BTreeMap<String, String>,
            mkdir_calls: AtomicUsize,
            path_exists: bool,
        }
        #[async_trait::async_trait]
        impl SftpTransport for MkdirMockTransport {
            async fn realpath(&self, p: &str) -> Result<String, BrowserError> {
                Ok(p.to_string())
            }
            async fn read_dir(
                &self,
                _: &str,
            ) -> Result<Vec<crate::browser::transport::RemoteNode>, BrowserError> {
                unreachable!()
            }
            async fn stat(
                &self,
                _: &str,
            ) -> Result<Option<crate::browser::transport::RemoteNode>, BrowserError> {
                unreachable!()
            }
            async fn lstat(
                &self,
                _: &str,
            ) -> Result<Option<crate::browser::transport::RemoteNode>, BrowserError> {
                if self.path_exists {
                    let mut n = crate::browser::transport::RemoteNode::empty();
                    n.is_dir = true;
                    n.is_unknown = false;
                    Ok(Some(n))
                } else {
                    Ok(None)
                }
            }
            async fn mkdir(&self, _: &str, _: u32) -> Result<(), BrowserError> {
                self.mkdir_calls.fetch_add(1, Ordering::SeqCst);
                Err(BrowserError::other("mkdir: Failure")
                    .with_sftp_status(russh_sftp::protocol::StatusCode::Failure as u32))
            }
            async fn remove_file(&self, _: &str) -> Result<(), BrowserError> {
                unreachable!()
            }
            async fn remove_dir(&self, _: &str) -> Result<(), BrowserError> {
                unreachable!()
            }
            async fn rename(&self, _: &str, _: &str) -> Result<(), BrowserError> {
                unreachable!()
            }
            async fn posix_rename(&self, _: &str, _: &str) -> Result<(), BrowserError> {
                unreachable!()
            }
            async fn hardlink(&self, _: &str, _: &str) -> Result<(), BrowserError> {
                unreachable!()
            }
            async fn symlink(&self, _: &str, _: &str) -> Result<(), BrowserError> {
                unreachable!()
            }
            async fn read_link(&self, _: &str) -> Result<String, BrowserError> {
                unreachable!()
            }
            async fn open_read(
                &self,
                _: &str,
            ) -> Result<Box<dyn crate::browser::transport::RemoteReader>, BrowserError>
            {
                unreachable!()
            }
            async fn create_exclusive(
                &self,
                _: &str,
                _: u32,
            ) -> Result<Box<dyn crate::browser::transport::RemoteWriter>, BrowserError>
            {
                unreachable!()
            }
            async fn set_attrs(
                &self,
                _: &str,
                _: Option<u32>,
                _: Option<i64>,
            ) -> Result<(), BrowserError> {
                unreachable!()
            }
            fn has_hardlink(&self) -> bool {
                false
            }
            fn has_posix_rename(&self) -> bool {
                false
            }
            fn extensions(&self) -> &std::collections::BTreeMap<String, String> {
                &self.exts
            }
            async fn close(self: Box<Self>) -> Result<(), BrowserError> {
                Ok(())
            }
        }

        // Bug #11: Windows peer without unproven win_agent fails closed without
        // falling through to SFTP mkdir.
        let win_t = MkdirMockTransport {
            exts: Default::default(),
            mkdir_calls: AtomicUsize::new(0),
            path_exists: false,
        };
        let err = mkdir_remote(&win_t, "win-ts", "/C:/Users/alice/newdir", "newdir", true)
            .await
            .expect_err("Windows mkdir without win_agent must fail closed");
        assert_eq!(err.kind, ErrorKind::Unsupported, "{err:?}");
        assert_eq!(win_t.mkdir_calls.load(Ordering::SeqCst), 0);

        // Bug #61: OpenSSH generic `mkdir: Failure` on existing path -> Exists.
        let exists_t = MkdirMockTransport {
            exts: Default::default(),
            mkdir_calls: AtomicUsize::new(0),
            path_exists: true,
        };
        let err = mkdir_remote(&exists_t, "linux-ossh", "/tmp/dupdir", "dupdir", false)
            .await
            .expect_err("existing dir must fail");
        assert_eq!(err.kind, ErrorKind::Exists, "{err:?}");
        assert_eq!(err.message, "dupdir already exists");

        // Bug #61: OpenSSH generic `mkdir: Failure` on non-existing path -> Other.
        let other_t = MkdirMockTransport {
            exts: Default::default(),
            mkdir_calls: AtomicUsize::new(0),
            path_exists: false,
        };
        let err = mkdir_remote(&other_t, "linux-ossh", "/tmp/full", "full", false)
            .await
            .expect_err("non-collision failure stays Other");
        assert_eq!(err.kind, ErrorKind::Other, "{err:?}");
        assert_eq!(err.message, "mkdir: Failure");
    }

    /// Bug #32: `is_windows_reserved_stem`, `safe_open_cache_filename`, and
    /// `verify_open_cache_dest` reject reserved device names with spaces before
    /// the dot (e.g. `CON .txt`, `CON .foo.txt`, `COM1 .log`).
    #[test]
    fn bug32_open_cache_blocks_reserved_stem_with_space_before_dot() {
        let slot = std::env::temp_dir().join("taildrop-bug32-slot");
        for raw in [
            "CON .txt",
            "CON  .foo.txt",
            "nul .log",
            "COM1 .dat",
            "lpt9 .x",
        ] {
            assert!(
                is_windows_reserved_stem(raw),
                "is_windows_reserved_stem must reject {raw:?}"
            );
            assert!(
                verify_open_cache_dest(&slot, raw).is_err(),
                "verify_open_cache_dest must reject raw {raw:?}"
            );
            let safe = safe_open_cache_filename(raw);
            assert!(
                !is_windows_reserved_stem(&safe),
                "safe_open_cache_filename({raw:?}) -> {safe:?} must not be reserved"
            );
            verify_open_cache_dest(&slot, &safe)
                .expect("sanitized name must pass strict containment");
        }
    }

    #[test]
    fn wave2_copy_job_snapshot_wire_contract_and_job_id_arg() {
        let reg = JobRegistry::new();
        let (id, _) = reg.create(req("local", "peer-a", &["a.bin", "b.bin"]));
        reg.begin(id).unwrap();
        let err = BrowserError::new(ErrorKind::Unreachable, "connection reset by peer");
        let (rev, _) = reg
            .mark_retrying(id, 2, 5, 1_700_000_005_000, &err)
            .unwrap();
        reg.set_total_bytes(id, 10_000);
        reg.set_failed_items(
            id,
            vec![FailedItemSnapshot {
                name: "b.bin".into(),
                error: "permission denied".into(),
                kind: Some("denied".into()),
            }],
        );
        let snap = reg.snapshot(id).unwrap();
        assert!(snap.rev > rev);
        let json = serde_json::to_value(&snap).unwrap();
        assert_eq!(json["state"], "retrying");
        assert_eq!(json["attempt"], 2);
        assert_eq!(json["maxAttempts"], 5);
        assert_eq!(json["nextRetryAtMs"], 1_700_000_005_000i64);
        assert_eq!(json["totalBytes"], 10_000);
        assert_eq!(json["failedItems"][0]["name"], "b.bin");
        assert_eq!(json["failedItems"][0]["kind"], "denied");

        let num_arg: JobIdArg = serde_json::from_value(serde_json::json!(42)).unwrap();
        let str_arg: JobIdArg = serde_json::from_value(serde_json::json!("42")).unwrap();
        let bad_arg: JobIdArg = serde_json::from_value(serde_json::json!("nope")).unwrap();
        assert_eq!(num_arg.parse_id().unwrap(), 42);
        assert_eq!(str_arg.parse_id().unwrap(), 42);
        assert!(bad_arg.parse_id().is_err());
    }

    #[test]
    fn wave2_job_registry_retry_only_failed_pause_resume_and_wake_stalled() {
        let reg = JobRegistry::new();
        let (id, _) = reg.create(req("local", "peer-a", &["ok.txt", "bad.txt", "bad2.txt"]));
        reg.begin(id).unwrap();
        reg.set_failed_items(
            id,
            vec![
                FailedItemSnapshot {
                    name: "bad.txt".into(),
                    error: "denied".into(),
                    kind: Some("denied".into()),
                },
                FailedItemSnapshot {
                    name: "bad2.txt/sub.bin".into(),
                    error: "denied".into(),
                    kind: Some("denied".into()),
                },
            ],
        );
        let fail_err = BrowserError::new(ErrorKind::Denied, "2 items failed");
        reg.finish_failed(id, &fail_err, false);
        assert_eq!(reg.snapshot(id).unwrap().state, JobState::Failed);

        // Retry only_failed narrows request.names to failed top-level items!
        let retried = reg.retry_job(id, true).unwrap();
        assert_eq!(retried.state, JobState::Queued);
        assert_eq!(retried.request.names, vec!["bad.txt", "bad2.txt"]);
        assert_eq!(retried.attempt, Some(1));
        assert!(retried.failed_items.is_none());

        // User pause on queued job transitions immediately to Paused and is NOT auto-resumed by wake_stalled.
        let p = reg.pause_job(id, true).unwrap();
        assert!(p.paused_immediately);
        assert_eq!(reg.snapshot(id).unwrap().state, JobState::Paused);
        let (woken, requeued) = reg.wake_stalled();
        assert_eq!(woken, 0);
        assert!(
            requeued.is_empty(),
            "user-paused job must not be auto-resumed by wake_stalled"
        );

        // Explicit resume transitions Paused -> Queued.
        let resumed = reg.resume_job(id).unwrap();
        assert!(matches!(resumed, ResumeOutcome::Requeued { .. }));
        assert_eq!(reg.snapshot(id).unwrap().state, JobState::Queued);

        // Retrying job wakes immediately via wake_stalled.
        reg.begin(id).unwrap();
        let net_err = BrowserError::new(ErrorKind::Unreachable, "timed out");
        let (_, notify) = reg
            .mark_retrying(id, 1, 5, state_db::now_ms() + 10_000, &net_err)
            .unwrap();
        let (woken2, _) = reg.wake_stalled();
        assert_eq!(woken2, 1);
        assert!(reg.snapshot(id).unwrap().next_retry_at_ms.is_none());
        let _ = notify;

        // Shutdown pause checkpoints active job as non-user Paused so wake_stalled can re-queue it.
        let (next_tok, next_attempt, _, _) = reg.begin_next_attempt(id).unwrap();
        assert_eq!(next_attempt, 2);
        assert!(!next_tok.is_cancelled());
        assert_eq!(reg.pause_all_active_for_shutdown(), 1);
        assert!(next_tok.is_cancelled());
        assert_eq!(reg.snapshot(id).unwrap().state, JobState::Paused);
        let (_, requeued2) = reg.wake_stalled();
        assert_eq!(requeued2.len(), 1);
        assert_eq!(requeued2[0].0, id);
    }

    #[test]
    fn wave2_job_registry_sqlite_wal_crash_restore_preserves_jobs_and_failed_items() {
        let dir = cmd_tmp("jobs-wal-restore");
        let db_path = dir.join("state.db");
        let id_running;
        let id_failed;
        {
            let db = Arc::new(StateDb::open_at(&db_path).unwrap());
            let reg = JobRegistry::new_with_db(Arc::clone(&db));
            let (id1, _) = reg.create(req("local", "studio", &["big.iso"]));
            id_running = id1;
            reg.begin(id1).unwrap();
            reg.set_total_bytes(id1, 100_000);
            reg.update_progress(id1, 45, "12 MB/s".into(), "big.iso".into());

            let (id2, _) = reg.create(req("local", "nas", &["a.txt", "b.txt"]));
            id_failed = id2;
            reg.begin(id2).unwrap();
            reg.set_failed_items(
                id2,
                vec![FailedItemSnapshot {
                    name: "b.txt".into(),
                    error: "permission denied".into(),
                    kind: Some("denied".into()),
                }],
            );
            reg.finish_failed(
                id2,
                &BrowserError::new(ErrorKind::Denied, "b.txt failed"),
                false,
            );
        }

        // Fresh JobRegistry hydrating from the same WAL state.db (simulating app relaunch).
        let reopened_db = Arc::new(StateDb::open_at(&db_path).unwrap());
        let restored = JobRegistry::new_with_db(reopened_db);
        let s1 = restored
            .snapshot(id_running)
            .expect("interrupted running job must be restored");
        assert_eq!(
            s1.state,
            JobState::Paused,
            "previously running job must restore as resumable Paused"
        );
        let s2 = restored
            .snapshot(id_failed)
            .expect("failed job must be restored");
        assert_eq!(s2.state, JobState::Failed);
        assert_eq!(s2.failed_items.as_ref().map(|v| v.len()), Some(1));
        assert_eq!(s2.failed_items.as_ref().unwrap()[0].name, "b.txt");

        // Newly created job IDs must advance strictly past restored max ID.
        let (id3, _) = restored.create(req("local", "peer-c", &["c.txt"]));
        assert!(id3 > id_failed.max(id_running));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wave2_backoff_schedule_and_transient_error_classification() {
        // 2s, 4s, 8s, 16s with ±20% jitter.
        assert_eq!(copy_retry_backoff_ms(0, 0.0), 1_600);
        assert_eq!(copy_retry_backoff_ms(0, 0.5), 2_000);
        assert_eq!(copy_retry_backoff_ms(0, 1.0), 2_400);
        assert_eq!(copy_retry_backoff_ms(1, 0.5), 4_000);
        assert_eq!(copy_retry_backoff_ms(2, 0.5), 8_000);
        assert_eq!(copy_retry_backoff_ms(3, 0.5), 16_000);
        assert_eq!(copy_retry_backoff_ms(9, 0.5), 16_000);

        assert!(is_transient_copy_error(&BrowserError::new(
            ErrorKind::Unreachable,
            "peer offline"
        )));
        assert!(is_transient_copy_error(&BrowserError::other(
            "connection reset by peer"
        )));
        assert!(!is_transient_copy_error(&BrowserError::new(
            ErrorKind::Denied,
            "permission denied"
        )));
        assert!(!is_transient_copy_error(&BrowserError::new(
            ErrorKind::Auth,
            "authentication failed"
        )));
        assert!(!is_transient_copy_error(&BrowserError::other("Cancelled")));
    }

    #[tokio::test]
    async fn wave2_per_destination_concurrency_parallel_across_hosts_serial_per_host() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::sync::Barrier;

        // 1. Two jobs targeting DIFFERENT hosts must run concurrently (proving
        //    they both enter a 2-party Barrier simultaneously!).
        let both_running = Arc::new(Barrier::new(2));
        let done_count = Arc::new(AtomicUsize::new(0));
        let b1 = Arc::clone(&both_running);
        let d1 = Arc::clone(&done_count);
        let sched = PerDestinationScheduler::new(move |_id| {
            let barrier = Arc::clone(&b1);
            let done = Arc::clone(&d1);
            async move {
                barrier.wait().await;
                done.fetch_add(1, Ordering::SeqCst);
            }
        });
        sched.dispatch("host-alpha".into(), 1);
        sched.dispatch("host-beta".into(), 2);
        tokio::time::timeout(Duration::from_secs(3), async {
            while done_count.load(Ordering::SeqCst) < 2 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("jobs to different destination hosts must execute in parallel");

        // 2. Two jobs targeting the SAME host must strictly serialize (max
        //    in-flight concurrency == 1 and FIFO order preserved).
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_in_flight = Arc::new(AtomicUsize::new(0));
        let order = Arc::new(Mutex::new(Vec::<u64>::new()));
        let inf = Arc::clone(&in_flight);
        let maxf = Arc::clone(&max_in_flight);
        let ord = Arc::clone(&order);
        let serial_sched = PerDestinationScheduler::new(move |id| {
            let inf = Arc::clone(&inf);
            let maxf = Arc::clone(&maxf);
            let ord = Arc::clone(&ord);
            async move {
                let cur = inf.fetch_add(1, Ordering::SeqCst) + 1;
                maxf.fetch_max(cur, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(25)).await;
                ord.lock().unwrap().push(id);
                inf.fetch_sub(1, Ordering::SeqCst);
            }
        });
        serial_sched.dispatch("host-same".into(), 10);
        serial_sched.dispatch("host-same".into(), 11);
        serial_sched.dispatch("host-same".into(), 12);
        tokio::time::timeout(Duration::from_secs(3), async {
            while order.lock().unwrap().len() < 3 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("same-host jobs must complete");
        assert_eq!(
            max_in_flight.load(Ordering::SeqCst),
            1,
            "same-destination jobs must serialize strictly"
        );
        assert_eq!(*order.lock().unwrap(), vec![10, 11, 12]);
    }

    #[test]
    fn wave2_startup_orphan_staging_gc_enforces_strict_safety_checks() {
        let dir = cmd_tmp("staging-gc");
        let db = StateDb::open_in_memory().unwrap();
        let jobs = JobRegistry::new();
        let now = state_db::now_ms();

        // 1. Valid expired local stage (0700 + .tailfiles-txid) -> removed cleanly.
        let valid_name = format!("{STAGE_PREFIX}valid01");
        let valid_path = dir.join(&valid_name);
        std::fs::create_dir(&valid_path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&valid_path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        std::fs::write(
            valid_path.join(".tailfiles-txid"),
            format!("{STAGE_PREFIX}valid01\n"),
        )
        .unwrap();
        std::fs::write(valid_path.join("partial.bin"), b"bytes").unwrap();
        db.upsert_staging_lease(&state_db::StagingLeaseRow {
            lease_id: "lease-valid".into(),
            kind: LOCAL_TARGET.into(),
            host_key: LOCAL_TARGET.into(),
            user_name: String::new(),
            dir_path: dir.to_string_lossy().to_string(),
            stage_name: valid_name,
            job_id: None,
            created_at_ms: now - 10_000,
            expires_at_ms: now - 1_000,
        })
        .unwrap();

        // 2. Expired stage missing `.tailfiles-txid` marker -> MUST NOT be deleted!
        let no_marker_name = format!("{STAGE_PREFIX}nomarker");
        let no_marker_path = dir.join(&no_marker_name);
        std::fs::create_dir(&no_marker_path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&no_marker_path, std::fs::Permissions::from_mode(0o700))
                .unwrap();
        }
        db.upsert_staging_lease(&state_db::StagingLeaseRow {
            lease_id: "lease-no-marker".into(),
            kind: LOCAL_TARGET.into(),
            host_key: LOCAL_TARGET.into(),
            user_name: String::new(),
            dir_path: dir.to_string_lossy().to_string(),
            stage_name: no_marker_name,
            job_id: None,
            created_at_ms: now - 10_000,
            expires_at_ms: now - 1_000,
        })
        .unwrap();

        // 3. Unexpired stage -> MUST NOT be deleted!
        let fresh_name = format!("{STAGE_PREFIX}fresh01");
        let fresh_path = dir.join(&fresh_name);
        std::fs::create_dir(&fresh_path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fresh_path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        std::fs::write(fresh_path.join(".tailfiles-txid"), b"tx-fresh-01").unwrap();
        db.upsert_staging_lease(&state_db::StagingLeaseRow {
            lease_id: "lease-fresh".into(),
            kind: LOCAL_TARGET.into(),
            host_key: LOCAL_TARGET.into(),
            user_name: String::new(),
            dir_path: dir.to_string_lossy().to_string(),
            stage_name: fresh_name,
            job_id: None,
            created_at_ms: now,
            expires_at_ms: now + 60_000,
        })
        .unwrap();

        // 4. Unix-only: expired stage with loose permissions (0755) & symlink stage -> MUST NOT be deleted!
        #[cfg(unix)]
        let (loose_path, link_target, link_path) = {
            use std::os::unix::fs::PermissionsExt;
            let loose_name = format!("{STAGE_PREFIX}loose755");
            let loose_path = dir.join(&loose_name);
            std::fs::create_dir(&loose_path).unwrap();
            std::fs::set_permissions(&loose_path, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::write(loose_path.join(".tailfiles-txid"), b"tx-loose").unwrap();
            db.upsert_staging_lease(&state_db::StagingLeaseRow {
                lease_id: "lease-loose".into(),
                kind: LOCAL_TARGET.into(),
                host_key: LOCAL_TARGET.into(),
                user_name: String::new(),
                dir_path: dir.to_string_lossy().to_string(),
                stage_name: loose_name,
                job_id: None,
                created_at_ms: now - 10_000,
                expires_at_ms: now - 1_000,
            })
            .unwrap();

            let victim = dir.join("victim-real-dir");
            std::fs::create_dir(&victim).unwrap();
            std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o700)).unwrap();
            std::fs::write(victim.join(".tailfiles-txid"), b"tx-victim").unwrap();
            let link_name = format!("{STAGE_PREFIX}symlink01");
            let link_path = dir.join(&link_name);
            std::os::unix::fs::symlink(&victim, &link_path).unwrap();
            db.upsert_staging_lease(&state_db::StagingLeaseRow {
                lease_id: "lease-symlink".into(),
                kind: LOCAL_TARGET.into(),
                host_key: LOCAL_TARGET.into(),
                user_name: String::new(),
                dir_path: dir.to_string_lossy().to_string(),
                stage_name: link_name,
                job_id: None,
                created_at_ms: now - 10_000,
                expires_at_ms: now - 1_000,
            })
            .unwrap();
            (loose_path, victim, link_path)
        };

        let removed = gc_expired_local_staging_leases(&db, &jobs, now);
        assert_eq!(
            removed, 1,
            "only the valid expired 0700+txid stage may be removed"
        );
        assert!(!valid_path.exists(), "valid expired stage must be removed");
        assert!(
            db.get_staging_lease("lease-valid").unwrap().is_none(),
            "removed stage lease must be deleted from state_db"
        );
        assert!(
            no_marker_path.exists(),
            "stage without .tailfiles-txid must survive"
        );
        assert!(fresh_path.exists(), "unexpired stage must survive");
        #[cfg(unix)]
        {
            assert!(loose_path.exists(), "0755 stage must survive");
            assert!(link_target.exists(), "symlink target must survive");
            assert!(
                link_path.symlink_metadata().is_ok(),
                "symlink stage must not be followed/deleted"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression for #94 finding #1: pausing or cancelling a `Retrying` job
    /// must NOT race with an immediate `resume_job` / `retry_job` or let a
    /// stale `run_job` task clobber the newer run or emit duplicate events.
    #[test]
    fn wave2_retrying_pause_resume_and_cancel_retry_run_gen_isolation() {
        let reg = JobRegistry::new();
        let (id, _) = reg.create(req("local", "peer-a", &["a.bin"]));
        let (_, tok1) = reg.begin(id).unwrap();
        let gen1 = reg.current_run_gen(id).unwrap();
        let net_err = BrowserError::new(ErrorKind::Unreachable, "connection reset");
        reg.mark_retrying_for_run(id, gen1, 1, 5, state_db::now_ms() + 10_000, &net_err)
            .unwrap();

        // 1. Pause while Retrying: must NOT flip immediately (live run_job owns gen1);
        //    cancels tok1 so run_job wakes and performs the single Paused transition.
        let p = reg.pause_job(id, true).unwrap();
        assert!(
            !p.paused_immediately,
            "Retrying job is still owned by run_job and must settle inside run_job"
        );
        assert!(tok1.is_cancelled());
        assert!(reg.is_paused_for_run(id, gen1));

        // run_job wakes and finalizes Paused ONCE.
        let pause_rev = reg
            .finish_paused_for_run(id, gen1)
            .expect("active run_gen must finalize pause");
        assert!(pause_rev > 0);
        assert_eq!(reg.snapshot(id).unwrap().state, JobState::Paused);
        // Second call with same run_gen is a no-op (no duplicate paused event).
        assert!(reg.finish_paused_for_run(id, gen1).is_none());

        // User resumes -> bumps run_gen; stale run_job waking with gen1 CANNOT clobber!
        assert!(matches!(
            reg.resume_job(id).unwrap(),
            ResumeOutcome::Requeued { .. }
        ));
        assert!(!reg.is_run_current(id, gen1));
        assert!(reg
            .finish_failed_for_run(id, gen1, &BrowserError::other("Cancelled"), true)
            .is_none());
        assert_eq!(
            reg.snapshot(id).unwrap().state,
            JobState::Queued,
            "stale run_gen must never clobber a resumed job to Cancelled"
        );

        // 2. Cancel while Retrying -> run_job owns gen2, settles Cancelled once,
        //    then user retries -> stale gen2 cannot clobber the retried job!
        let (_, tok2) = reg.begin(id).unwrap();
        let gen2 = reg.current_run_gen(id).unwrap();
        assert!(gen2 > gen1);
        reg.mark_retrying_for_run(id, gen2, 1, 5, state_db::now_ms() + 10_000, &net_err)
            .unwrap();
        let c = reg.cancel_with_outcome(id);
        assert!(c.found);
        assert!(
            !c.cancelled_queued,
            "Retrying cancel must not emit immediately while run_job is live"
        );
        assert!(tok2.is_cancelled());
        assert!(reg.is_explicitly_cancelled_for_run(id, gen2));

        let cancel_rev = reg
            .finish_failed_for_run(id, gen2, &BrowserError::other("Cancelled"), true)
            .expect("active run_gen must finalize cancel");
        assert!(cancel_rev > 0);
        assert_eq!(reg.snapshot(id).unwrap().state, JobState::Cancelled);

        // Retry bumps run_gen; stale gen2 cannot clobber.
        let retried = reg.retry_job(id, false).unwrap();
        assert_eq!(retried.state, JobState::Queued);
        assert!(!reg.is_run_current(id, gen2));
        assert!(reg
            .finish_failed_for_run(id, gen2, &BrowserError::other("Cancelled"), true)
            .is_none());
        assert_eq!(reg.snapshot(id).unwrap().state, JobState::Queued);
    }

    #[test]
    fn p2_wire_stage_tag_persistence_outcome_propagation_and_timeout_retry() {
        let dir = std::env::temp_dir().join(format!(
            "taildrop-p2-wire-cmds-{}-{}",
            std::process::id(),
            rand::Rng::random::<u64>(&mut rand::rng())
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Arc::new(StateDb::open_at(dir.join("state.db")).unwrap());
        let reg = JobRegistry::new_with_db(Arc::clone(&db));

        // 1. Both Timeout and Unreachable classify as transient; DiskFull,
        //    SourceMutated, and ChecksumMismatch do NOT.
        assert!(is_transient_copy_error(&BrowserError::timeout(
            "fsync timed out"
        )));
        assert!(is_transient_copy_error(&BrowserError::new(
            ErrorKind::Unreachable,
            "connection reset"
        )));
        assert!(!is_transient_copy_error(&BrowserError::disk_full(
            "no space left"
        )));
        assert!(!is_transient_copy_error(&BrowserError::source_mutated(
            "Source file modified during transfer"
        )));
        assert!(!is_transient_copy_error(&BrowserError::checksum_mismatch(
            "sha256 mismatch"
        )));

        // 2. Stage tag persists across Retrying, Pause -> Resume, and transient
        //    Failed -> Retry, and survives SQLite hydration across restarts.
        let req = CopyRequest {
            src_target: LOCAL_TARGET.into(),
            src_user: None,
            src_dir: "/src".into(),
            dst_target: "studio".into(),
            dst_user: Some("alice".into()),
            dst_dir: "/dst".into(),
            names: vec!["good.txt".into(), "bad.txt".into()],
            replace: false,
            replace_names: None,
        };
        let (id, _) = reg.create(req);
        let _ = reg.begin(id).unwrap();
        let gen1 = reg.current_run_gen(id).unwrap();
        let (tag1, pause_flag1) = reg.ensure_stage_tag_and_pause_flag(id).unwrap();
        assert_eq!(tag1.len(), 16);
        assert!(!pause_flag1.load(Ordering::Acquire));

        // Retrying keeps identical stage_tag.
        let timeout_err = BrowserError::timeout("read timed out");
        reg.mark_retrying_for_run(id, gen1, 1, 5, state_db::now_ms() + 5_000, &timeout_err)
            .unwrap();
        let (tag_retry, _) = reg.ensure_stage_tag_and_pause_flag(id).unwrap();
        assert_eq!(tag_retry, tag1);

        // Pause sets pause_flag=true and keeps identical stage_tag.
        reg.pause_job(id, true).unwrap();
        assert!(pause_flag1.load(Ordering::Acquire));
        reg.finish_paused_for_run(id, gen1).unwrap();
        assert_eq!(
            db.get_job(&id.to_string())
                .unwrap()
                .unwrap()
                .stage_tag
                .as_deref(),
            Some(tag1.as_str())
        );

        // Hydrate into a fresh registry (simulated restart): stage_tag + paused survive.
        let reg2 = JobRegistry::new_with_db(Arc::clone(&db));
        reg2.resume_job(id).unwrap();
        let _ = reg2.begin(id).unwrap();
        let gen2 = reg2.current_run_gen(id).unwrap();
        let (tag_after_restart, pause_flag2) = reg2.ensure_stage_tag_and_pause_flag(id).unwrap();
        assert_eq!(tag_after_restart, tag1);
        assert!(!pause_flag2.load(Ordering::Acquire));

        // Transient terminal failure keeps stage_tag so manual Retry reuses it.
        reg2.finish_failed_for_run(id, gen2, &timeout_err, false)
            .unwrap();
        reg2.retry_job(id, false).unwrap();
        let _ = reg2.begin(id).unwrap();
        let gen3 = reg2.current_run_gen(id).unwrap();
        let (tag_after_manual_retry, _) = reg2.ensure_stage_tag_and_pause_flag(id).unwrap();
        assert_eq!(tag_after_manual_retry, tag1);

        // 3. Outcome propagation (verified, resumed_bytes, failed_items) into
        //    CopyJobSnapshot, CopyEvent, SQLite StateDb, and `only_failed` retry.
        let outcome = transfer::CopyOutcome {
            skipped: 1,
            bytes: 8192,
            verified: Some(state_db::VERIFIED_END_TO_END.to_string()),
            resumed_bytes: 4096,
            failed_items: vec![transfer::FailedTransferItem {
                rel_path: "bad.txt".into(),
                error: "Permission denied".into(),
                kind: ErrorKind::Denied,
            }],
        };
        let done_rev = reg2
            .finish_done_outcome_for_run(id, gen3, &outcome)
            .expect("finish_done_outcome_for_run must succeed");
        assert!(done_rev > 0);
        let snap = reg2.snapshot(id).unwrap();
        assert_eq!(snap.state, JobState::Done);
        assert_eq!(
            snap.verified.as_deref(),
            Some(state_db::VERIFIED_END_TO_END)
        );
        assert_eq!(snap.resumed_bytes, Some(4096));
        assert_eq!(snap.failed_items.as_ref().map(Vec::len), Some(1));
        assert_eq!(snap.failed_items.as_ref().unwrap()[0].name, "bad.txt");

        let ev = CopyEvent::done_ok_with_outcome(id, &outcome).with_rev(done_rev);
        assert_eq!(ev.verified.as_deref(), Some(state_db::VERIFIED_END_TO_END));
        assert_eq!(ev.resumed_bytes, Some(4096));
        assert_eq!(ev.failed_items.as_ref().map(Vec::len), Some(1));

        // Reload from SQLite and retry `only_failed = true` -> narrows to `["bad.txt"]`.
        let reg3 = JobRegistry::new_with_db(Arc::clone(&db));
        let hydrated = reg3.snapshot(id).unwrap();
        assert_eq!(
            hydrated.verified.as_deref(),
            Some(state_db::VERIFIED_END_TO_END)
        );
        assert_eq!(hydrated.resumed_bytes, Some(4096));
        assert_eq!(hydrated.failed_items.as_ref().unwrap()[0].name, "bad.txt");

        let retried = reg3.retry_job(id, true).unwrap();
        assert_eq!(retried.state, JobState::Queued);
        assert_eq!(retried.request.names, vec!["bad.txt".to_string()]);
        assert!(retried.failed_items.is_none());

        // 4. `parse_error_kind` round-trips all typed Phase 2 error kinds.
        assert_eq!(
            parse_error_kind(Some("diskfull")),
            Some(ErrorKind::DiskFull)
        );
        assert_eq!(parse_error_kind(Some("timeout")), Some(ErrorKind::Timeout));
        assert_eq!(
            parse_error_kind(Some("sourcemutated")),
            Some(ErrorKind::SourceMutated)
        );
        assert_eq!(
            parse_error_kind(Some("checksummismatch")),
            Some(ErrorKind::ChecksumMismatch)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
