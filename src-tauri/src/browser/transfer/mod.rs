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

use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use crate::browser::guards;
use crate::browser::transport::SftpTransport;
use crate::browser::{human_rate, BrowserError, CopyRequest, ErrorKind};

/// Chunk size for streaming reads/writes (M0-proven 256 KiB).
pub const CHUNK: usize = 256 * 1024;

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

/// Outcome of a copy attempt (before failure aggregation).
#[derive(Debug)]
pub struct CopyOutcome {
    pub skipped: u32,
    /// Real bytes streamed (outcome surface for job snapshots).
    #[allow(dead_code)]
    pub bytes: u64,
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
            )
            .await
            {
                Ok(pass2) => {
                    return Ok(CopyOutcome {
                        skipped: pass1.skipped + pass2.skipped,
                        bytes: pass1.bytes + pass2.bytes,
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
            return run_copy_single(&keep_only, src, dst, cancel, emit, None).await;
        } else {
            let replace_only = CopyRequest {
                replace: true,
                replace_names: None,
                ..req.clone()
            };
            return run_copy_single(&replace_only, src, dst, cancel, emit, None).await;
        }
    }
    run_copy_single(req, src, dst, cancel, emit, None).await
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
        return remote_side::build_plan_cancellable(
            src_t,
            &req.src_dir,
            &req.names,
            src_windows,
            cancel,
            None,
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

        remote_side::build_plan_cancellable(
            src_t,
            &req.src_dir,
            &req.names,
            src_windows,
            cancel,
            Some(&probe_name),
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

async fn run_copy_single(
    req: &CopyRequest,
    src: &Side<'_>,
    dst: &Side<'_>,
    cancel: CancellationToken,
    emit: Arc<dyn Fn(u8, String, String) + Send + Sync>,
    batch: Option<BatchProgress>,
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

    // ---- 1. Pre-walk for the progress total (Finding #19: cancellable & off-thread)
    let (total, remote_plan) = match (src, dst) {
        (Side::Local, _) => {
            #[cfg(unix)]
            {
                let src_dir = req.src_dir.clone();
                let names = req.names.clone();
                let forbidden = local_forbidden_ids.clone();
                let cancel_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let flag_worker = Arc::clone(&cancel_flag);
                let mut handle = tokio::task::spawn_blocking(move || {
                    local_side::total_size_cancellable(&src_dir, &names, &flag_worker, &forbidden)
                });
                let total = tokio::select! {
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
                (total, None)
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
            let plan =
                plan_same_host_remote_checked(req, *src_t, *src_win, *dst_t, *dst_win, &cancel)
                    .await?;
            (plan.total, Some(plan))
        }
        (
            Side::Remote {
                transport,
                windows: src_win,
            },
            _,
        ) => {
            let plan = remote_side::build_plan_cancellable(
                *transport,
                &req.src_dir,
                &req.names,
                *src_win,
                &cancel,
                None,
            )
            .await?;
            (plan.total, Some(plan))
        }
    };
    if cancel.is_cancelled() {
        return Err(cancelled_err().with_destination_changed(false));
    }

    // ---- 2. Destination staging: exclusive, identity-checked ----
    let stage_tag = new_stage_tag();
    let mut sink: Box<dyn CopySink> = match dst {
        Side::Local => {
            #[cfg(unix)]
            {
                let local_sink = local_side::LocalSink::open(&req.dst_dir, &stage_tag)?;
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
            } else if transport.agent_cap() == crate::browser::agent::AgentCap::PerlExec {
                Box::new(
                    crate::browser::agent::AgentSink::open_with_cancel(
                        *transport,
                        &req.dst_dir,
                        &stage_tag,
                        req.replace,
                        cancel.clone(),
                    )
                    .await?,
                )
            } else {
                Box::new(remote_side::RemoteSink::open(*transport, &req.dst_dir, &stage_tag).await?)
            }
        }
    };

    // From here, EVERY exit path removes the stage before returning unless
    // the sink explicitly retained recoverable staging after a failed replace
    // commit (Finding #3).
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
    )
    .await;
    if let Err(ref mut err) = result {
        if sink.may_have_changed_destination() {
            err.destination_changed = Some(true);
        }
    }
    if let Some(retained) = sink.retained_stage_for_recovery().map(str::to_string) {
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
    } else if let Err(e) = sink.remove().await {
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
) -> Result<CopyOutcome, BrowserError> {
    let mut prog = ProgressReporter::new_with_batch(total, emit, batch);

    // ---- 3. Stream in DFS order (walker drives the sink) ----
    let skipped = match src {
        Side::Local => {
            #[cfg(unix)]
            {
                local_side::stream_names(
                    &req.src_dir,
                    &req.names,
                    sink,
                    &mut prog,
                    cancel,
                    local_forbidden_ids,
                )
                .await?
            }
            #[cfg(not(unix))]
            return Err(local_unsupported());
        }
        Side::Remote { transport, .. } => {
            let plan = remote_plan.expect("remote plan built in run_copy");
            remote_side::stream_plan(*transport, &req.src_dir, plan, sink, &mut prog, cancel)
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
    Ok(CopyOutcome {
        skipped: skipped + prog_skipped_adjust(),
        bytes: prog.done_bytes(),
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
}
