//! Remote side over the SFTP transport trait: source walk (plan builder),
//! staged writes, and placement at the tier M0 proved.
//!
//! Placement tiers (M0 "Placement conclusion for v1"):
//!   - regular files, `hardlink@openssh.com` advertised: hardlink staged→
//!     final. The hardlink FAILS if the final name exists (verified in M0 on
//!     Tailscale SSH, macOS OpenSSH and Windows OpenSSH) — atomic no-replace
//!     for regular files on the same volume. Then unlink the staged name.
//!   - keep-mode dirs/links use exclusive mkdir/symlink; regular files fail
//!     closed without a working hardlink extension.
//!   - consented replacement uses posix-rename where available, otherwise a
//!     sibling backup, commit, and rollback transaction. Vanilla rename is
//!     only used with explicit Replace consent.
//!   - fsync is never required (Tailscale SSH doesn't advertise it — M0).
//!
//! Staging: `.tailfiles-incoming-<16hex>` created with SFTP mkdir (fails if
//! the name exists — exclusive), then verified to be an empty directory
//! (attrs stat-verify-what's-available; SFTP attrs carry no uid, so the
//! owner check is the local-destination-only invariant §4.3 ceiling,
//! documented in report §6.4). Cleanup removes ONLY our own random-tag dir,
//! best effort, on every exit path.

use std::collections::BTreeMap;

use async_trait::async_trait;
use sha2::{Digest as _, Sha256};
use tokio_util::sync::CancellationToken;

use crate::browser::agent::{
    is_resume_mismatch, validate_sha256_hex, validate_txid, AGENT_RC_CHECKSUM_MISMATCH,
    AGENT_RC_RESUME_MISMATCH,
};
use crate::browser::guards;
use crate::browser::listing::safe_remote_name;
use crate::browser::transfer::place::{
    remote_keep_requires_hardlink, remote_tier, PlaceAction, RemoteTier,
};
use crate::browser::transfer::plan::{CopyPlan, PlanBuilder, PlanItem, PlanKind, MAX_REMOTE_SIZE};
use crate::browser::transfer::{
    is_isolatable_file_error, join_remote, sha256_hex_bytes, stage_dir_name, CopySink,
    FailedTransferItem, FileMeta, ProgressReporter, TransferContext, CHECKPOINT_INTERVAL_BYTES,
    CHUNK, EMPTY_SHA256_HEX, RING_BUFFER_SLOTS, TXID_MARKER_NAME,
};
use crate::browser::transport::{RemoteNode, RemoteReader, SftpTransport};
use crate::browser::{BrowserError, ErrorKind, MAX_DEPTH};
use crate::state_db::{VERIFIED_END_TO_END, VERIFIED_TRANSPORT_ONLY};

// ---------------------------------------------------------------------------
// Source walk → CopyPlan
// ---------------------------------------------------------------------------

/// Walk the selected names on the remote and build the validated copy plan
/// (the pre-walk that yields the progress total — the plugin's `T` record).
/// Symlinks are recorded as links (never followed); specials and unsafe
/// names are skipped+counted; every size/name is cap-checked by the builder.
#[cfg_attr(not(test), allow(dead_code))]
pub async fn build_plan(
    t: &dyn SftpTransport,
    src_dir: &str,
    names: &[String],
    windows: bool,
) -> Result<CopyPlan, BrowserError> {
    build_plan_cancellable(t, src_dir, names, windows, &CancellationToken::new(), None).await
}

/// Cancellable source planner (Finding #19) with optional same-host remote
/// self-copy probe detection (Finding #30). Observes `cancel` before every
/// node and via `tokio::select!` around read-only SFTP requests; if
/// `forbidden_probe` appears in any walked directory, aborts immediately with
/// `"Can't copy a folder into itself"` before any staging dir is created.
pub async fn build_plan_cancellable(
    t: &dyn SftpTransport,
    src_dir: &str,
    names: &[String],
    windows: bool,
    cancel: &CancellationToken,
    forbidden_probe: Option<&str>,
) -> Result<CopyPlan, BrowserError> {
    let mut ignored_failed = Vec::new();
    build_plan_with_isolation(
        t,
        src_dir,
        names,
        windows,
        cancel,
        forbidden_probe,
        false,
        &mut ignored_failed,
    )
    .await
}

/// Cancellable source planner with optional permanent per-file error isolation
/// (`Denied`/`Notfound`/`Unsupported` recorded into `failed_items` instead of
/// aborting the entire batch).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn build_plan_with_isolation(
    t: &dyn SftpTransport,
    src_dir: &str,
    names: &[String],
    windows: bool,
    cancel: &CancellationToken,
    forbidden_probe: Option<&str>,
    isolate_file_errors: bool,
    failed_items: &mut Vec<FailedTransferItem>,
) -> Result<CopyPlan, BrowserError> {
    let mut b = PlanBuilder::new(names);
    for n in names {
        if cancel.is_cancelled() {
            return Err(
                BrowserError::new(ErrorKind::Other, "Cancelled").with_destination_changed(false)
            );
        }
        if let Some(why) = guards::control_char_problem(n) {
            return Err(BrowserError::new(ErrorKind::Other, format!("{n:?} {why}")));
        }
        walk_node(
            t,
            src_dir.to_string(),
            n.clone(),
            n.clone(),
            &mut b,
            windows,
            cancel,
            forbidden_probe,
            isolate_file_errors,
            failed_items,
            0,
        )
        .await?;
    }
    Ok(b.finish())
}

/// Audit Bug #38: transport/disconnect/timeout failures on `read_link`
/// (as opposed to SFTP-level status replies like `SSH_FX_FAILURE` or
/// `SSH_FX_PERMISSION_DENIED`) must propagate as `Err` instead of turning
/// a dropped connection into a silent skipped-item success.
fn is_transport_failure(e: &BrowserError) -> bool {
    e.is_transient() || e.sftp_status.is_none()
}

/// True when the transport advertised an SFTP `check-file*` extension capable
/// of remote SHA-256 verification (`RusshTransport::check_file_sha256`).
fn transport_advertises_check_file_sha256(t: &dyn SftpTransport) -> bool {
    let exts = t.extensions();
    if let Some(algs) = exts.get("check-file") {
        if algs.split(',').any(|a| {
            let a = a.trim();
            a.eq_ignore_ascii_case("sha256") || a.eq_ignore_ascii_case("sha-256")
        }) {
            return true;
        }
    }
    exts.contains_key("check-file-name") || exts.contains_key("check-file-handle")
}

/// Boxed return: recursive async walk (E0733) + provably Send for the
/// spawned copy task. base/name/rel are owned so each recursion level can
/// pass freshly built child paths.
#[allow(clippy::too_many_arguments)]
fn walk_node<'a>(
    t: &'a dyn SftpTransport,
    base: String,
    name: String,
    rel: String,
    b: &'a mut PlanBuilder,
    windows: bool,
    cancel: &'a CancellationToken,
    forbidden_probe: Option<&'a str>,
    isolate_file_errors: bool,
    failed_items: &'a mut Vec<FailedTransferItem>,
    depth: usize,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), BrowserError>> + Send + 'a>> {
    Box::pin(async move {
        if cancel.is_cancelled() {
            return Err(
                BrowserError::new(ErrorKind::Other, "Cancelled").with_destination_changed(false)
            );
        }
        if depth > MAX_DEPTH {
            return Err(BrowserError::new(
                ErrorKind::Other,
                format!(
                    "{rel} has folders nested more than {MAX_DEPTH} deep, so it can't be copied"
                ),
            ));
        }
        let path = join_remote(&base, &name);
        let st_opt = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return Err(BrowserError::new(ErrorKind::Other, "Cancelled")
                    .with_destination_changed(false));
            }
            res = t.lstat(&path) => match res {
                Ok(v) => v,
                Err(err) if isolate_file_errors && is_isolatable_file_error(&err, cancel) => {
                    failed_items.push(FailedTransferItem {
                        rel_path: rel,
                        error: err.message,
                        kind: err.kind,
                    });
                    return Ok(());
                }
                Err(err) => return Err(err),
            },
        };
        let st = match st_opt {
            Some(s) => s.with_name(&name),
            None => {
                let err = BrowserError::new(
                    ErrorKind::Notfound,
                    format!("{rel} disappeared while it was being copied"),
                );
                if isolate_file_errors && is_isolatable_file_error(&err, cancel) {
                    failed_items.push(FailedTransferItem {
                        rel_path: rel,
                        error: err.message,
                        kind: err.kind,
                    });
                    return Ok(());
                }
                return Err(err);
            }
        };
        if st.is_symlink {
            if windows {
                // Windows sources: directory symlinks (and junctions, which
                // SFTP can't even distinguish from dirs — M0 §5) are never
                // followed; links are skipped+counted like the C# agent does.
                b.push_skipped();
                return Ok(());
            }
            // Copied as a link, never followed. An unreadable or lossy-UTF-8
            // target skips+counts (Finding #23: reject U+FFFD consistently with
            // remote-name policy instead of silently mangling link bytes).
            let link_res = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    return Err(BrowserError::new(ErrorKind::Other, "Cancelled")
                        .with_destination_changed(false));
                }
                res = t.read_link(&path) => res,
            };
            match link_res {
                Ok(target) if !target.contains('\u{FFFD}') => b.push(link_item(&rel, &target))?,
                Ok(_) => b.push_skipped(),
                Err(e) if is_transport_failure(&e) => return Err(e),
                Err(_) => b.push_skipped(),
            }
            return Ok(());
        }
        if st.is_dir {
            if windows {
                const SSH_FX_FAILURE: u32 = 4;
                let probe_res = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        return Err(BrowserError::new(ErrorKind::Other, "Cancelled")
                            .with_destination_changed(false));
                    }
                    res = t.read_link(&path) => res,
                };
                match probe_res {
                    Err(e) if e.sftp_status == Some(SSH_FX_FAILURE) => {}
                    Err(e) if is_transport_failure(&e) => return Err(e),
                    _ => {
                        b.push_skipped();
                        return Ok(());
                    }
                }
            }
            // Single listing pass: partition into safe children vs skipped
            // (unsafe/non-UTF-8 names counted exactly once each — M0 rule).
            let raw = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    return Err(BrowserError::new(ErrorKind::Other, "Cancelled")
                        .with_destination_changed(false));
                }
                res = t.read_dir(&path) => match res {
                    Ok(v) => v,
                    Err(err) if isolate_file_errors && is_isolatable_file_error(&err, cancel) => {
                        failed_items.push(FailedTransferItem {
                            rel_path: rel,
                            error: err.message,
                            kind: err.kind,
                        });
                        return Ok(());
                    }
                    Err(err) => return Err(err),
                },
            };
            b.push(PlanItem {
                rel: rel.clone(),
                kind: PlanKind::Dir,
                size: 0,
                mode: st.perm & 0o7777,
                mtime: st.mtime,
            })?;
            let mut children: Vec<_> = Vec::with_capacity(raw.len());
            for c in raw {
                // Audit Bug #8: `.` and `..` are structural directory entries
                // returned by standard SFTP servers — skip them silently before
                // safety validation or skipped-item accounting.
                if c.name == "." || c.name == ".." {
                    continue;
                }
                if forbidden_probe.is_some_and(|probe| c.name == probe) {
                    // Finding #30: our exclusive destination probe appeared
                    // inside a walked source directory — dst_dir aliases inside
                    // this source tree (e.g. bind mount / APFS firmlink).
                    return Err(BrowserError::new(
                        ErrorKind::Other,
                        "Can't copy a folder into itself",
                    )
                    .with_destination_changed(false));
                }
                // B3: remote names — U+FFFD means the lossy decode guessed;
                // skipped and counted exactly once, never copied.
                if safe_remote_name(&c.name) {
                    children.push(c);
                } else {
                    b.push_skipped();
                }
            }
            children.sort_by(|a, b| a.name.cmp(&b.name));
            let child_base = path;
            for c in children {
                let child_rel = format!("{rel}/{}", c.name);
                walk_node(
                    t,
                    child_base.clone(),
                    c.name,
                    child_rel,
                    &mut *b,
                    windows,
                    cancel,
                    forbidden_probe,
                    isolate_file_errors,
                    &mut *failed_items,
                    depth + 1,
                )
                .await?;
            }
            return Ok(());
        }
        if st.is_regular || (!st.is_unknown && !st.is_dir && !st.is_symlink) {
            if st.size > MAX_REMOTE_SIZE {
                return Err(BrowserError::new(
                    ErrorKind::Other,
                    "The other machine sent a number that doesn't make sense, so the copy stopped",
                ));
            }
            b.push(PlanItem {
                rel: rel.clone(),
                kind: PlanKind::File,
                size: st.size,
                // FILES masked 0o777 (W1): setuid/setgid/sticky never travel.
                mode: st.perm & 0o777,
                mtime: st.mtime,
            })?;
            return Ok(());
        }
        // Sockets/devices/pipes/unknown: skipped and counted (the plugin's S).
        b.push_skipped();
        Ok(())
    })
}

fn link_item(rel: &str, target: &str) -> PlanItem {
    PlanItem {
        rel: rel.to_string(),
        kind: PlanKind::Link {
            target: target.to_string(),
        },
        size: 0,
        mode: 0,
        mtime: 0,
    }
}

/// Adapter so walk_node can treat a node as its own name context.
trait WithName {
    fn with_name(self, name: &str) -> Self;
}
impl WithName for crate::browser::transport::RemoteNode {
    fn with_name(mut self, name: &str) -> Self {
        if self.name.is_empty() {
            self.name = name.to_string();
        }
        self
    }
}

// ---------------------------------------------------------------------------
// Streaming a plan into a sink
// ---------------------------------------------------------------------------

/// Stream the planned items into `sink` in DFS order, reading each file over
/// SFTP in chunks. Enforces the planned size exactly (a file that changed
/// mid-copy fails the copy — the SFTP ceiling for the plugin's dev/ino
/// re-check, documented in report §6.4). Returns the skipped count.
#[cfg_attr(not(test), allow(dead_code))]
pub async fn stream_plan(
    t: &dyn SftpTransport,
    src_dir: &str,
    plan: &CopyPlan,
    sink: &mut dyn CopySink,
    prog: &mut ProgressReporter,
    cancel: &CancellationToken,
) -> Result<u32, BrowserError> {
    let mut ctx = TransferContext::default();
    stream_plan_with_ctx(t, src_dir, plan, sink, prog, cancel, &mut ctx).await
}

fn remote_stat_matches(st: &RemoteNode, item: &PlanItem) -> bool {
    st.is_regular
        && !st.is_symlink
        && !st.is_dir
        && !st.is_unknown
        && st.size == item.size
        && st.mtime == item.mtime
}

async fn verify_remote_post_read(
    t: &dyn SftpTransport,
    path: &str,
    item: &PlanItem,
    post_fstat: Result<Option<RemoteNode>, BrowserError>,
) -> Result<(), BrowserError> {
    let post = match post_fstat? {
        Some(st) => Some(st),
        None => t.lstat(path).await?,
    };
    let ok = post
        .as_ref()
        .is_some_and(|st| remote_stat_matches(st, item));
    if !ok {
        return Err(BrowserError::source_mutated(format!(
            "Source file modified during transfer: {}",
            item.rel
        )));
    }
    Ok(())
}

/// Resumable, SHA-256 verified, torn-read checked, fault-isolated remote
/// source streamer. Uses a bounded `16 × 256 KiB` async ring buffer when
/// `ctx.use_ring_buffer` is true (remote-to-remote copies) so source SFTP
/// reads and destination writes overlap concurrently.
pub(crate) async fn stream_plan_with_ctx(
    t: &dyn SftpTransport,
    src_dir: &str,
    plan: &CopyPlan,
    sink: &mut dyn CopySink,
    prog: &mut ProgressReporter,
    cancel: &CancellationToken,
    ctx: &mut TransferContext,
) -> Result<u32, BrowserError> {
    let mut open_dirs: Vec<String> = vec![String::new()]; // stack of dir rels
    let mut sink_skipped: u32 = 0;
    for item in &plan.items {
        if cancel.is_cancelled() {
            return Err(BrowserError::new(ErrorKind::Other, "Cancelled"));
        }
        let parent = match item.rel.rsplit_once('/') {
            Some((p, _)) => p.to_string(),
            None => String::new(),
        };
        while open_dirs.last().map(String::as_str) != Some(parent.as_str()) {
            if open_dirs.len() <= 1 {
                return Err(BrowserError::new(
                    ErrorKind::Other,
                    format!("Unexpected item in the copy: {}", item.rel),
                ));
            }
            open_dirs.pop();
            sink.dir_end().await?;
        }
        let path = join_remote(src_dir, &item.rel);
        match &item.kind {
            PlanKind::Dir => {
                sink.dir_begin(&item.rel, item.mode, item.mtime).await?;
                open_dirs.push(item.rel.clone());
            }
            PlanKind::Link { target } => {
                // Finding #9: accumulate destination-refused symlinks into
                // the returned skipped count (same semantics as local_side).
                if !sink.symlink(&item.rel, target).await? {
                    sink_skipped = sink_skipped.saturating_add(1);
                    prog.add(0, "");
                }
            }
            PlanKind::File => {
                prog.add(0, &item.rel);
                // Finding #25: re-stat right before open and require a known
                // regular file (never a symlink/dir/unknown) with matching size
                // and mtime, then verify opened-handle fstat when supported.
                let st_res = t.lstat(&path).await;
                let st_opt = match st_res {
                    Ok(v) => v,
                    Err(err)
                        if ctx.isolate_file_errors && is_isolatable_file_error(&err, cancel) =>
                    {
                        ctx.record_isolated_failure(&item.rel, "file", item.size, item.mtime, &err);
                        continue;
                    }
                    Err(err) => return Err(err),
                };
                let st = match st_opt {
                    Some(st) => st,
                    None => {
                        let err = BrowserError::new(
                            ErrorKind::Notfound,
                            format!("{} disappeared while it was being copied", item.rel),
                        );
                        if ctx.isolate_file_errors && is_isolatable_file_error(&err, cancel) {
                            ctx.record_isolated_failure(
                                &item.rel, "file", item.size, item.mtime, &err,
                            );
                            continue;
                        }
                        return Err(err);
                    }
                };
                if !remote_stat_matches(&st, item) {
                    return Err(BrowserError::source_mutated(format!(
                        "{} changed while it was being copied",
                        item.rel
                    )));
                }

                let meta = FileMeta {
                    size: item.size,
                    mode: item.mode,
                    mtime: item.mtime,
                };

                // Fast path for already-staged complete files on resumable retry:
                // verify staged digest on destination without re-downloading a
                // single byte over SFTP!
                let resume_ckpt = if sink.supports_resume() {
                    ctx.load_resume_checkpoint(&item.rel, item.size, item.mtime)
                } else {
                    None
                };
                if let Some((ckpt_off, ref ckpt_sha)) = resume_ckpt {
                    if ckpt_off == item.size && item.size > 0 {
                        match sink
                            .file_resume_begin(&item.rel, &meta, item.size, ckpt_sha)
                            .await
                        {
                            Ok(()) => {
                                sink.file_end_verified(item.mode, item.mtime, Some(ckpt_sha))
                                    .await?;
                                ctx.resumed_bytes = ctx.resumed_bytes.saturating_add(item.size);
                                prog.add(item.size, &item.rel);
                                ctx.checkpoint_staged(&item.rel, item.size, item.mtime, ckpt_sha);
                                continue;
                            }
                            Err(err) => {
                                if is_resume_mismatch(&err) {
                                    ctx.clear_item_checkpoint(&item.rel, item.size, item.mtime);
                                }
                                return Err(err);
                            }
                        }
                    }
                }

                // Zero-redownload offset resume path: when a partial checkpoint
                // exists AND the remote source supports server-side SHA-256
                // (`check_file_sha256`) + `open_read_at`, skip reading `[0..ckpt_off)`
                // over the wire and verify the complete file against `remote_full_sha`.
                let mut resume_offset = 0u64;
                let mut seeded_hasher = Sha256::new();
                let mut expected_full_sha_override: Option<String> = None;
                let mut can_checkpoint_prefix = true;
                let mut reader_opt: Option<Box<dyn RemoteReader>> = None;

                if let Some((ckpt_off, ref ckpt_prefix)) = resume_ckpt {
                    if ckpt_off > 0 && ckpt_off < item.size {
                        if let Ok(Some(remote_full_sha)) = t.check_file_sha256(&path).await {
                            match t.open_read_at(&path, ckpt_off).await {
                                Ok(r) => {
                                    if let Some(fst) = r.stat().await? {
                                        if !remote_stat_matches(&fst, item) {
                                            let _ = r.close().await;
                                            return Err(BrowserError::source_mutated(format!(
                                                "{} changed while it was being copied",
                                                item.rel
                                            )));
                                        }
                                    }
                                    match sink
                                        .file_resume_begin(&item.rel, &meta, ckpt_off, ckpt_prefix)
                                        .await
                                    {
                                        Ok(()) => {
                                            resume_offset = ckpt_off;
                                            expected_full_sha_override = Some(remote_full_sha);
                                            can_checkpoint_prefix = false;
                                            ctx.resumed_bytes =
                                                ctx.resumed_bytes.saturating_add(ckpt_off);
                                            prog.add(ckpt_off, &item.rel);
                                            reader_opt = Some(r);
                                        }
                                        Err(err) => {
                                            let _ = r.close().await;
                                            if is_resume_mismatch(&err) {
                                                ctx.clear_item_checkpoint(
                                                    &item.rel, item.size, item.mtime,
                                                );
                                            }
                                            return Err(err);
                                        }
                                    }
                                }
                                Err(e) if e.kind == ErrorKind::Unsupported => {}
                                Err(err)
                                    if ctx.isolate_file_errors
                                        && is_isolatable_file_error(&err, cancel) =>
                                {
                                    ctx.record_isolated_failure(
                                        &item.rel, "file", item.size, item.mtime, &err,
                                    );
                                    continue;
                                }
                                Err(err) => return Err(err),
                            }
                        }
                    }
                }

                let reader = if let Some(r) = reader_opt {
                    r
                } else {
                    let reader_res = t.open_read(&path).await;
                    let mut reader = match reader_res {
                        Ok(r) => r,
                        Err(err)
                            if ctx.isolate_file_errors
                                && is_isolatable_file_error(&err, cancel) =>
                        {
                            ctx.record_isolated_failure(
                                &item.rel, "file", item.size, item.mtime, &err,
                            );
                            continue;
                        }
                        Err(err) => return Err(err),
                    };
                    if let Some(fst) = reader.stat().await? {
                        if !remote_stat_matches(&fst, item) {
                            let _ = reader.close().await;
                            return Err(BrowserError::source_mutated(format!(
                                "{} changed while it was being copied",
                                item.rel
                            )));
                        }
                    }

                    // Partial-file resume (`0 < offset < item.size`) when server-side
                    // SHA-256 / offset read isn't available: hash `[0..ckpt_off)` from
                    // source so `seeded_hasher` stays valid for E2E verification.
                    if let Some((ckpt_off, ckpt_prefix)) = resume_ckpt {
                        if ckpt_off > 0 && ckpt_off < item.size {
                            let mut skip_left = ckpt_off;
                            let mut buf = vec![0u8; CHUNK];
                            let mut prefix_hasher = Sha256::new();
                            let mut prefix_read_err: Option<BrowserError> = None;
                            while skip_left > 0 {
                                if cancel.is_cancelled() {
                                    prefix_read_err =
                                        Some(BrowserError::new(ErrorKind::Other, "Cancelled"));
                                    break;
                                }
                                let want = std::cmp::min(buf.len() as u64, skip_left) as usize;
                                match reader.read(&mut buf[..want]).await {
                                    Ok(0) => {
                                        prefix_read_err =
                                            Some(BrowserError::source_mutated(format!(
                                                "{} got shorter while it was being copied",
                                                item.rel
                                            )));
                                        break;
                                    }
                                    Ok(n) => {
                                        prefix_hasher.update(&buf[..n]);
                                        skip_left -= n as u64;
                                    }
                                    Err(e) => {
                                        prefix_read_err = Some(e);
                                        break;
                                    }
                                }
                            }
                            if let Some(err) = prefix_read_err {
                                let _ = reader.close().await;
                                return Err(err);
                            }
                            let src_prefix = sha256_hex_bytes(&prefix_hasher.clone().finalize());
                            if src_prefix.eq_ignore_ascii_case(&ckpt_prefix) {
                                match sink
                                    .file_resume_begin(&item.rel, &meta, ckpt_off, &ckpt_prefix)
                                    .await
                                {
                                    Ok(()) => {
                                        seeded_hasher = prefix_hasher;
                                        resume_offset = ckpt_off;
                                        ctx.resumed_bytes =
                                            ctx.resumed_bytes.saturating_add(ckpt_off);
                                        prog.add(ckpt_off, &item.rel);
                                    }
                                    Err(err) => {
                                        let _ = reader.close().await;
                                        if is_resume_mismatch(&err) {
                                            ctx.clear_item_checkpoint(
                                                &item.rel, item.size, item.mtime,
                                            );
                                        }
                                        return Err(err);
                                    }
                                }
                            } else {
                                // Source prefix changed despite matching (size, mtime); reopen from 0.
                                let _ = reader.close().await;
                                reader = t.open_read(&path).await?;
                                sink.file_begin(&item.rel, &meta).await?;
                            }
                        } else {
                            sink.file_begin(&item.rel, &meta).await?;
                        }
                    } else {
                        sink.file_begin(&item.rel, &meta).await?;
                    }
                    reader
                };

                let remaining = item.size.saturating_sub(resume_offset);
                let (full_sha256, post_fstat, close_res) = if ctx.use_ring_buffer && remaining > 0 {
                    sink_file_ring_buffered(
                        sink,
                        &item.rel,
                        item,
                        resume_offset,
                        seeded_hasher,
                        can_checkpoint_prefix,
                        reader,
                        prog,
                        cancel,
                        ctx,
                    )
                    .await
                } else {
                    sink_file_sequential(
                        sink,
                        &item.rel,
                        item,
                        resume_offset,
                        seeded_hasher,
                        can_checkpoint_prefix,
                        reader,
                        prog,
                        cancel,
                        ctx,
                    )
                    .await
                };
                // Primary streaming error MUST surface before close errors.
                let computed_sha256 = full_sha256?;
                let full_sha256 = expected_full_sha_override.unwrap_or(computed_sha256);
                // Post-read (size, mtime) torn-read verification before close/finalize.
                verify_remote_post_read(t, &path, item, post_fstat).await?;
                close_res?;
                sink.file_end_verified(item.mode, item.mtime, Some(&full_sha256))
                    .await?;
                ctx.checkpoint_staged(&item.rel, item.size, item.mtime, &full_sha256);
            }
        }
    }
    while open_dirs.len() > 1 {
        open_dirs.pop();
        sink.dir_end().await?;
    }
    Ok(plan.skipped.saturating_add(sink_skipped))
}

#[allow(clippy::too_many_arguments)]
async fn sink_file_sequential(
    sink: &mut dyn CopySink,
    rel: &str,
    item: &PlanItem,
    start_offset: u64,
    mut hasher: Sha256,
    can_checkpoint_prefix: bool,
    mut reader: Box<dyn RemoteReader>,
    prog: &mut ProgressReporter,
    cancel: &CancellationToken,
    ctx: &TransferContext,
) -> (
    Result<String, BrowserError>,
    Result<Option<RemoteNode>, BrowserError>,
    Result<(), BrowserError>,
) {
    let mut buf = vec![0u8; CHUNK];
    let mut done = start_offset;
    let mut last_ckpt = start_offset;
    let mut stream_err: Option<BrowserError> = None;

    while done < item.size {
        if cancel.is_cancelled() {
            if super::is_pause_preserving_stage() && can_checkpoint_prefix && done > last_ckpt {
                let prefix_hex = sha256_hex_bytes(&hasher.clone().finalize());
                ctx.checkpoint_progress(rel, item.size, item.mtime, done, &prefix_hex);
            }
            stream_err = Some(BrowserError::new(ErrorKind::Other, "Cancelled"));
            break;
        }
        let want = std::cmp::min(buf.len() as u64, item.size - done) as usize;
        let n = match reader.read(&mut buf[..want]).await {
            Ok(0) => {
                stream_err = Some(BrowserError::source_mutated(format!(
                    "{rel} got shorter while it was being copied"
                )));
                break;
            }
            Ok(n) => n,
            Err(e) => {
                // If source read dropped transiently after confirmed sink writes,
                // persist the exact prefix checkpoint so retry resumes here.
                if e.is_transient() && can_checkpoint_prefix && done > last_ckpt {
                    let prefix_hex = sha256_hex_bytes(&hasher.clone().finalize());
                    ctx.checkpoint_progress(rel, item.size, item.mtime, done, &prefix_hex);
                }
                stream_err = Some(e);
                break;
            }
        };
        if let Err(e) = sink.file_chunk(&buf[..n]).await {
            if e.is_transient() && can_checkpoint_prefix && done > last_ckpt {
                let prefix_hex = sha256_hex_bytes(&hasher.clone().finalize());
                ctx.checkpoint_progress(rel, item.size, item.mtime, done, &prefix_hex);
            }
            stream_err = Some(e);
            break;
        }
        hasher.update(&buf[..n]);
        prog.add(n as u64, rel);
        done += n as u64;
        if can_checkpoint_prefix
            && done.saturating_sub(last_ckpt) >= CHECKPOINT_INTERVAL_BYTES
            && done < item.size
        {
            let prefix_hex = sha256_hex_bytes(&hasher.clone().finalize());
            ctx.checkpoint_progress(rel, item.size, item.mtime, done, &prefix_hex);
            last_ckpt = done;
        }
    }

    let post_stat = if stream_err.is_none() {
        reader.stat().await
    } else {
        Ok(None)
    };
    let close_res = reader.close().await;
    let sha_res = match stream_err {
        Some(e) => Err(e),
        None => Ok(sha256_hex_bytes(&hasher.finalize())),
    };
    (sha_res, post_stat, close_res)
}

/// Decoupled remote-to-remote streaming using a bounded `RING_BUFFER_SLOTS`
/// (`16 × 256 KiB = 4 MiB`) async channel ring buffer with buffer recycling so
/// source SFTP reads and destination writes overlap concurrently.
#[allow(clippy::too_many_arguments)]
async fn sink_file_ring_buffered(
    sink: &mut dyn CopySink,
    rel: &str,
    item: &PlanItem,
    start_offset: u64,
    mut hasher: Sha256,
    can_checkpoint_prefix: bool,
    mut reader: Box<dyn RemoteReader>,
    prog: &mut ProgressReporter,
    cancel: &CancellationToken,
    ctx: &TransferContext,
) -> (
    Result<String, BrowserError>,
    Result<Option<RemoteNode>, BrowserError>,
    Result<(), BrowserError>,
) {
    let (data_tx, mut data_rx) =
        tokio::sync::mpsc::channel::<Result<Vec<u8>, BrowserError>>(RING_BUFFER_SLOTS);
    let (pool_tx, mut pool_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(RING_BUFFER_SLOTS);
    let remaining = item.size.saturating_sub(start_offset);
    let cancel_prod = cancel.clone();
    let rel_prod = rel.to_string();

    let producer = tokio::spawn(async move {
        let mut left = remaining;
        let mut prod_ok = true;
        while left > 0 {
            if cancel_prod.is_cancelled() {
                let _ = data_tx
                    .send(Err(BrowserError::new(ErrorKind::Other, "Cancelled")))
                    .await;
                prod_ok = false;
                break;
            }
            let want = std::cmp::min(CHUNK as u64, left) as usize;
            let mut buf = match pool_rx.try_recv() {
                Ok(mut b) => {
                    b.resize(want, 0);
                    b
                }
                Err(_) => vec![0u8; want],
            };
            match reader.read(&mut buf[..want]).await {
                Ok(0) => {
                    let _ = data_tx
                        .send(Err(BrowserError::source_mutated(format!(
                            "{rel_prod} got shorter while it was being copied"
                        ))))
                        .await;
                    prod_ok = false;
                    break;
                }
                Ok(n) => {
                    buf.truncate(n);
                    left -= n as u64;
                    if data_tx.send(Ok(buf)).await.is_err() {
                        // Consumer stopped early (sink error or cancel).
                        prod_ok = false;
                        break;
                    }
                }
                Err(e) => {
                    let _ = data_tx.send(Err(e)).await;
                    prod_ok = false;
                    break;
                }
            }
        }
        let post_stat = if prod_ok {
            reader.stat().await
        } else {
            Ok(None)
        };
        let close_res = reader.close().await;
        (post_stat, close_res)
    });

    let mut done = start_offset;
    let mut last_ckpt = start_offset;
    let mut stream_err: Option<BrowserError> = None;

    while let Some(msg) = data_rx.recv().await {
        if cancel.is_cancelled() {
            if super::is_pause_preserving_stage() && can_checkpoint_prefix && done > last_ckpt {
                let prefix_hex = sha256_hex_bytes(&hasher.clone().finalize());
                ctx.checkpoint_progress(rel, item.size, item.mtime, done, &prefix_hex);
            }
            stream_err = Some(BrowserError::new(ErrorKind::Other, "Cancelled"));
            break;
        }
        let chunk = match msg {
            Ok(c) => c,
            Err(e) => {
                if e.is_transient() && can_checkpoint_prefix && done > last_ckpt {
                    let prefix_hex = sha256_hex_bytes(&hasher.clone().finalize());
                    ctx.checkpoint_progress(rel, item.size, item.mtime, done, &prefix_hex);
                }
                stream_err = Some(e);
                break;
            }
        };
        if let Err(e) = sink.file_chunk(&chunk).await {
            if e.is_transient() && can_checkpoint_prefix && done > last_ckpt {
                let prefix_hex = sha256_hex_bytes(&hasher.clone().finalize());
                ctx.checkpoint_progress(rel, item.size, item.mtime, done, &prefix_hex);
            }
            stream_err = Some(e);
            break;
        }
        let n = chunk.len() as u64;
        hasher.update(&chunk);
        let _ = pool_tx.try_send(chunk);
        prog.add(n, rel);
        done += n;
        if can_checkpoint_prefix
            && done.saturating_sub(last_ckpt) >= CHECKPOINT_INTERVAL_BYTES
            && done < item.size
        {
            let prefix_hex = sha256_hex_bytes(&hasher.clone().finalize());
            ctx.checkpoint_progress(rel, item.size, item.mtime, done, &prefix_hex);
            last_ckpt = done;
        }
    }

    // Drop receiver first so producer unblocks immediately on any early exit,
    // then ALWAYS await producer so `reader.close().await` completes cleanly.
    drop(data_rx);
    let (post_stat, close_res) = match producer.await {
        Ok(pair) => pair,
        Err(e) => (
            Ok(None),
            Err(BrowserError::other(format!(
                "ring-buffer reader task failed: {e}"
            ))),
        ),
    };
    let sha_res = match stream_err {
        Some(e) => Err(e),
        None if done != item.size => Err(BrowserError::source_mutated(format!(
            "{rel} got shorter while it was being copied"
        ))),
        None => Ok(sha256_hex_bytes(&hasher.finalize())),
    };
    (sha_res, post_stat, close_res)
}

// ---------------------------------------------------------------------------
// RemoteSink
// ---------------------------------------------------------------------------

/// SFTP staging sink: exclusive random-tag folder inside the destination,
/// staged writes, then tiered placement. Mirrors the plugin's AgentSink
/// semantics at the SFTP tier (ceilings documented at module head).
/// Kind of an entry created by `RemoteSink` inside its own staging tree
/// (Holistic Finding #18 / Decision 3A).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StagedKind {
    Dir,
    File,
    Symlink,
}

#[derive(Debug, Clone)]
struct StagedChild {
    name: String,
    kind: StagedKind,
}

/// Validate a single staged filename component for our own manifest and
/// cleanup: rejects empty, `.`, `..`, `/`, NUL, and control characters while
/// explicitly allowing valid UTF-8 literal `U+FFFD` filenames (Decision 3A).
fn valid_staged_component(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.chars().any(|c| c.is_control())
}

pub struct RemoteSink<'a> {
    t: &'a dyn SftpTransport,
    dst_dir: String,
    /// The random tag component, kept for cleanup diagnostics.
    #[allow(dead_code)]
    stage_name: String,
    stage: String,
    /// Stack of staged dir rel paths ("" = stage root), mirroring the sink
    /// discipline of LocalSink (out-of-order streams are a hard error).
    stack: Vec<(String, u32, i64)>,
    /// Holistic Finding #18 (Decision 3A): explicit manifest of validated
    /// children created inside staging (parent rel -> ordered children), so
    /// placement and cleanup handle literal `U+FFFD` names cleanly without
    /// relying on lossy-filtered `read_dir`.
    manifest: BTreeMap<String, Vec<StagedChild>>,
    /// Finding #22: desired directory `(mode, mtime)` keyed by staged rel path.
    /// Staged dirs remain `0700` while inside staging so merge placement and
    /// cleanup never hit `EACCES` on `0555` source trees; metadata is applied
    /// only after each final directory is populated.
    deferred_dirs: BTreeMap<String, (u32, i64)>,
    writer: Option<Box<dyn crate::browser::transport::RemoteWriter>>,
    writer_rel: String,
    /// Set when `file_resume_begin` verified an already-complete staged file
    /// (`offset == meta.size`), so `file_end` finalizes attrs + SHA-256 without
    /// opening a writer.
    resume_complete_rel: Option<String>,
    /// Full staged path of the most recently finalized file (for `check_file_sha256`).
    last_staged_path: Option<String>,
    /// Remains `true` while `check_file_sha256` actually returns server-side
    /// digests; drops to `false` if the server advertised `check-file*` but
    /// returned `OpUnsupported` (`Ok(None)`) at runtime.
    verified_all_files: bool,
    resumable: bool,
    reopened: bool,
    mutated: bool,
    /// Finding #3: set when a replace commit fails so `run_copy` retains the
    /// recoverable staging tree instead of deleting it.
    retain_stage_for_recovery: bool,
    removed: bool,
}

impl<'a> RemoteSink<'a> {
    pub async fn open(
        t: &'a dyn SftpTransport,
        dst_dir: &str,
        tag: &str,
    ) -> Result<Self, BrowserError> {
        let stage_name = stage_dir_name(tag);
        let stage = join_remote(dst_dir, &stage_name);
        // SFTP mkdir fails if the name exists — exclusivity. A planted
        // lookalike at the (64-bit random) name therefore blocks the copy
        // instead of receiving writes.
        t.mkdir(&stage, 0o700).await.map_err(|mut e| {
            if e.kind == ErrorKind::Exists {
                e.message = format!("Can't write there ({} already exists)", stage_name);
            }
            e
        })?;
        // Holistic Finding #17: establish cleanup ownership immediately after
        // `mkdir` so any subsequent `lstat`/`read_dir` failure runs awaited
        // non-recursive cleanup (or discloses the exact retained staging path
        // with `destination_changed = true`).
        let sink = Self {
            t,
            dst_dir: dst_dir.to_string(),
            stage_name,
            stage,
            stack: vec![(String::new(), 0, 0)],
            manifest: BTreeMap::new(),
            deferred_dirs: BTreeMap::new(),
            writer: None,
            writer_rel: String::new(),
            resume_complete_rel: None,
            last_staged_path: None,
            verified_all_files: true,
            resumable: false,
            reopened: false,
            mutated: false,
            retain_stage_for_recovery: false,
            removed: false,
        };
        // Verify what the attrs allow: a real directory (not a symlink), and
        // empty. (SFTP attrs carry no uid on most servers — owner verification
        // is the local-only invariant, §6.4 ceiling.)
        let st = match sink.t.lstat(&sink.stage).await {
            Ok(st) => st,
            Err(e) => return Err(sink.cleanup_unverified_stage(e).await),
        };
        let ok_dir = st
            .as_ref()
            .map(|s| s.is_dir && !s.is_symlink)
            .unwrap_or(false);
        if !ok_dir {
            if st.is_some() {
                // Name was swapped for a non-directory or symlink: refuse to
                // remove a foreign object and disclose the retained path.
                return Err(BrowserError::new(
                    ErrorKind::Other,
                    format!(
                        "The copy's new folder changed before anything was written (retained '{}')",
                        sink.stage
                    ),
                )
                .with_destination_changed(true));
            }
            return Err(BrowserError::new(
                ErrorKind::Other,
                "The copy's new folder changed before anything was written",
            ));
        }
        let entries = match sink.t.read_dir(&sink.stage).await {
            Ok(entries) => entries,
            Err(e) => return Err(sink.cleanup_unverified_stage(e).await),
        };
        let non_empty = entries.iter().any(|e| e.name != "." && e.name != "..");
        if non_empty {
            // Non-empty directory: never remove foreign contents; disclose path.
            return Err(BrowserError::new(
                ErrorKind::Other,
                format!(
                    "The copy's new folder was swapped for another one, so nothing was copied (retained '{}')",
                    sink.stage
                ),
            )
            .with_destination_changed(true));
        }
        Ok(sink)
    }

    /// Open or reopen a resumable SFTP staging directory bound to `txid`
    /// via a `.tailfiles-txid` marker inside the staging directory.
    pub async fn open_resumable(
        t: &'a dyn SftpTransport,
        dst_dir: &str,
        tag: &str,
        txid: &str,
    ) -> Result<Self, BrowserError> {
        validate_txid(txid)?;
        let stage_name = stage_dir_name(tag);
        let stage = join_remote(dst_dir, &stage_name);
        let marker_path = join_remote(&stage, TXID_MARKER_NAME);
        match t.mkdir(&stage, 0o700).await {
            Ok(()) => {
                let mut sink = Self {
                    t,
                    dst_dir: dst_dir.to_string(),
                    stage_name,
                    stage,
                    stack: vec![(String::new(), 0, 0)],
                    manifest: BTreeMap::new(),
                    deferred_dirs: BTreeMap::new(),
                    writer: None,
                    writer_rel: String::new(),
                    resume_complete_rel: None,
                    last_staged_path: None,
                    verified_all_files: true,
                    resumable: true,
                    reopened: false,
                    mutated: false,
                    retain_stage_for_recovery: false,
                    removed: false,
                };
                let st = match sink.t.lstat(&sink.stage).await {
                    Ok(st) => st,
                    Err(e) => return Err(sink.cleanup_unverified_stage(e).await),
                };
                if !st.is_some_and(|s| s.is_dir && !s.is_symlink) {
                    return Err(sink
                        .cleanup_unverified_stage(BrowserError::other(
                            "The copy's new folder changed before anything was written",
                        ))
                        .await);
                }
                let mut w = match sink.t.create_exclusive(&marker_path, 0o600).await {
                    Ok(w) => w,
                    Err(e) => return Err(sink.cleanup_unverified_stage(e).await),
                };
                let data = format!("{txid}\n");
                let wr = w.write_all(data.as_bytes()).await;
                let cl = w.close().await;
                if let Err(e) = wr.and(cl) {
                    let _ = sink.t.remove_file(&marker_path).await;
                    return Err(sink.cleanup_unverified_stage(e).await);
                }
                sink.record_staged(TXID_MARKER_NAME, StagedKind::File);
                Ok(sink)
            }
            Err(e) if e.kind == ErrorKind::Exists => {
                // Reopen existing resumable stage only after verifying real dir
                // + matching regular `.tailfiles-txid` marker.
                let st = t.lstat(&stage).await?;
                if !st.is_some_and(|s| s.is_dir && !s.is_symlink) {
                    return Err(BrowserError::other(
                        "Existing remote stage is not a valid directory",
                    ));
                }
                let mst = t.lstat(&marker_path).await?;
                if !mst.is_some_and(|s| s.is_regular && !s.is_symlink && s.size <= 256) {
                    return Err(BrowserError::other(
                        "Existing remote stage failed .tailfiles-txid marker check",
                    ));
                }
                let mut reader = t.open_read(&marker_path).await?;
                let mut buf = vec![0u8; 256];
                let n = reader.read(&mut buf).await;
                let close = reader.close().await;
                let n = n?;
                close?;
                let text = std::str::from_utf8(&buf[..n])
                    .map_err(|_| {
                        BrowserError::other("Remote .tailfiles-txid marker is invalid UTF-8")
                    })?
                    .trim_end_matches(['\r', '\n']);
                if text != txid {
                    return Err(BrowserError::other(
                        "Existing remote stage .tailfiles-txid marker does not match",
                    ));
                }
                let mut sink = Self {
                    t,
                    dst_dir: dst_dir.to_string(),
                    stage_name,
                    stage,
                    stack: vec![(String::new(), 0, 0)],
                    manifest: BTreeMap::new(),
                    deferred_dirs: BTreeMap::new(),
                    writer: None,
                    writer_rel: String::new(),
                    resume_complete_rel: None,
                    last_staged_path: None,
                    verified_all_files: true,
                    resumable: true,
                    reopened: true,
                    mutated: false,
                    retain_stage_for_recovery: false,
                    removed: false,
                };
                sink.record_staged(TXID_MARKER_NAME, StagedKind::File);
                Ok(sink)
            }
            Err(e) => Err(e),
        }
    }

    /// Awaited non-recursive cleanup for `RemoteSink::open` init failures
    /// after `mkdir` succeeded (Holistic Finding #17). SFTP `rmdir` is strictly
    /// non-recursive and fails if the target is non-empty or non-directory.
    async fn cleanup_unverified_stage(&self, primary: BrowserError) -> BrowserError {
        match self.t.remove_dir(&self.stage).await {
            Ok(()) => primary,
            Err(e) if e.kind == ErrorKind::Notfound => primary,
            Err(rm_err) => BrowserError::new(
                primary.kind,
                format!(
                    "{} (staging cleanup failed; retained '{}': {})",
                    primary.message, self.stage, rm_err
                ),
            )
            .with_destination_changed(true),
        }
    }

    fn record_staged(&mut self, rel: &str, kind: StagedKind) {
        let (parent, name) = match rel.rsplit_once('/') {
            Some((p, n)) => (p, n),
            None => ("", rel),
        };
        if !valid_staged_component(name) {
            return;
        }
        let children = self.manifest.entry(parent.to_string()).or_default();
        if !children.iter().any(|c| c.name == name) {
            children.push(StagedChild {
                name: name.to_string(),
                kind,
            });
        }
    }

    /// Audit Bug #37: does the staged manifest subtree rooted at `top_name`
    /// contain any regular file? Checked before any destination mutation when
    /// keep-mode targets an SFTP server lacking `hardlink@openssh.com`.
    fn manifest_subtree_has_file(&self, top_name: &str) -> bool {
        let Some(top_children) = self.manifest.get("") else {
            return false;
        };
        let Some(entry) = top_children.iter().find(|c| c.name == top_name) else {
            return false;
        };
        match entry.kind {
            StagedKind::File => true,
            StagedKind::Symlink => false,
            StagedKind::Dir => {
                let mut queue = vec![top_name.to_string()];
                while let Some(dir_rel) = queue.pop() {
                    if let Some(children) = self.manifest.get(&dir_rel) {
                        for c in children {
                            match c.kind {
                                StagedKind::File => return true,
                                StagedKind::Dir => queue.push(format!("{dir_rel}/{}", c.name)),
                                StagedKind::Symlink => {}
                            }
                        }
                    }
                }
                false
            }
        }
    }

    fn staged(&self, rel: &str) -> String {
        join_remote(&self.stage, rel)
    }

    async fn align(&mut self, rel: &str) -> Result<(), BrowserError> {
        let parent = match rel.rsplit_once('/') {
            Some((p, _)) => p.to_string(),
            None => String::new(),
        };
        while self.stack.len() > 1
            && self.stack.last().map(|e| e.0.as_str()) != Some(parent.as_str())
        {
            self.pop().await?;
        }
        if self.stack.last().map(|e| e.0.as_str()) != Some(parent.as_str()) {
            return Err(BrowserError::new(
                ErrorKind::Other,
                format!("Unexpected item in the copy: {rel}"),
            ));
        }
        Ok(())
    }

    async fn pop(&mut self) -> Result<(), BrowserError> {
        if self.stack.len() <= 1 {
            return Ok(());
        }
        let (rel, mode, mtime) = self.stack.pop().expect("len > 1");
        // Finding #22: keep staged dirs 0700 until placement/cleanup finish;
        // retain desired attrs separately and apply once finalized.
        self.deferred_dirs.insert(rel, (mode, mtime));
        Ok(())
    }

    async fn apply_deferred_dir_attrs(&self, staged_rel: &str, final_dst_path: &str) {
        if let Some(&(mode, mtime)) = self.deferred_dirs.get(staged_rel) {
            if self
                .t
                .set_attrs(final_dst_path, Some(mode), Some(mtime))
                .await
                .is_err()
            {
                log::debug!("browser copy: setstat ignored for placed dir {staged_rel}");
            }
        }
    }

    /// Finding #4 (Decision 2A): atomic placement into an absent destination.
    /// Keep-mode never falls back to vanilla `SSH_FXP_RENAME` after `lstat`:
    /// - Regular files: `hardlink@openssh.com` (`EEXIST` atomic) + staged unlink;
    ///   fails closed with `ErrorKind::Unsupported` if hardlink is absent or
    ///   unsupported by the server.
    /// - Directories: `SSH_FXP_MKDIR` (`EEXIST` atomic) + recursive atomic
    ///   child placement + deferred `set_attrs` + staged `remove_dir`.
    /// - Symlinks: `read_link` + `SSH_FXP_SYMLINK` (`EEXIST` atomic) + staged
    ///   unlink.
    #[allow(clippy::too_many_arguments)]
    fn place_no_exists<'s>(
        &'s mut self,
        staged_rel: String,
        dst_path: String,
        staged_is_dir: bool,
        staged_is_symlink: bool,
        replace_allowed: bool,
        cancel: &'s CancellationToken,
        errors: &'s mut Vec<(String, String)>,
        conflicts: &'s mut Vec<String>,
        depth: usize,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), BrowserError>> + Send + 's>>
    {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(BrowserError::new(ErrorKind::Other, "Cancelled")
                    .with_destination_changed(self.mutated));
            }
            let src_path = self.staged(&staged_rel);
            if staged_is_dir {
                if depth >= MAX_DEPTH {
                    conflicts.push(staged_rel);
                    return Ok(());
                }
                match self.t.mkdir(&dst_path, 0o700).await {
                    Ok(()) => {
                        self.mutated = true;
                        let children = self.manifest.get(&staged_rel).cloned().unwrap_or_default();
                        for c in children {
                            if cancel.is_cancelled() {
                                return Err(BrowserError::new(ErrorKind::Other, "Cancelled")
                                    .with_destination_changed(self.mutated));
                            }
                            let child_rel = format!("{staged_rel}/{}", c.name);
                            let child_dst = join_remote(&dst_path, &c.name);
                            self.place_no_exists(
                                child_rel,
                                child_dst,
                                c.kind == StagedKind::Dir,
                                c.kind == StagedKind::Symlink,
                                replace_allowed,
                                cancel,
                                &mut *errors,
                                &mut *conflicts,
                                depth + 1,
                            )
                            .await?;
                        }
                        self.apply_deferred_dir_attrs(&staged_rel, &dst_path).await;
                        let _ = self.t.remove_dir(&src_path).await;
                    }
                    Err(e) if e.kind == ErrorKind::Exists => {
                        conflicts.push(staged_rel);
                    }
                    Err(e) => {
                        if self.t.lstat(&dst_path).await?.is_some() {
                            conflicts.push(staged_rel);
                        } else {
                            errors.push((staged_rel, format!("mkdir: {e}")));
                        }
                    }
                }
                return Ok(());
            }

            if staged_is_symlink {
                let target = self.t.read_link(&src_path).await?;
                match self.t.symlink(&target, &dst_path).await {
                    Ok(()) => {
                        self.mutated = true;
                        if let Err(e) = self.t.remove_file(&src_path).await {
                            errors.push((staged_rel, format!("staged unlink: {e}")));
                        }
                    }
                    Err(e) if e.kind == ErrorKind::Exists => {
                        conflicts.push(staged_rel);
                    }
                    Err(e) => {
                        if self.t.lstat(&dst_path).await?.is_some() {
                            conflicts.push(staged_rel);
                        } else {
                            errors.push((staged_rel, format!("symlink placement: {e}")));
                        }
                    }
                }
                return Ok(());
            }

            // Regular file: require atomic hardlink@openssh.com; refuse unsafe
            // keep-mode commits if the server lacks working hardlink support.
            if remote_tier(self.t.has_hardlink()) != RemoteTier::HardlinkNoReplace {
                if replace_allowed {
                    return self.place_new_consented_file(&src_path, &dst_path).await;
                }
                return Err(BrowserError::unsupported(
                    "the remote server lacks atomic no-replace placement (no Perl agent and no \
                     hardlink@openssh.com support); refusing unsafe keep-mode copy",
                )
                .with_destination_changed(self.mutated));
            }
            match self.t.hardlink(&src_path, &dst_path).await {
                Ok(()) => {
                    self.mutated = true;
                    if let Err(e) = self.t.remove_file(&src_path).await {
                        errors.push((staged_rel, format!("staged unlink: {e}")));
                    }
                }
                Err(e) if e.kind == ErrorKind::Unsupported => {
                    if replace_allowed {
                        return self.place_new_consented_file(&src_path, &dst_path).await;
                    }
                    return Err(BrowserError::unsupported(
                        "the remote server advertised hardlink@openssh.com but refused it; \
                         refusing unsafe keep-mode copy",
                    )
                    .with_destination_changed(self.mutated));
                }
                Err(_) => {
                    if self.t.lstat(&dst_path).await?.is_some() {
                        conflicts.push(staged_rel);
                    } else {
                        errors.push((
                            staged_rel,
                            "hardlink placement refused by the server".to_string(),
                        ));
                    }
                }
            }
            Ok(())
        })
    }

    /// An absent destination needs no backup. Explicit Replace consent allows
    /// rename on servers without hardlink support; keep-mode never enters here.
    async fn place_new_consented_file(&mut self, src: &str, dst: &str) -> Result<(), BrowserError> {
        self.mutated = true;
        let result = if self.t.has_posix_rename() {
            match self.t.posix_rename(src, dst).await {
                Err(e) if e.kind == ErrorKind::Unsupported => self.t.rename(src, dst).await,
                other => other,
            }
        } else {
            self.t.rename(src, dst).await
        };
        result.map_err(|e| {
            self.retain_stage_for_recovery = true;
            e.with_destination_changed(true)
        })
    }

    /// Finding #3 (Decision 2A): atomic or recoverable-backup replacement for a
    /// non-directory item under explicit Replace consent. Never unlinks `dst_path`
    /// before a safe commit:
    /// 1. When `posix-rename@openssh.com` is advertised, uses atomic `posix_rename`.
    /// 2. Otherwise renames existing `dst_path` to a unique sibling backup,
    ///    places the staged item into `dst_path`, removes the backup only after
    ///    commit succeeds, and rolls back `backup -> dst_path` while retaining
    ///    recoverable staging if placement fails.
    async fn replace_non_dir_safe(
        &mut self,
        staged_rel: &str,
        dst_path: &str,
        staged_is_symlink: bool,
        errors: &mut Vec<(String, String)>,
    ) -> Result<(), BrowserError> {
        let src_path = self.staged(staged_rel);
        if self.t.has_posix_rename() {
            match self.t.posix_rename(&src_path, dst_path).await {
                Ok(()) => {
                    self.mutated = true;
                    return Ok(());
                }
                Err(e) if e.kind == ErrorKind::Unsupported => {
                    // Server advertised posix-rename but refused it; fall
                    // through to recoverable backup-rename rollback below.
                }
                Err(e) => {
                    self.retain_stage_for_recovery = true;
                    errors.push((
                        staged_rel.to_string(),
                        format!("atomic replace failed: {e}"),
                    ));
                    return Ok(());
                }
            }
        }

        // Recoverable backup-rename + commit + rollback transaction.
        let parent = match dst_path.rsplit_once('/') {
            Some(("", _)) => "/",
            Some((p, _)) => p,
            None => "",
        };
        let backup_tag = crate::browser::transfer::new_stage_tag();
        let backup_path = join_remote(parent, &format!(".tailfiles-bak-{backup_tag}"));
        if let Err(e) = self.t.rename(dst_path, &backup_path).await {
            self.retain_stage_for_recovery = true;
            errors.push((
                staged_rel.to_string(),
                format!("replace backup rename: {e}"),
            ));
            return Ok(());
        }

        let commit_res: Result<(), BrowserError> = if staged_is_symlink {
            match self.t.read_link(&src_path).await {
                Ok(target) => match self.t.symlink(&target, dst_path).await {
                    Ok(()) => {
                        let _ = self.t.remove_file(&src_path).await;
                        Ok(())
                    }
                    Err(e) => Err(e),
                },
                Err(e) => Err(e),
            }
        } else if self.t.has_hardlink() {
            match self.t.hardlink(&src_path, dst_path).await {
                Ok(()) => {
                    let _ = self.t.remove_file(&src_path).await;
                    Ok(())
                }
                Err(e) if e.kind == ErrorKind::Unsupported => {
                    self.t.rename(&src_path, dst_path).await
                }
                Err(e) => Err(e),
            }
        } else {
            self.t.rename(&src_path, dst_path).await
        };

        match commit_res {
            Ok(()) => {
                self.mutated = true;
                if let Err(e) = self.t.remove_file(&backup_path).await {
                    if e.kind != ErrorKind::Notfound {
                        log::warn!(
                            "browser copy: replaced '{}' but failed to remove backup '{}': {}",
                            dst_path,
                            backup_path,
                            e
                        );
                        // Holistic Finding #19: surface failed sibling backup
                        // removal with its exact retained path instead of
                        // returning silent Ok.
                        errors.push((
                            staged_rel.to_string(),
                            format!(
                                "replaced target, but failed to remove backup '{backup_path}': {e}"
                            ),
                        ));
                    }
                }
            }
            Err(commit_err) => {
                self.retain_stage_for_recovery = true;
                match self.t.rename(&backup_path, dst_path).await {
                    Ok(()) => {
                        errors.push((
                            staged_rel.to_string(),
                            format!("replace commit failed (original restored): {commit_err}"),
                        ));
                    }
                    Err(rb_err) => {
                        self.mutated = true;
                        errors.push((
                            staged_rel.to_string(),
                            format!(
                                "replace commit failed ({commit_err}) and rollback from \
                                 '{backup_path}' failed ({rb_err})"
                            ),
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    /// Replace path (explicit consent): merge dirs or atomically/recoverably
    /// replace files/links without unlinking the target before a safe commit.
    async fn place_replace(
        &mut self,
        staged_rel: &str,
        dst_path: &str,
        dst: &crate::browser::transport::RemoteNode,
        cancel: &CancellationToken,
        errors: &mut Vec<(String, String)>,
        conflicts: &mut Vec<String>,
    ) -> Result<(), BrowserError> {
        if cancel.is_cancelled() {
            return Err(BrowserError::new(ErrorKind::Other, "Cancelled")
                .with_destination_changed(self.mutated));
        }
        let staged = self
            .t
            .lstat(&self.staged(staged_rel))
            .await?
            .ok_or_else(|| BrowserError::other("staged item vanished"))?;
        let mine_dir = staged.is_dir && !staged.is_symlink;
        let theirs_dir = dst.is_dir && !dst.is_symlink;
        let action = match (mine_dir, theirs_dir) {
            (true, true) => PlaceAction::MergeDirs,
            (false, false) => PlaceAction::ReplaceAtomic,
            // A folder can only replace a folder, and a file a file or link.
            _ => PlaceAction::Conflict,
        };
        match action {
            PlaceAction::MergeDirs => {
                self.merge_dirs(
                    staged_rel.to_string(),
                    dst_path.to_string(),
                    cancel,
                    conflicts,
                    errors,
                    0,
                )
                .await?;
            }
            PlaceAction::ReplaceAtomic => {
                self.replace_non_dir_safe(staged_rel, dst_path, staged.is_symlink, errors)
                    .await?;
            }
            _ => conflicts.push(staged_rel.to_string()),
        }
        Ok(())
    }

    /// Recursive dir merge under replace consent (plugin's place_local merge
    /// branch, SFTP tier). Depth-capped. Boxed: recursive async fn (E0733).
    fn merge_dirs<'s>(
        &'s mut self,
        staged_rel: String,
        dst_path: String,
        cancel: &'s CancellationToken,
        conflicts: &'s mut Vec<String>,
        errors: &'s mut Vec<(String, String)>,
        depth: usize,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), BrowserError>> + Send + 's>>
    {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(BrowserError::new(ErrorKind::Other, "Cancelled")
                    .with_destination_changed(self.mutated));
            }
            if depth >= MAX_DEPTH {
                conflicts.push(staged_rel);
                return Ok(());
            }
            let src_path = self.staged(&staged_rel);
            let children = self.manifest.get(&staged_rel).cloned().unwrap_or_default();
            for c in children {
                if cancel.is_cancelled() {
                    return Err(BrowserError::new(ErrorKind::Other, "Cancelled")
                        .with_destination_changed(self.mutated));
                }
                let child_rel = format!("{staged_rel}/{}", c.name);
                let child_dst = join_remote(&dst_path, &c.name);
                let c_is_dir = c.kind == StagedKind::Dir;
                let c_is_symlink = c.kind == StagedKind::Symlink;
                match self.t.lstat(&child_dst).await? {
                    None => {
                        self.place_no_exists(
                            child_rel,
                            child_dst,
                            c_is_dir,
                            c_is_symlink,
                            true,
                            cancel,
                            &mut *errors,
                            &mut *conflicts,
                            depth + 1,
                        )
                        .await?;
                    }
                    Some(existing) => {
                        let ex_is_dir = existing.is_dir && !existing.is_symlink;
                        if ex_is_dir && c_is_dir {
                            self.merge_dirs(
                                child_rel,
                                child_dst,
                                cancel,
                                &mut *conflicts,
                                &mut *errors,
                                depth + 1,
                            )
                            .await?;
                        } else if !ex_is_dir && !c_is_dir {
                            self.replace_non_dir_safe(
                                &child_rel,
                                &child_dst,
                                c_is_symlink,
                                &mut *errors,
                            )
                            .await?;
                        } else {
                            conflicts.push(child_rel);
                        }
                    }
                }
            }
            self.apply_deferred_dir_attrs(&staged_rel, &dst_path).await;
            // The merged staging dir itself is now empty — drop it.
            let _ = self.t.remove_dir(&src_path).await;
            Ok(())
        })
    }

    /// Remove every entry recorded in the sink's own staging manifest
    /// bottom-up (Holistic Finding #18 / Decision 3A), ensuring literal
    /// `U+FFFD` filenames are cleaned up reliably.
    fn remove_manifest_tree<'s>(
        &'s self,
        parent_rel: String,
        depth: usize,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), BrowserError>> + Send + 's>>
    {
        Box::pin(async move {
            if depth > MAX_DEPTH {
                return Err(BrowserError::other("staging cleanup exceeded max depth"));
            }
            let Some(children) = self.manifest.get(&parent_rel) else {
                return Ok(());
            };
            let mut first_err: Option<BrowserError> = None;
            let parent_path = if parent_rel.is_empty() {
                self.stage.clone()
            } else {
                self.staged(&parent_rel)
            };
            for c in children {
                let child_rel = if parent_rel.is_empty() {
                    c.name.clone()
                } else {
                    format!("{parent_rel}/{}", c.name)
                };
                let child_path = self.staged(&child_rel);
                if c.kind == StagedKind::Dir {
                    if let Err(err) = self.remove_manifest_tree(child_rel, depth + 1).await {
                        if first_err.is_none() {
                            first_err = Some(err);
                        }
                    }
                    if let Err(err) = self.t.remove_dir(&child_path).await {
                        if err.kind != ErrorKind::Notfound {
                            let _ = self.t.set_attrs(&parent_path, Some(0o700), None).await;
                            let _ = self.t.set_attrs(&child_path, Some(0o700), None).await;
                            if let Err(err2) = self.t.remove_dir(&child_path).await {
                                if err2.kind != ErrorKind::Notfound && first_err.is_none() {
                                    first_err = Some(err2);
                                }
                            }
                        }
                    }
                } else if let Err(err) = self.t.remove_file(&child_path).await {
                    if err.kind != ErrorKind::Notfound {
                        if let Err(err2) = self.t.remove_dir(&child_path).await {
                            if err2.kind != ErrorKind::Notfound && first_err.is_none() {
                                first_err = Some(err);
                            }
                        }
                    }
                }
            }
            match first_err {
                Some(e) => Err(e),
                None => Ok(()),
            }
        })
    }

    /// Recursively remove our own staging tree (cleanup on every exit path).
    /// Finding #24 + Holistic #18: propagates traversal/unlink/rmdir errors,
    /// restores owner-writable `0700` on read-only staged dirs if needed, and
    /// accepts literal `U+FFFD` staged components.
    fn remove_tree<'s>(
        &'s self,
        path: String,
        depth: usize,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), BrowserError>> + Send + 's>>
    {
        Box::pin(async move {
            if depth > MAX_DEPTH {
                return Err(BrowserError::other("staging cleanup exceeded max depth"));
            }
            let entries = match self.t.read_dir(&path).await {
                Ok(e) => e,
                Err(e) if e.kind == ErrorKind::Notfound => return Ok(()),
                Err(e) => return Err(e),
            };
            let mut first_err: Option<BrowserError> = None;
            for e in entries {
                if !valid_staged_component(&e.name) {
                    continue;
                }
                let child = join_remote(&path, &e.name);
                if e.is_dir && !e.is_symlink {
                    if let Err(err) = self.remove_tree(child.clone(), depth + 1).await {
                        if first_err.is_none() {
                            first_err = Some(err);
                        }
                    }
                    if let Err(err) = self.t.remove_dir(&child).await {
                        if err.kind != ErrorKind::Notfound {
                            // Retry once after ensuring owner-writable perms on the parent/child.
                            let _ = self.t.set_attrs(&path, Some(0o700), None).await;
                            let _ = self.t.set_attrs(&child, Some(0o700), None).await;
                            if let Err(err2) = self.t.remove_dir(&child).await {
                                if err2.kind != ErrorKind::Notfound && first_err.is_none() {
                                    first_err = Some(err2);
                                }
                            }
                        }
                    }
                } else if let Err(err) = self.t.remove_file(&child).await {
                    if err.kind != ErrorKind::Notfound {
                        // Windows-style link fallback: RMDIR removes link-only.
                        if let Err(err2) = self.t.remove_dir(&child).await {
                            if err2.kind != ErrorKind::Notfound && first_err.is_none() {
                                first_err = Some(err);
                            }
                        }
                    }
                }
            }
            match first_err {
                Some(e) => Err(e),
                None => Ok(()),
            }
        })
    }
}

#[async_trait]
impl CopySink for RemoteSink<'_> {
    async fn dir_begin(&mut self, rel: &str, mode: u32, mtime: i64) -> Result<(), BrowserError> {
        if self.stack.len() > MAX_DEPTH {
            return Err(BrowserError::new(
                ErrorKind::Other,
                format!("{rel} has folders nested more than {MAX_DEPTH} deep"),
            ));
        }
        if rel == TXID_MARKER_NAME {
            return Err(BrowserError::other(format!(
                "Unexpected item in the copy: {rel}"
            )));
        }
        self.align(rel).await?;
        let path = self.staged(rel);
        match self.t.mkdir(&path, 0o700).await {
            Ok(()) => {}
            Err(e) if self.resumable && e.kind == ErrorKind::Exists => {
                let st = self.t.lstat(&path).await?;
                if !st.is_some_and(|s| s.is_dir && !s.is_symlink) {
                    return Err(BrowserError::other(format!(
                        "staged directory {rel} changed during resume"
                    )));
                }
            }
            Err(e) => return Err(e),
        }
        self.record_staged(rel, StagedKind::Dir);
        self.stack.push((rel.to_string(), mode, mtime));
        Ok(())
    }

    async fn dir_end(&mut self) -> Result<(), BrowserError> {
        self.pop().await
    }

    async fn file_begin(&mut self, rel: &str, _meta: &FileMeta) -> Result<(), BrowserError> {
        // `_meta` is the exec-agent's up-front size channel; the SFTP sink
        // enforces the planned size in `stream_plan` and applies attrs at
        // file_end (best effort — servers may ignore SETSTAT).
        if rel == TXID_MARKER_NAME {
            return Err(BrowserError::other(format!(
                "Unexpected item in the copy: {rel}"
            )));
        }
        self.align(rel).await?;
        let path = self.staged(rel);
        // Exclusive create (CREATE|EXCLUDE): a case-variant or exact clash
        // inside staging fails here rather than clobbering. In resumable mode,
        // replace a previously staged partial regular file owned by this stage.
        let writer = match self.t.create_exclusive(&path, 0o600).await {
            Ok(w) => w,
            Err(e) if self.resumable && e.kind == ErrorKind::Exists => {
                let st = self.t.lstat(&path).await?;
                if !st.is_some_and(|s| s.is_regular && !s.is_symlink) {
                    return Err(BrowserError::other(format!(
                        "staged file {rel} changed during resume"
                    )));
                }
                self.t.remove_file(&path).await?;
                self.t.create_exclusive(&path, 0o600).await?
            }
            Err(e) => return Err(e),
        };
        self.writer = Some(writer);
        self.resume_complete_rel = None;
        self.last_staged_path = None;
        self.record_staged(rel, StagedKind::File);
        self.writer_rel = rel.to_string();
        Ok(())
    }

    async fn file_resume_begin(
        &mut self,
        rel: &str,
        meta: &FileMeta,
        offset: u64,
        prefix_sha256: &str,
    ) -> Result<(), BrowserError> {
        if rel == TXID_MARKER_NAME {
            return Err(BrowserError::other(format!(
                "Unexpected item in the copy: {rel}"
            )));
        }
        if offset > meta.size {
            return Err(BrowserError::other(format!(
                "resume offset {offset} exceeds file size {} for {rel}",
                meta.size
            )));
        }
        let norm_prefix = validate_sha256_hex(prefix_sha256)?;
        if offset == 0 {
            if norm_prefix != EMPTY_SHA256_HEX {
                return Err(BrowserError::other(format!(
                    "resume prefix sha256 mismatch for {rel}"
                ))
                .with_agent_rc(AGENT_RC_RESUME_MISMATCH));
            }
            return self.file_begin(rel, meta).await;
        }
        self.align(rel).await?;
        let path = self.staged(rel);
        let st = self.t.lstat(&path).await?;
        let Some(st) = st else {
            return Err(BrowserError::other(format!(
                "resume prefix mismatch: missing staged {rel}"
            ))
            .with_agent_rc(AGENT_RC_RESUME_MISMATCH));
        };
        if !st.is_regular || st.is_symlink || st.size < offset || st.size > meta.size {
            return Err(BrowserError::other(format!(
                "resume prefix mismatch: staged {rel} has unexpected type or length ({} vs offset {offset}, size {})",
                st.size, meta.size
            ))
            .with_agent_rc(AGENT_RC_RESUME_MISMATCH));
        }

        // Verify staged `[0..offset)` SHA-256: use zero-download server-side
        // `check_file_sha256` when the staged file is exactly `offset` bytes
        // and the server supports it; otherwise read `[0..offset)` via SFTP.
        let mut verified_prefix = false;
        if st.size == offset && self.supports_end_to_end_hash() {
            if let Some(remote_hex) = self.t.check_file_sha256(&path).await? {
                if !remote_hex.eq_ignore_ascii_case(&norm_prefix) {
                    return Err(BrowserError::other(format!(
                        "resume prefix sha256 mismatch for {rel}"
                    ))
                    .with_agent_rc(AGENT_RC_RESUME_MISMATCH));
                }
                verified_prefix = true;
            }
        }
        if !verified_prefix {
            let mut reader = self.t.open_read(&path).await?;
            let mut hasher = Sha256::new();
            let mut buf = vec![0u8; CHUNK];
            let mut left = offset;
            let mut read_err: Option<BrowserError> = None;
            while left > 0 {
                let want = std::cmp::min(buf.len() as u64, left) as usize;
                match reader.read(&mut buf[..want]).await {
                    Ok(0) => {
                        read_err = Some(
                            BrowserError::other(format!(
                                "resume prefix mismatch: unexpected EOF reading staged {rel}"
                            ))
                            .with_agent_rc(AGENT_RC_RESUME_MISMATCH),
                        );
                        break;
                    }
                    Ok(n) => {
                        hasher.update(&buf[..n]);
                        left -= n as u64;
                    }
                    Err(e) => {
                        read_err = Some(e);
                        break;
                    }
                }
            }
            let close_res = reader.close().await;
            if let Some(err) = read_err {
                return Err(err);
            }
            close_res?;
            let got = sha256_hex_bytes(&hasher.finalize());
            if got != norm_prefix {
                return Err(BrowserError::other(format!(
                    "resume prefix sha256 mismatch for {rel}"
                ))
                .with_agent_rc(AGENT_RC_RESUME_MISMATCH));
            }
        }

        if offset == meta.size {
            self.writer = None;
            self.writer_rel.clear();
            self.resume_complete_rel = Some(rel.to_string());
        } else {
            let writer = self.t.open_write_resume(&path, offset).await?;
            self.writer = Some(writer);
            self.writer_rel = rel.to_string();
            self.resume_complete_rel = None;
        }
        self.last_staged_path = None;
        self.record_staged(rel, StagedKind::File);
        Ok(())
    }

    async fn file_chunk(&mut self, data: &[u8]) -> Result<(), BrowserError> {
        let w = self
            .writer
            .as_mut()
            .ok_or_else(|| BrowserError::other("no staged file open"))?;
        // Stream without an extra per-256 KiB flush() RTT barrier; close()
        // drains and confirms all writes at file_end.
        w.write_all(data).await
    }

    async fn file_end(&mut self, mode: u32, mtime: i64) -> Result<(), BrowserError> {
        let rel = if let Some(rel) = self.resume_complete_rel.take() {
            rel
        } else {
            let mut w = self
                .writer
                .take()
                .ok_or_else(|| BrowserError::other("no staged file open"))?;
            let rel = std::mem::take(&mut self.writer_rel);
            // Flush once at file_end (never per 256 KiB chunk!) before closing.
            let flush_res = w.flush().await;
            let close_res = w.close().await;
            flush_res?;
            close_res?;
            rel
        };
        // Source mode/date best effort (fidelity; servers may ignore).
        // FILES masked 0o777 (W1): setuid/setgid/sticky never propagate.
        let path = self.staged(&rel);
        if self
            .t
            .set_attrs(&path, Some(mode & 0o777), Some(mtime))
            .await
            .is_err()
        {
            log::debug!("browser copy: setstat ignored for staged file {rel}");
        }
        self.last_staged_path = Some(path);
        Ok(())
    }

    async fn file_verify_sha256(&mut self, sha256_hex: &str) -> Result<(), BrowserError> {
        let norm = validate_sha256_hex(sha256_hex)?;
        let Some(path) = self.last_staged_path.as_deref() else {
            return Ok(());
        };
        match self.t.check_file_sha256(path).await? {
            Some(remote_hex) => {
                if !remote_hex.eq_ignore_ascii_case(&norm) {
                    let _ = self.t.remove_file(path).await;
                    return Err(BrowserError::checksum_mismatch(format!(
                        "SHA-256 checksum mismatch for staged file: expected {norm}, got {remote_hex}"
                    ))
                    .with_agent_rc(AGENT_RC_CHECKSUM_MISMATCH));
                }
                Ok(())
            }
            None => {
                self.verified_all_files = false;
                Ok(())
            }
        }
    }

    async fn symlink(&mut self, rel: &str, target: &str) -> Result<bool, BrowserError> {
        if rel == TXID_MARKER_NAME {
            return Err(BrowserError::other(format!(
                "Unexpected item in the copy: {rel}"
            )));
        }
        self.align(rel).await?;
        let path = self.staged(rel);
        let res = match self.t.symlink(target, &path).await {
            Err(e) if self.resumable && e.kind == ErrorKind::Exists => {
                if self
                    .t
                    .lstat(&path)
                    .await
                    .ok()
                    .flatten()
                    .is_some_and(|s| s.is_symlink)
                {
                    let _ = self.t.remove_file(&path).await;
                    self.t.symlink(target, &path).await
                } else {
                    Err(e)
                }
            }
            other => other,
        };
        match res {
            Ok(()) => {
                self.record_staged(rel, StagedKind::Symlink);
                Ok(true)
            }
            Err(e) => {
                // A destination that can't hold links skips+counts them
                // (visible in the done event), never fails the whole copy
                // and never silently drops.
                log::info!("browser copy: symlink {rel} skipped ({e})");
                Ok(false)
            }
        }
    }

    fn may_have_changed_destination(&self) -> bool {
        self.mutated
    }

    fn retained_stage_for_recovery(&self) -> Option<&str> {
        if self.retain_stage_for_recovery {
            Some(&self.stage)
        } else {
            None
        }
    }

    fn supports_end_to_end_hash(&self) -> bool {
        transport_advertises_check_file_sha256(self.t)
    }

    fn verification_tier(&self) -> &'static str {
        if self.supports_end_to_end_hash() && self.verified_all_files {
            VERIFIED_END_TO_END
        } else {
            VERIFIED_TRANSPORT_ONLY
        }
    }

    fn supports_resume(&self) -> bool {
        self.resumable
    }

    fn reopened_existing_stage(&self) -> bool {
        self.reopened
    }

    async fn disconnect_preserve_stage(&mut self) -> Result<(), BrowserError> {
        if let Some(w) = self.writer.take() {
            let _ = w.close().await;
        }
        self.removed = true;
        Ok(())
    }

    async fn place_selective(
        &mut self,
        top_names: &[String],
        replace: bool,
        replace_allow: Option<&[String]>,
        cancel: &CancellationToken,
    ) -> Result<(Vec<String>, Vec<(String, String)>), BrowserError> {
        // Close any open staged dir levels first (records deferred dir attrs).
        while self.stack.len() > 1 {
            self.pop().await?;
        }
        // Audit Bug #37: defense-in-depth fail closed BEFORE any destination
        // mutation if this server lacks `hardlink@openssh.com` and any
        // non-replace-allowed item stages a regular file (also checked
        // pre-flight before streaming byte 1 in `transfer::run_copy_single`).
        if remote_keep_requires_hardlink(
            self.t.has_hardlink(),
            replace,
            replace_allow,
            top_names,
            |name| self.manifest_subtree_has_file(name),
        ) {
            return Err(BrowserError::unsupported(
                "the remote server lacks atomic no-replace placement (no Perl agent and no \
                 hardlink@openssh.com support); refusing unsafe keep-mode copy",
            )
            .with_destination_changed(false));
        }
        let mut conflicts = Vec::new();
        let mut errors = Vec::new();
        let result: Result<(), BrowserError> = async {
            for name in top_names {
                if name == TXID_MARKER_NAME {
                    continue;
                }
                if cancel.is_cancelled() {
                    return Err(BrowserError::new(ErrorKind::Other, "Cancelled")
                        .with_destination_changed(self.mutated));
                }
                let item_replace =
                    replace && replace_allow.is_none_or(|allow| allow.iter().any(|a| a == name));
                let dst_path = join_remote(&self.dst_dir, name);
                let staged = match self.t.lstat(&self.staged(name)).await? {
                    Some(st) => st,
                    None => continue, // nothing staged for this name
                };
                match self.t.lstat(&dst_path).await? {
                    None => {
                        let is_dir = staged.is_dir && !staged.is_symlink;
                        self.place_no_exists(
                            name.clone(),
                            dst_path,
                            is_dir,
                            staged.is_symlink,
                            item_replace,
                            cancel,
                            &mut errors,
                            &mut conflicts,
                            0,
                        )
                        .await?;
                    }
                    Some(existing) => {
                        if !item_replace {
                            conflicts.push(name.clone());
                        } else {
                            self.place_replace(
                                name,
                                &dst_path,
                                &existing,
                                cancel,
                                &mut errors,
                                &mut conflicts,
                            )
                            .await?;
                        }
                    }
                }
            }
            Ok(())
        }
        .await;
        result.map_err(|err| super::with_placement_errors(err, &errors))?;
        Ok((conflicts, errors))
    }

    async fn remove(&mut self) -> Result<(), BrowserError> {
        if self.removed {
            return Ok(());
        }
        // Finding #24 + Holistic #18: propagate writer close, manifest + tree
        // removal, and stage rmdir failures, marking `self.removed = true`
        // only once confirmed removed.
        let mut first_err: Option<BrowserError> = None;
        if let Some(w) = self.writer.take() {
            if let Err(e) = w.close().await {
                first_err = Some(e);
            }
        }
        if let Err(e) = self.remove_manifest_tree(String::new(), 0).await {
            if first_err.is_none() {
                first_err = Some(e);
            }
        }
        if let Err(e) = self.remove_tree(self.stage.clone(), 0).await {
            if first_err.is_none() {
                first_err = Some(e);
            }
        }
        if let Err(e) = self.t.remove_dir(&self.stage).await {
            if e.kind != ErrorKind::Notfound && first_err.is_none() {
                first_err = Some(e);
            }
        }
        if let Some(mut e) = first_err {
            e.message = format!("{} (retained staging dir at '{}')", e.message, self.stage);
            return Err(e);
        }
        self.removed = true;
        Ok(())
    }
}

/// Extension map helper for tests/probe: what a server advertised.
/// Human-readable extension summary (probe diagnostics; surfaced in M2 UI).
#[allow(dead_code)]
pub fn extensions_summary(exts: &BTreeMap<String, String>) -> String {
    exts.keys()
        .map(|k| format!("{k}={}", exts.get(k).unwrap_or(&String::new())))
        .collect::<Vec<_>>()
        .join(",")
}

#[cfg(test)]
mod tests {
    //! Platform-neutral remote-side coverage: source-walk probe semantics
    //! (B6-R), RemoteSink staging/placement, and a full stream_plan
    //! roundtrip. These drive ONLY the fake SFTP server — every filesystem
    //! effect lands inside the fixture's temp root — so they also run on
    //! Windows, where the Unix-only local engine (local_side.rs is
    //! `#[cfg(unix)]`, callers fail closed) makes the run_copy-based fake.rs
    //! tests inapplicable.

    use super::*;
    use crate::browser::fake::{temp_root, write_temp_key, FakeConfig, FakeServer};
    use crate::browser::STAGE_PREFIX;
    use std::sync::Arc;

    fn noop_emit() -> Arc<dyn Fn(u8, String, String) + Send + Sync> {
        Arc::new(|_pct, _rate, _file| ())
    }

    /// Staging dirs (anywhere one level under `dir`) that survived — the
    /// cleanup invariant says this must be empty after `sink.remove()`.
    fn stage_leftovers(dir: &std::path::Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .map(|e| e.file_name().to_string_lossy().to_string())
                    .filter(|n| n.starts_with(STAGE_PREFIX))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// B6-R probe semantics at the PLAN level (all platforms): plain Windows
    /// dirs answering generic SSH_FX_FAILURE descend recursively; junctions
    /// (BAD_MESSAGE) and vanished dirs (NO_SUCH_FILE) are skipped + counted,
    /// never descended — without needing a local sink.
    #[tokio::test]
    async fn windows_plan_probe_descends_plain_dirs_skips_reparse_and_vanished() {
        let mut cfg = FakeConfig::openssh(temp_root("planprobe-srv"));
        cfg.banner = "SSH-2.0-OpenSSH_for_Windows_8.1".to_string();
        cfg.simulate_junctions = true;
        cfg.vanish_readlink_for = Some("gone-dir".to_string());
        let srv = FakeServer::start(cfg).await;
        std::fs::create_dir_all(srv.root.join("real/nested")).unwrap();
        std::fs::write(srv.root.join("real/inside.txt"), b"inside").unwrap();
        std::fs::write(srv.root.join("real/nested/deep.txt"), b"deep").unwrap();
        std::fs::create_dir(srv.root.join("junction-escape")).unwrap();
        std::fs::write(srv.root.join("junction-escape/outside.txt"), b"outside").unwrap();
        std::fs::create_dir(srv.root.join("gone-dir")).unwrap();

        // Explicit fixture key: OpenSSH-flavor auth never falls back to
        // none-auth, so keyless connect() would depend on ambient developer
        // credentials that do not exist on CI runners.
        let (key, _g) = write_temp_key("planprobe");
        let t = srv
            .connect_as(&temp_root("trustPLANPROBE"), "fakeuser", &[key])
            .await;
        let plan = build_plan(
            &t,
            "/",
            &[
                "real".to_string(),
                "junction-escape".to_string(),
                "gone-dir".to_string(),
            ],
            true,
        )
        .await
        .expect("plan builds");
        let rels: Vec<&str> = plan.items.iter().map(|i| i.rel.as_str()).collect();
        assert_eq!(
            rels,
            vec![
                "real",
                "real/inside.txt",
                "real/nested",
                "real/nested/deep.txt"
            ],
            "plain dirs answering FAILURE descend; junction/vanished never do"
        );
        assert_eq!(
            plan.skipped, 2,
            "junction + vanished dir skipped and counted, never descended"
        );
        assert!(
            !rels.iter().any(|r| r.contains("outside")),
            "junction contents never enter the plan"
        );
        assert_eq!(plan.total, 10);
        Box::new(t).close().await.unwrap();
    }

    /// B6-R: POSIX sources NEVER readlink-probe directories (a real POSIX
    /// sftp-server answers BAD_MESSAGE for plain dirs — probing would refuse
    /// every folder). Plan-level twin of the fake.rs pull test, running on
    /// all platforms.
    #[tokio::test]
    async fn posix_plan_never_probes_dir_readlink() {
        let cfg = FakeConfig::tailscale(temp_root("planposix-srv"));
        let probes = cfg.dir_readlinks.clone();
        let srv = FakeServer::start(cfg).await;
        std::fs::create_dir_all(srv.root.join("tree/sub")).unwrap();
        std::fs::write(srv.root.join("tree/a.txt"), b"aaa").unwrap();
        std::fs::write(srv.root.join("tree/sub/b.txt"), b"bbb").unwrap();
        let t = srv.connect(&temp_root("trustPLANPOSIX")).await;
        let plan = build_plan(&t, "/", &["tree".to_string()], false)
            .await
            .expect("plan builds");
        let rels: Vec<&str> = plan.items.iter().map(|i| i.rel.as_str()).collect();
        assert_eq!(
            rels,
            vec!["tree", "tree/a.txt", "tree/sub", "tree/sub/b.txt"]
        );
        assert_eq!(plan.skipped, 0);
        assert_eq!(plan.total, 6);
        assert_eq!(
            probes.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "POSIX sources must never readlink-probe directories"
        );
        Box::new(t).close().await.unwrap();
    }

    /// RemoteSink staging + tier placement driven directly (no local side):
    /// exclusive stage creation, planted-lookalike refusal, staged writes
    /// with attrs, hardlink-tier file placement, rename-tier dir placement,
    /// and cleanup — on all platforms.
    #[tokio::test]
    async fn remote_sink_stages_exclusively_places_and_cleans() {
        let srv = FakeServer::start(FakeConfig::tailscale(temp_root("sink-srv"))).await;
        std::fs::create_dir_all(srv.root.join("dst")).unwrap();
        let t = srv.connect(&temp_root("trustSINK")).await;

        // A planted lookalike at the exact stage name blocks the sink
        // (SFTP mkdir is exclusive) and the collision is named.
        let tag = crate::browser::transfer::new_stage_tag();
        let planted = join_remote("/dst", &stage_dir_name(&tag));
        t.mkdir(&planted, 0o700).await.unwrap();
        let e = match RemoteSink::open(&t, "/dst", &tag).await {
            Ok(_) => panic!("planted stage name must refuse"),
            Err(e) => e,
        };
        assert_eq!(e.kind, ErrorKind::Exists);
        assert!(e.message.contains("already exists"), "{e:?}");
        t.remove_dir(&planted).await.unwrap();

        let mut sink = RemoteSink::open(&t, "/dst", &tag)
            .await
            .expect("stage opens");
        sink.file_begin(
            "a.txt",
            &FileMeta {
                size: 7,
                mode: 0o644,
                mtime: 1_700_000_000,
            },
        )
        .await
        .unwrap();
        sink.file_chunk(b"payload").await.unwrap();
        sink.file_end(0o644, 1_700_000_000).await.unwrap();
        sink.dir_begin("d", 0o755, 1_700_000_001).await.unwrap();
        sink.file_begin(
            "d/b.txt",
            &FileMeta {
                size: 5,
                mode: 0o644,
                mtime: 1_700_000_002,
            },
        )
        .await
        .unwrap();
        sink.file_chunk(b"inner").await.unwrap();
        sink.file_end(0o644, 1_700_000_002).await.unwrap();
        sink.dir_end().await.unwrap();
        let (conflicts, errors) = sink
            .place(&["a.txt".to_string(), "d".to_string()], false)
            .await
            .unwrap();
        assert!(conflicts.is_empty(), "{conflicts:?}");
        assert!(errors.is_empty(), "{errors:?}");
        sink.remove().await.unwrap();

        // Placed through the hardlink tier (file) and rename tier (dir):
        // content exact, and the staged mtime survives the hardlink.
        assert_eq!(
            std::fs::read(srv.root.join("dst/a.txt")).unwrap(),
            b"payload"
        );
        assert_eq!(
            std::fs::read(srv.root.join("dst/d/b.txt")).unwrap(),
            b"inner"
        );
        let mt = std::fs::metadata(srv.root.join("dst/a.txt"))
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert_eq!(mt, 1_700_000_000, "SETSTAT mtime applied through placement");
        assert!(
            stage_leftovers(&srv.root.join("dst")).is_empty(),
            "cleanup removes the whole stage tree"
        );
        Box::new(t).close().await.unwrap();
    }

    /// Full engine roundtrip without a local side: walk a remote tree into
    /// a plan, STREAM it over the wire into a RemoteSink (chunking +
    /// exact-size enforcement in `stream_plan`), place, and verify byte
    /// fidelity across chunk boundaries — on all platforms.
    #[tokio::test]
    async fn engine_streams_plan_into_remote_sink_roundtrip() {
        let srv = FakeServer::start(FakeConfig::tailscale(temp_root("rt-srv"))).await;
        std::fs::create_dir_all(srv.root.join("src/docs")).unwrap();
        std::fs::write(srv.root.join("src/docs/readme.md"), b"# hi").unwrap();
        std::fs::write(srv.root.join("src/big.bin"), vec![7u8; CHUNK * 2 + 123]).unwrap();
        std::fs::create_dir_all(srv.root.join("dst")).unwrap();
        let t = srv.connect(&temp_root("trustRT")).await;

        let plan = build_plan(
            &t,
            "/src",
            &["docs".to_string(), "big.bin".to_string()],
            false,
        )
        .await
        .expect("plan builds");
        assert_eq!(plan.skipped, 0);
        assert_eq!(plan.total, 4 + (CHUNK * 2 + 123) as u64);

        let tag = crate::browser::transfer::new_stage_tag();
        let mut sink = RemoteSink::open(&t, "/dst", &tag)
            .await
            .expect("stage opens");
        let mut prog = ProgressReporter::new(plan.total, noop_emit());
        let skipped = stream_plan(
            &t,
            "/src",
            &plan,
            &mut sink,
            &mut prog,
            &CancellationToken::new(),
        )
        .await
        .expect("stream succeeds");
        assert_eq!(skipped, 0);
        assert_eq!(
            prog.done_bytes(),
            plan.total,
            "progress counted every acknowledged byte"
        );
        let (conflicts, errors) = sink
            .place(&["docs".to_string(), "big.bin".to_string()], false)
            .await
            .unwrap();
        assert!(
            conflicts.is_empty() && errors.is_empty(),
            "{conflicts:?} {errors:?}"
        );
        sink.remove().await.unwrap();

        assert_eq!(
            std::fs::read(srv.root.join("dst/docs/readme.md")).unwrap(),
            b"# hi"
        );
        assert_eq!(
            std::fs::read(srv.root.join("dst/big.bin")).unwrap(),
            vec![7u8; CHUNK * 2 + 123],
            "multi-chunk file streams with byte fidelity"
        );
        assert!(stage_leftovers(&srv.root.join("dst")).is_empty());
        Box::new(t).close().await.unwrap();
    }

    // ------------------------------------------------------------------
    // U2 planned integration tests (#3, #4, #9, #22, #23, #24, #25)
    // ------------------------------------------------------------------

    /// Finding #3 & #4: OpenSSH `posix-rename@openssh.com` replaces atomically;
    /// backup-rename rollback restores the original destination and retains
    /// staging when commit fails; keep-mode without hardlink fails closed.
    #[tokio::test]
    async fn u2_f3_f4_sftp_posix_rename_backup_rollback_and_keep_fail_closed() {
        // Part A (#3): OpenSSH posix-rename replaces atomically end-to-end.
        let srv_o = FakeServer::start(FakeConfig::openssh(temp_root("u2-f3-openssh"))).await;
        std::fs::create_dir_all(srv_o.root.join("dst")).unwrap();
        std::fs::write(srv_o.root.join("dst/a.txt"), b"OLD").unwrap();
        let (key, _g) = crate::browser::fake::write_temp_key("u2-f3-openssh");
        let t_o = srv_o
            .connect_as(&temp_root("trust-u2-f3-o"), "fakeuser", &[key])
            .await;
        assert!(t_o.has_posix_rename());
        let tag = crate::browser::transfer::new_stage_tag();
        let mut sink = RemoteSink::open(&t_o, "/dst", &tag).await.unwrap();
        sink.file_begin(
            "a.txt",
            &FileMeta {
                size: 3,
                mode: 0o644,
                mtime: 1_700_000_000,
            },
        )
        .await
        .unwrap();
        sink.file_chunk(b"NEW").await.unwrap();
        sink.file_end(0o644, 1_700_000_000).await.unwrap();
        let (c, e) = sink.place(&["a.txt".into()], true).await.unwrap();
        assert!(c.is_empty() && e.is_empty(), "{c:?} {e:?}");
        sink.remove().await.unwrap();
        assert_eq!(std::fs::read(srv_o.root.join("dst/a.txt")).unwrap(), b"NEW");
        Box::new(t_o).close().await.unwrap();

        // Part B (#3): without posix-rename, if commit fails (e.g. EXDEV),
        // backup-rename rolls back the original destination and retains staging.
        struct FailCommitTransport<'a>(&'a crate::browser::session::RusshTransport);
        #[async_trait]
        impl SftpTransport for FailCommitTransport<'_> {
            async fn realpath(&self, p: &str) -> Result<String, BrowserError> {
                self.0.realpath(p).await
            }
            async fn read_dir(
                &self,
                p: &str,
            ) -> Result<Vec<crate::browser::transport::RemoteNode>, BrowserError> {
                self.0.read_dir(p).await
            }
            async fn stat(
                &self,
                p: &str,
            ) -> Result<Option<crate::browser::transport::RemoteNode>, BrowserError> {
                self.0.stat(p).await
            }
            async fn lstat(
                &self,
                p: &str,
            ) -> Result<Option<crate::browser::transport::RemoteNode>, BrowserError> {
                self.0.lstat(p).await
            }
            async fn mkdir(&self, p: &str, m: u32) -> Result<(), BrowserError> {
                self.0.mkdir(p, m).await
            }
            async fn remove_file(&self, p: &str) -> Result<(), BrowserError> {
                self.0.remove_file(p).await
            }
            async fn remove_dir(&self, p: &str) -> Result<(), BrowserError> {
                self.0.remove_dir(p).await
            }
            async fn rename(&self, from: &str, to: &str) -> Result<(), BrowserError> {
                self.0.rename(from, to).await
            }
            async fn posix_rename(&self, _: &str, _: &str) -> Result<(), BrowserError> {
                Err(BrowserError::unsupported("no posix-rename"))
            }
            async fn hardlink(&self, _: &str, _: &str) -> Result<(), BrowserError> {
                Err(BrowserError::other("EXDEV: cross-device link"))
            }
            async fn symlink(&self, target: &str, path: &str) -> Result<(), BrowserError> {
                self.0.symlink(target, path).await
            }
            async fn read_link(&self, p: &str) -> Result<String, BrowserError> {
                self.0.read_link(p).await
            }
            async fn open_read(
                &self,
                p: &str,
            ) -> Result<Box<dyn crate::browser::transport::RemoteReader>, BrowserError>
            {
                self.0.open_read(p).await
            }
            async fn create_exclusive(
                &self,
                p: &str,
                m: u32,
            ) -> Result<Box<dyn crate::browser::transport::RemoteWriter>, BrowserError>
            {
                self.0.create_exclusive(p, m).await
            }
            async fn set_attrs(
                &self,
                p: &str,
                m: Option<u32>,
                mt: Option<i64>,
            ) -> Result<(), BrowserError> {
                self.0.set_attrs(p, m, mt).await
            }
            fn has_hardlink(&self) -> bool {
                true
            }
            fn has_posix_rename(&self) -> bool {
                false
            }
            fn extensions(&self) -> &BTreeMap<String, String> {
                self.0.extensions()
            }
            async fn close(self: Box<Self>) -> Result<(), BrowserError> {
                Ok(())
            }
        }

        let srv_rb = FakeServer::start(FakeConfig::tailscale(temp_root("u2-f3-rb"))).await;
        std::fs::create_dir_all(srv_rb.root.join("src")).unwrap();
        std::fs::write(srv_rb.root.join("src/a.txt"), b"NEW_DATA").unwrap();
        std::fs::create_dir_all(srv_rb.root.join("dst")).unwrap();
        std::fs::write(srv_rb.root.join("dst/a.txt"), b"OLD_INTACT").unwrap();
        let t_rb = srv_rb.connect(&temp_root("trust-u2-f3-rb")).await;
        let fault = FailCommitTransport(&t_rb);
        let req = crate::browser::CopyRequest {
            src_target: "src".into(),
            src_user: None,
            src_dir: "/src".into(),
            dst_target: "dst".into(),
            dst_user: None,
            dst_dir: "/dst".into(),
            names: vec!["a.txt".into()],
            replace: true,
            replace_names: None,
        };
        let err = crate::browser::transfer::run_copy(
            &req,
            &crate::browser::transfer::Side::Remote {
                transport: &t_rb,
                windows: false,
            },
            &crate::browser::transfer::Side::Remote {
                transport: &fault,
                windows: false,
            },
            CancellationToken::new(),
            noop_emit(),
        )
        .await
        .expect_err("commit fault must fail");
        assert_eq!(
            std::fs::read(srv_rb.root.join("dst/a.txt")).unwrap(),
            b"OLD_INTACT",
            "original destination must be restored by rollback"
        );
        assert!(
            !stage_leftovers(&srv_rb.root.join("dst")).is_empty(),
            "recoverable staging dir must be retained after replace commit failure"
        );
        assert!(
            err.message.contains("retained for recovery"),
            "error should report retained stage: {err:?}"
        );
        assert!(
            err.message.contains("EXDEV"),
            "placement failure detail must survive aggregation: {err:?}"
        );

        // A legal maximum-length basename must not overflow NAME_MAX when
        // constructing the sibling backup used by a consented replacement.
        let long_name = "x".repeat(255);
        std::fs::write(srv_rb.root.join("dst").join(&long_name), b"OLD").unwrap();
        let mut long_sink =
            RemoteSink::open(&t_rb, "/dst", &crate::browser::transfer::new_stage_tag())
                .await
                .unwrap();
        long_sink
            .file_begin(
                &long_name,
                &FileMeta {
                    size: 3,
                    mode: 0o644,
                    mtime: 1_700_000_000,
                },
            )
            .await
            .unwrap();
        long_sink.file_chunk(b"NEW").await.unwrap();
        long_sink.file_end(0o644, 1_700_000_000).await.unwrap();
        let (conflicts, errors) = long_sink
            .place(std::slice::from_ref(&long_name), true)
            .await
            .unwrap();
        assert!(
            conflicts.is_empty() && errors.is_empty(),
            "{conflicts:?} {errors:?}"
        );
        long_sink.remove().await.unwrap();
        assert_eq!(
            std::fs::read(srv_rb.root.join("dst").join(long_name)).unwrap(),
            b"NEW"
        );
        Box::new(t_rb).close().await.unwrap();

        // Part C (#4): keep-mode without hardlink fails closed with Unsupported.
        let mut cfg_no_hl = FakeConfig::tailscale(temp_root("u2-f4-nohl"));
        cfg_no_hl.advertise_hardlink = false;
        let srv_nh = FakeServer::start(cfg_no_hl).await;
        std::fs::create_dir_all(srv_nh.root.join("dst")).unwrap();
        let t_nh = srv_nh.connect(&temp_root("trust-u2-f4-nh")).await;
        let tag3 = crate::browser::transfer::new_stage_tag();
        let mut sink3 = RemoteSink::open(&t_nh, "/dst", &tag3).await.unwrap();
        sink3
            .file_begin(
                "x.txt",
                &FileMeta {
                    size: 2,
                    mode: 0o644,
                    mtime: 1_700_000_000,
                },
            )
            .await
            .unwrap();
        sink3.file_chunk(b"hi").await.unwrap();
        sink3.file_end(0o644, 1_700_000_000).await.unwrap();
        let err3 = sink3
            .place(&["x.txt".into()], false)
            .await
            .expect_err("keep-mode without hardlink must fail closed");
        assert_eq!(err3.kind, ErrorKind::Unsupported, "{err3:?}");
        assert!(!srv_nh.root.join("dst/x.txt").exists());
        let (conflicts, errors) = sink3
            .place(&["x.txt".into()], true)
            .await
            .expect("explicit Replace permits new files without hardlink support");
        assert!(conflicts.is_empty() && errors.is_empty());
        assert_eq!(std::fs::read(srv_nh.root.join("dst/x.txt")).unwrap(), b"hi");
        sink3.remove().await.unwrap();
        Box::new(t_nh).close().await.unwrap();
    }

    /// Findings #9, #22, #23, #24, #25: sink-refused symlink skip counting,
    /// read-only 0555 dir merge over SFTP, U+FFFD symlink target rejection,
    /// propagated cleanup failure, and pre-open regular-file -> symlink swap rejection.
    #[cfg(unix)]
    #[tokio::test]
    async fn u2_f9_f22_f23_f24_f25_remote_engine_reliability() {
        use std::os::unix::fs::PermissionsExt;

        // Part A (#9): sink refusing symlinks increments returned skipped count.
        struct RefuseSymlinkSink;
        #[async_trait]
        impl CopySink for RefuseSymlinkSink {
            async fn dir_begin(&mut self, _: &str, _: u32, _: i64) -> Result<(), BrowserError> {
                Ok(())
            }
            async fn dir_end(&mut self) -> Result<(), BrowserError> {
                Ok(())
            }
            async fn file_begin(&mut self, _: &str, _: &FileMeta) -> Result<(), BrowserError> {
                Ok(())
            }
            async fn file_chunk(&mut self, _: &[u8]) -> Result<(), BrowserError> {
                Ok(())
            }
            async fn file_end(&mut self, _: u32, _: i64) -> Result<(), BrowserError> {
                Ok(())
            }
            async fn symlink(&mut self, _: &str, _: &str) -> Result<bool, BrowserError> {
                Ok(false)
            }
            async fn place_selective(
                &mut self,
                _: &[String],
                _: bool,
                _: Option<&[String]>,
                _: &CancellationToken,
            ) -> Result<(Vec<String>, Vec<(String, String)>), BrowserError> {
                Ok((vec![], vec![]))
            }
            async fn remove(&mut self) -> Result<(), BrowserError> {
                Ok(())
            }
        }
        let srv = FakeServer::start(FakeConfig::tailscale(temp_root("u2-f9-srv"))).await;
        std::fs::create_dir_all(srv.root.join("src")).unwrap();
        std::os::unix::fs::symlink("target.txt", srv.root.join("src/link.txt")).unwrap();
        let t = srv.connect(&temp_root("trust-u2-f9")).await;
        let plan = build_plan(&t, "/src", &["link.txt".into()], false)
            .await
            .unwrap();
        assert_eq!(plan.skipped, 0);
        let mut prog = ProgressReporter::new(plan.total, noop_emit());
        let skipped = stream_plan(
            &t,
            "/src",
            &plan,
            &mut RefuseSymlinkSink,
            &mut prog,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(
            skipped, 1,
            "sink-refused symlink must be counted in skipped"
        );

        // Part B (#22): merging a 0555 source directory into an existing dst dir succeeds
        // cleanly and leaves zero staging leftovers.
        std::fs::create_dir_all(srv.root.join("ro_src/ro_dir")).unwrap();
        std::fs::write(srv.root.join("ro_src/ro_dir/f.txt"), b"ok").unwrap();
        std::fs::set_permissions(
            srv.root.join("ro_src/ro_dir"),
            std::fs::Permissions::from_mode(0o555),
        )
        .unwrap();
        std::fs::create_dir_all(srv.root.join("ro_dst/ro_dir")).unwrap();
        let req22 = crate::browser::CopyRequest {
            src_target: "s".into(),
            src_user: None,
            src_dir: "/ro_src".into(),
            dst_target: "d".into(),
            dst_user: None,
            dst_dir: "/ro_dst".into(),
            names: vec!["ro_dir".into()],
            replace: true,
            replace_names: None,
        };
        crate::browser::transfer::run_copy(
            &req22,
            &crate::browser::transfer::Side::Remote {
                transport: &t,
                windows: false,
            },
            &crate::browser::transfer::Side::Remote {
                transport: &t,
                windows: false,
            },
            CancellationToken::new(),
            noop_emit(),
        )
        .await
        .expect("0555 dir merge over SFTP must succeed without staging EACCES");
        assert_eq!(
            std::fs::read(srv.root.join("ro_dst/ro_dir/f.txt")).unwrap(),
            b"ok"
        );
        assert!(stage_leftovers(&srv.root.join("ro_dst")).is_empty());
        // Restore write perms for test cleanup.
        let _ = std::fs::set_permissions(
            srv.root.join("ro_src/ro_dir"),
            std::fs::Permissions::from_mode(0o755),
        );
        let _ = std::fs::set_permissions(
            srv.root.join("ro_dst/ro_dir"),
            std::fs::Permissions::from_mode(0o755),
        );

        // Part C (#23): PlanBuilder rejects U+FFFD symlink target.
        let mut pb = crate::browser::transfer::plan::PlanBuilder::new(&["badlink".into()]);
        let err23 = pb
            .push(link_item("badlink", "bad\u{FFFD}target"))
            .expect_err("U+FFFD link target must be rejected");
        assert!(err23.message.contains("undecodable"), "{err23:?}");

        // Part D (#24): RemoteSink::remove propagates cleanup failure instead of returning Ok.
        struct FailRemoveTransport<'a>(&'a crate::browser::session::RusshTransport);
        #[async_trait]
        impl SftpTransport for FailRemoveTransport<'_> {
            async fn realpath(&self, p: &str) -> Result<String, BrowserError> {
                self.0.realpath(p).await
            }
            async fn read_dir(
                &self,
                p: &str,
            ) -> Result<Vec<crate::browser::transport::RemoteNode>, BrowserError> {
                self.0.read_dir(p).await
            }
            async fn stat(
                &self,
                p: &str,
            ) -> Result<Option<crate::browser::transport::RemoteNode>, BrowserError> {
                self.0.stat(p).await
            }
            async fn lstat(
                &self,
                p: &str,
            ) -> Result<Option<crate::browser::transport::RemoteNode>, BrowserError> {
                self.0.lstat(p).await
            }
            async fn mkdir(&self, p: &str, m: u32) -> Result<(), BrowserError> {
                self.0.mkdir(p, m).await
            }
            async fn remove_file(&self, _: &str) -> Result<(), BrowserError> {
                Err(BrowserError::new(
                    ErrorKind::Denied,
                    "simulated remove_file failure",
                ))
            }
            async fn remove_dir(&self, _: &str) -> Result<(), BrowserError> {
                Err(BrowserError::new(
                    ErrorKind::Denied,
                    "simulated remove_dir failure",
                ))
            }
            async fn rename(&self, from: &str, to: &str) -> Result<(), BrowserError> {
                self.0.rename(from, to).await
            }
            async fn posix_rename(&self, from: &str, to: &str) -> Result<(), BrowserError> {
                self.0.posix_rename(from, to).await
            }
            async fn hardlink(&self, from: &str, to: &str) -> Result<(), BrowserError> {
                self.0.hardlink(from, to).await
            }
            async fn symlink(&self, target: &str, path: &str) -> Result<(), BrowserError> {
                self.0.symlink(target, path).await
            }
            async fn read_link(&self, p: &str) -> Result<String, BrowserError> {
                self.0.read_link(p).await
            }
            async fn open_read(
                &self,
                p: &str,
            ) -> Result<Box<dyn crate::browser::transport::RemoteReader>, BrowserError>
            {
                self.0.open_read(p).await
            }
            async fn create_exclusive(
                &self,
                p: &str,
                m: u32,
            ) -> Result<Box<dyn crate::browser::transport::RemoteWriter>, BrowserError>
            {
                self.0.create_exclusive(p, m).await
            }
            async fn set_attrs(
                &self,
                p: &str,
                m: Option<u32>,
                mt: Option<i64>,
            ) -> Result<(), BrowserError> {
                self.0.set_attrs(p, m, mt).await
            }
            fn has_hardlink(&self) -> bool {
                self.0.has_hardlink()
            }
            fn has_posix_rename(&self) -> bool {
                self.0.has_posix_rename()
            }
            fn extensions(&self) -> &BTreeMap<String, String> {
                self.0.extensions()
            }
            async fn close(self: Box<Self>) -> Result<(), BrowserError> {
                Ok(())
            }
        }
        std::fs::create_dir_all(srv.root.join("rm_dst")).unwrap();
        let fail_rm = FailRemoveTransport(&t);
        let tag24 = crate::browser::transfer::new_stage_tag();
        let mut sink24 = RemoteSink::open(&fail_rm, "/rm_dst", &tag24).await.unwrap();
        sink24
            .file_begin(
                "x.txt",
                &FileMeta {
                    size: 1,
                    mode: 0o644,
                    mtime: 1_700_000_000,
                },
            )
            .await
            .unwrap();
        sink24.file_chunk(b"x").await.unwrap();
        sink24.file_end(0o644, 1_700_000_000).await.unwrap();
        let err24 = sink24
            .remove()
            .await
            .expect_err("cleanup failure must propagate");
        assert!(err24.message.contains("retained staging dir"), "{err24:?}");
        assert!(
            !sink24.removed,
            "removed must stay false when cleanup failed"
        );

        // A successful placement must still surface a failed final cleanup.
        std::fs::create_dir_all(srv.root.join("cleanup_src/empty")).unwrap();
        let cleanup_req = crate::browser::CopyRequest {
            src_target: "s".into(),
            src_user: None,
            src_dir: "/cleanup_src".into(),
            dst_target: "d".into(),
            dst_user: None,
            dst_dir: "/rm_dst".into(),
            names: vec!["empty".into()],
            replace: false,
            replace_names: None,
        };
        let cleanup_err = crate::browser::transfer::run_copy(
            &cleanup_req,
            &crate::browser::transfer::Side::Remote {
                transport: &t,
                windows: false,
            },
            &crate::browser::transfer::Side::Remote {
                transport: &fail_rm,
                windows: false,
            },
            CancellationToken::new(),
            noop_emit(),
        )
        .await
        .expect_err("successful placement cannot hide failed cleanup");
        assert_eq!(cleanup_err.destination_changed, Some(true));
        assert!(
            cleanup_err.message.contains("retained staging dir"),
            "{cleanup_err:?}"
        );
        assert!(srv.root.join("rm_dst/empty").is_dir());

        // Part E (#25): regular file swapped to an 8-byte symlink before open_read
        // MUST be rejected even though size == 8 matches.
        std::fs::create_dir_all(srv.root.join("swap_src")).unwrap();
        std::fs::write(srv.root.join("swap_src/secret.txt"), b"12345678").unwrap();
        let plan25 = build_plan(&t, "/swap_src", &["secret.txt".into()], false)
            .await
            .unwrap();
        std::fs::remove_file(srv.root.join("swap_src/secret.txt")).unwrap();
        // 8-byte symlink target ("12345678") so lstat size == 8 matches the original file!
        std::os::unix::fs::symlink("12345678", srv.root.join("swap_src/secret.txt")).unwrap();
        let mut prog25 = ProgressReporter::new(plan25.total, noop_emit());
        let err25 = stream_plan(
            &t,
            "/swap_src",
            &plan25,
            &mut RefuseSymlinkSink,
            &mut prog25,
            &CancellationToken::new(),
        )
        .await
        .expect_err("regular file swapped to same-size symlink must be rejected");
        assert!(
            err25.message.contains("changed while it was being copied"),
            "{err25:?}"
        );

        Box::new(t).close().await.unwrap();
    }

    /// Holistic U3 (#6, #17, #18, #19): RemoteSink mid-placement cancellation,
    /// init failure cleanup/disclosure right after staging mkdir, explicit
    /// manifest handling literal `U+FFFD` filenames, and surfacing failed
    /// sibling `.tailfiles-bak-*` removals.
    #[cfg(unix)]
    #[tokio::test]
    async fn holistic_u3_f6_f17_f18_f19_remote_sink_hardening() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        struct HookedTransport<'a> {
            inner: &'a dyn SftpTransport,
            cancel_on_hardlink: Option<(CancellationToken, AtomicUsize)>,
            fail_stage_lstat: AtomicBool,
            fail_stage_rmdir: AtomicBool,
            disable_posix_rename: bool,
            fail_bak_remove: AtomicBool,
        }
        #[async_trait]
        impl SftpTransport for HookedTransport<'_> {
            async fn realpath(&self, p: &str) -> Result<String, BrowserError> {
                self.inner.realpath(p).await
            }
            async fn read_dir(
                &self,
                p: &str,
            ) -> Result<Vec<crate::browser::transport::RemoteNode>, BrowserError> {
                self.inner.read_dir(p).await
            }
            async fn stat(
                &self,
                p: &str,
            ) -> Result<Option<crate::browser::transport::RemoteNode>, BrowserError> {
                self.inner.stat(p).await
            }
            async fn lstat(
                &self,
                p: &str,
            ) -> Result<Option<crate::browser::transport::RemoteNode>, BrowserError> {
                if self.fail_stage_lstat.load(Ordering::SeqCst)
                    && p.contains(".tailfiles-incoming-")
                {
                    return Err(BrowserError::new(
                        ErrorKind::Unreachable,
                        "simulated lstat failure after mkdir",
                    ));
                }
                self.inner.lstat(p).await
            }
            async fn mkdir(&self, p: &str, perm: u32) -> Result<(), BrowserError> {
                self.inner.mkdir(p, perm).await
            }
            async fn remove_file(&self, p: &str) -> Result<(), BrowserError> {
                if self.fail_bak_remove.load(Ordering::SeqCst) && p.contains(".tailfiles-bak-") {
                    return Err(BrowserError::new(
                        ErrorKind::Denied,
                        "simulated backup unlink denied",
                    ));
                }
                self.inner.remove_file(p).await
            }
            async fn remove_dir(&self, p: &str) -> Result<(), BrowserError> {
                if self.fail_stage_rmdir.load(Ordering::SeqCst)
                    && p.contains(".tailfiles-incoming-")
                {
                    return Err(BrowserError::new(
                        ErrorKind::Denied,
                        "simulated rmdir denied",
                    ));
                }
                self.inner.remove_dir(p).await
            }
            async fn rename(&self, from: &str, to: &str) -> Result<(), BrowserError> {
                self.inner.rename(from, to).await
            }
            async fn posix_rename(&self, from: &str, to: &str) -> Result<(), BrowserError> {
                if self.disable_posix_rename {
                    return Err(BrowserError::unsupported("posix_rename disabled"));
                }
                self.inner.posix_rename(from, to).await
            }
            async fn hardlink(&self, from: &str, to: &str) -> Result<(), BrowserError> {
                let res = self.inner.hardlink(from, to).await;
                if let Some((tok, count)) = &self.cancel_on_hardlink {
                    if count.fetch_add(1, Ordering::SeqCst) == 0 {
                        tok.cancel();
                    }
                }
                res
            }
            async fn symlink(&self, target: &str, p: &str) -> Result<(), BrowserError> {
                self.inner.symlink(target, p).await
            }
            async fn read_link(&self, p: &str) -> Result<String, BrowserError> {
                self.inner.read_link(p).await
            }
            async fn open_read(
                &self,
                p: &str,
            ) -> Result<Box<dyn crate::browser::transport::RemoteReader>, BrowserError>
            {
                self.inner.open_read(p).await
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
                perm: Option<u32>,
                mtime: Option<i64>,
            ) -> Result<(), BrowserError> {
                self.inner.set_attrs(p, perm, mtime).await
            }
            fn has_hardlink(&self) -> bool {
                self.inner.has_hardlink()
            }
            fn has_posix_rename(&self) -> bool {
                !self.disable_posix_rename && self.inner.has_posix_rename()
            }
            fn extensions(&self) -> &std::collections::BTreeMap<String, String> {
                self.inner.extensions()
            }
            async fn close(self: Box<Self>) -> Result<(), BrowserError> {
                Ok(())
            }
        }

        let srv = FakeServer::start(FakeConfig::tailscale(temp_root("u3-remote-hardening"))).await;
        let t = srv.connect(&temp_root("trust-u3-remote")).await;

        // Part A (#6): mid-placement cancellation stops subsequent mutations.
        std::fs::create_dir_all(srv.root.join("dst6")).unwrap();
        let cancel = CancellationToken::new();
        let hooked6 = HookedTransport {
            inner: &t,
            cancel_on_hardlink: Some((cancel.clone(), AtomicUsize::new(0))),
            fail_stage_lstat: AtomicBool::new(false),
            fail_stage_rmdir: AtomicBool::new(false),
            disable_posix_rename: false,
            fail_bak_remove: AtomicBool::new(false),
        };
        let tag6 = crate::browser::transfer::new_stage_tag();
        let mut sink6 = RemoteSink::open(&hooked6, "/dst6", &tag6).await.unwrap();
        for name in ["a.txt", "b.txt"] {
            sink6
                .file_begin(
                    name,
                    &FileMeta {
                        size: 3,
                        mode: 0o644,
                        mtime: 1_700_000_000,
                    },
                )
                .await
                .unwrap();
            sink6.file_chunk(b"xyz").await.unwrap();
            sink6.file_end(0o644, 1_700_000_000).await.unwrap();
        }
        let err6 = sink6
            .place_selective(&["a.txt".into(), "b.txt".into()], false, None, &cancel)
            .await
            .expect_err("mid-placement cancel must stop before b.txt");
        assert!(crate::browser::transfer::is_cancelled(&err6), "{err6:?}");
        assert_eq!(err6.destination_changed, Some(true));
        assert!(srv.root.join("dst6/a.txt").exists());
        assert!(!srv.root.join("dst6/b.txt").exists());
        sink6.remove().await.unwrap();
        assert!(!srv.root.join("dst6").join(stage_dir_name(&tag6)).exists());

        // Part B (#17): init failure after staging mkdir cleans up or discloses retained path.
        std::fs::create_dir_all(srv.root.join("dst17")).unwrap();
        let hooked17_clean = HookedTransport {
            inner: &t,
            cancel_on_hardlink: None,
            fail_stage_lstat: AtomicBool::new(true),
            fail_stage_rmdir: AtomicBool::new(false),
            disable_posix_rename: false,
            fail_bak_remove: AtomicBool::new(false),
        };
        let tag17a = crate::browser::transfer::new_stage_tag();
        let _ = RemoteSink::open(&hooked17_clean, "/dst17", &tag17a)
            .await
            .err()
            .expect("lstat failure must fail open");
        assert!(
            !srv.root
                .join("dst17")
                .join(stage_dir_name(&tag17a))
                .exists(),
            "open init failure must clean up empty newly created stage dir"
        );

        let hooked17_stuck = HookedTransport {
            inner: &t,
            cancel_on_hardlink: None,
            fail_stage_lstat: AtomicBool::new(true),
            fail_stage_rmdir: AtomicBool::new(true),
            disable_posix_rename: false,
            fail_bak_remove: AtomicBool::new(false),
        };
        let tag17b = crate::browser::transfer::new_stage_tag();
        let err17b = RemoteSink::open(&hooked17_stuck, "/dst17", &tag17b)
            .await
            .err()
            .expect("lstat+rmdir failure must disclose retained stage");
        assert_eq!(err17b.destination_changed, Some(true));
        assert!(
            err17b.message.contains(&stage_dir_name(&tag17b)),
            "must name exact retained staging dir: {err17b:?}"
        );

        // Part C (#18 / Decision 3A): literal U+FFFD filenames stage, place, and clean up via manifest.
        std::fs::create_dir_all(srv.root.join("dst18")).unwrap();
        let fffd_dir = "dir\u{FFFD}x";
        let fffd_file = "dir\u{FFFD}x/lit\u{FFFD}name.txt";
        let tag18a = crate::browser::transfer::new_stage_tag();
        let mut sink18a = RemoteSink::open(&t, "/dst18", &tag18a).await.unwrap();
        sink18a
            .dir_begin(fffd_dir, 0o755, 1_700_000_000)
            .await
            .unwrap();
        sink18a
            .file_begin(
                fffd_file,
                &FileMeta {
                    size: 4,
                    mode: 0o644,
                    mtime: 1_700_000_000,
                },
            )
            .await
            .unwrap();
        sink18a.file_chunk(b"fffd").await.unwrap();
        sink18a.file_end(0o644, 1_700_000_000).await.unwrap();
        sink18a.dir_end().await.unwrap();
        let (c18, e18) = sink18a.place(&[fffd_dir.into()], false).await.unwrap();
        assert!(c18.is_empty() && e18.is_empty(), "{c18:?} {e18:?}");
        sink18a.remove().await.unwrap();
        assert_eq!(
            std::fs::read(srv.root.join("dst18").join(fffd_file)).unwrap(),
            b"fffd"
        );
        assert!(!srv
            .root
            .join("dst18")
            .join(stage_dir_name(&tag18a))
            .exists());

        // Cleanup without placement also removes literal U+FFFD staged trees cleanly.
        let tag18b = crate::browser::transfer::new_stage_tag();
        let mut sink18b = RemoteSink::open(&t, "/dst18", &tag18b).await.unwrap();
        sink18b
            .dir_begin(fffd_dir, 0o755, 1_700_000_000)
            .await
            .unwrap();
        sink18b
            .file_begin(
                fffd_file,
                &FileMeta {
                    size: 2,
                    mode: 0o644,
                    mtime: 1_700_000_000,
                },
            )
            .await
            .unwrap();
        sink18b.file_chunk(b"no").await.unwrap();
        sink18b.file_end(0o644, 1_700_000_000).await.unwrap();
        sink18b.dir_end().await.unwrap();
        sink18b.remove().await.unwrap();
        assert!(!srv
            .root
            .join("dst18")
            .join(stage_dir_name(&tag18b))
            .exists());

        // Part D (#19): failed sibling `.tailfiles-bak-*` removal surfaces exact retained path.
        std::fs::create_dir_all(srv.root.join("src19")).unwrap();
        std::fs::create_dir_all(srv.root.join("dst19")).unwrap();
        std::fs::write(srv.root.join("src19/doc.txt"), b"new-content").unwrap();
        std::fs::write(srv.root.join("dst19/doc.txt"), b"old-content").unwrap();
        let hooked19 = HookedTransport {
            inner: &t,
            cancel_on_hardlink: None,
            fail_stage_lstat: AtomicBool::new(false),
            fail_stage_rmdir: AtomicBool::new(false),
            disable_posix_rename: true,
            fail_bak_remove: AtomicBool::new(true),
        };
        let req19 = crate::browser::CopyRequest {
            src_target: "s".into(),
            src_user: None,
            src_dir: "/src19".into(),
            dst_target: "d".into(),
            dst_user: None,
            dst_dir: "/dst19".into(),
            names: vec!["doc.txt".into()],
            replace: true,
            replace_names: None,
        };
        let err19 = crate::browser::transfer::run_copy(
            &req19,
            &crate::browser::transfer::Side::Remote {
                transport: &t,
                windows: false,
            },
            &crate::browser::transfer::Side::Remote {
                transport: &hooked19,
                windows: false,
            },
            CancellationToken::new(),
            noop_emit(),
        )
        .await
        .expect_err("failed .tailfiles-bak-* removal must NOT return Ok");
        assert_eq!(err19.destination_changed, Some(true));
        assert!(
            err19.message.contains(".tailfiles-bak-"),
            "error must name exact retained backup path: {err19:?}"
        );
        assert_eq!(
            std::fs::read(srv.root.join("dst19/doc.txt")).unwrap(),
            b"new-content"
        );

        // A cancellation after a committed replacement must retain backup
        // cleanup diagnostics even when another item remains in the batch.
        std::fs::write(srv.root.join("src19/next.txt"), b"next").unwrap();
        let cancel19 = CancellationToken::new();
        let hooked19_cancel = HookedTransport {
            inner: &t,
            cancel_on_hardlink: Some((cancel19.clone(), AtomicUsize::new(0))),
            fail_stage_lstat: AtomicBool::new(false),
            fail_stage_rmdir: AtomicBool::new(false),
            disable_posix_rename: true,
            fail_bak_remove: AtomicBool::new(true),
        };
        let mut cancelled_req19 = req19.clone();
        cancelled_req19.names.push("next.txt".into());
        let cancelled_err19 = crate::browser::transfer::run_copy(
            &cancelled_req19,
            &crate::browser::transfer::Side::Remote {
                transport: &t,
                windows: false,
            },
            &crate::browser::transfer::Side::Remote {
                transport: &hooked19_cancel,
                windows: false,
            },
            cancel19,
            noop_emit(),
        )
        .await
        .expect_err("cancelled batch must report the retained backup");
        assert!(crate::browser::transfer::is_cancelled(&cancelled_err19));
        assert!(
            cancelled_err19.message.contains(".tailfiles-bak-"),
            "cancellation must preserve the retained backup path: {cancelled_err19:?}"
        );
        assert!(!srv.root.join("dst19/next.txt").exists());

        Box::new(t).close().await.unwrap();
    }

    /// Audit Bug #8: remote copy planning skips structural `.` and `..`
    /// directory entries silently without counting them in `plan.skipped`,
    /// while still rejecting and counting genuine unsafe names (`U+FFFD`).
    #[tokio::test]
    async fn u2_audit_bug8_remote_copy_skips_dot_and_dotdot_without_counting_skipped() {
        use crate::browser::transport::RemoteNode;
        struct DotEntriesTransport {
            exts: std::collections::BTreeMap<String, String>,
        }
        #[async_trait]
        impl SftpTransport for DotEntriesTransport {
            async fn realpath(&self, p: &str) -> Result<String, BrowserError> {
                Ok(p.into())
            }
            async fn read_dir(&self, path: &str) -> Result<Vec<RemoteNode>, BrowserError> {
                if path == "/src/dir" {
                    let mk = |name: &str, is_dir: bool| RemoteNode {
                        name: name.into(),
                        is_dir,
                        is_symlink: false,
                        is_regular: !is_dir,
                        is_unknown: false,
                        size: if is_dir { 0 } else { 5 },
                        mtime: 1_700_000_000,
                        perm: if is_dir { 0o755 } else { 0o644 },
                    };
                    return Ok(vec![
                        mk(".", true),
                        mk("..", true),
                        mk("good.txt", false),
                        mk("bad\u{FFFD}name", false),
                    ]);
                }
                Ok(vec![])
            }
            async fn stat(&self, p: &str) -> Result<Option<RemoteNode>, BrowserError> {
                self.lstat(p).await
            }
            async fn lstat(&self, path: &str) -> Result<Option<RemoteNode>, BrowserError> {
                if path == "/src/dir" {
                    return Ok(Some(RemoteNode {
                        name: "dir".into(),
                        is_dir: true,
                        is_symlink: false,
                        is_regular: false,
                        is_unknown: false,
                        size: 0,
                        mtime: 1_700_000_000,
                        perm: 0o755,
                    }));
                }
                if path == "/src/dir/good.txt" {
                    return Ok(Some(RemoteNode {
                        name: "good.txt".into(),
                        is_dir: false,
                        is_symlink: false,
                        is_regular: true,
                        is_unknown: false,
                        size: 5,
                        mtime: 1_700_000_000,
                        perm: 0o644,
                    }));
                }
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
                Err(BrowserError::other("not a link"))
            }
            async fn open_read(
                &self,
                _: &str,
            ) -> Result<Box<dyn crate::browser::transport::RemoteReader>, BrowserError>
            {
                Err(BrowserError::other("unused"))
            }
            async fn create_exclusive(
                &self,
                _: &str,
                _: u32,
            ) -> Result<Box<dyn crate::browser::transport::RemoteWriter>, BrowserError>
            {
                Err(BrowserError::other("unused"))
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

        let t = DotEntriesTransport {
            exts: Default::default(),
        };
        let plan = build_plan_cancellable(
            &t,
            "/src",
            &["dir".to_string()],
            false,
            &CancellationToken::new(),
            None,
        )
        .await
        .expect("planning dir with . and .. must succeed");
        assert_eq!(
            plan.skipped, 1,
            "ONLY bad\\u{{FFFD}}name may be counted as skipped, never `.` or `..`"
        );
        assert!(
            plan.items.iter().any(|i| i.rel == "dir/good.txt"),
            "valid child must be planned"
        );
    }

    /// Audit Bug #37: keep-mode copy of a folder containing a file (or a
    /// symlink followed by a file) onto an SFTP server lacking
    /// `hardlink@openssh.com` MUST fail closed BEFORE creating any `0700`
    /// directory or symlink in `dst_dir`, with `destination_changed == Some(false)`.
    #[tokio::test]
    async fn audit_bug37_keep_mode_without_hardlink_fails_closed_before_mutating_dst() {
        let mut cfg = FakeConfig::tailscale(temp_root("bug37-nohl"));
        cfg.advertise_hardlink = false;
        let srv = FakeServer::start(cfg).await;
        std::fs::create_dir_all(srv.root.join("dst")).unwrap();
        let t = srv.connect(&temp_root("trust-bug37")).await;

        let tag = crate::browser::transfer::new_stage_tag();
        let mut sink = RemoteSink::open(&t, "/dst", &tag).await.unwrap();
        // Stage a symlink AND a directory containing a regular file.
        sink.symlink("link1", "target.txt").await.unwrap();
        sink.dir_begin("dir1", 0o755, 1_700_000_000).await.unwrap();
        sink.file_begin(
            "dir1/a.txt",
            &FileMeta {
                size: 4,
                mode: 0o644,
                mtime: 1_700_000_000,
            },
        )
        .await
        .unwrap();
        sink.file_chunk(b"data").await.unwrap();
        sink.file_end(0o644, 1_700_000_000).await.unwrap();
        sink.dir_end().await.unwrap();

        let err = sink
            .place(&["link1".into(), "dir1".into()], false)
            .await
            .expect_err("keep-mode with file on server lacking hardlink must fail closed");
        assert_eq!(err.kind, ErrorKind::Unsupported, "{err:?}");
        assert_eq!(
            err.destination_changed,
            Some(false),
            "must fail before mutating dst_dir: {err:?}"
        );
        assert!(
            !srv.root.join("dst/dir1").exists(),
            "orphaned 0700 dir1 must NOT be created in dst_dir"
        );
        assert!(
            std::fs::symlink_metadata(srv.root.join("dst/link1")).is_err(),
            "orphaned link1 must NOT be created in dst_dir"
        );
        sink.remove().await.unwrap();
        Box::new(t).close().await.unwrap();
    }

    /// Audit Bug #38: `remote_side::walk_node` propagates network/timeout
    /// errors (`ErrorKind::Unreachable` or `sftp_status: None`) from
    /// `read_link` during BOTH Windows junction probes and POSIX symlink reads
    /// instead of silently skipping the entry and reporting copy success.
    #[tokio::test]
    async fn audit_bug38_walk_node_propagates_read_link_transport_errors() {
        use crate::browser::transport::RemoteNode;
        struct DropOnReadLinkTransport {
            exts: std::collections::BTreeMap<String, String>,
            node_is_dir: bool,
            read_link_err: BrowserError,
        }
        #[async_trait]
        impl SftpTransport for DropOnReadLinkTransport {
            async fn realpath(&self, p: &str) -> Result<String, BrowserError> {
                Ok(p.into())
            }
            async fn read_dir(&self, _: &str) -> Result<Vec<RemoteNode>, BrowserError> {
                Ok(vec![])
            }
            async fn stat(&self, p: &str) -> Result<Option<RemoteNode>, BrowserError> {
                self.lstat(p).await
            }
            async fn lstat(&self, path: &str) -> Result<Option<RemoteNode>, BrowserError> {
                if path == "/src/item" {
                    return Ok(Some(RemoteNode {
                        name: "item".into(),
                        is_dir: self.node_is_dir,
                        is_symlink: !self.node_is_dir,
                        is_regular: false,
                        is_unknown: false,
                        size: 0,
                        mtime: 1_700_000_000,
                        perm: 0o755,
                    }));
                }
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
                Err(self.read_link_err.clone())
            }
            async fn open_read(
                &self,
                _: &str,
            ) -> Result<Box<dyn crate::browser::transport::RemoteReader>, BrowserError>
            {
                Err(BrowserError::other("unused"))
            }
            async fn create_exclusive(
                &self,
                _: &str,
                _: u32,
            ) -> Result<Box<dyn crate::browser::transport::RemoteWriter>, BrowserError>
            {
                Err(BrowserError::other("unused"))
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

        // 1. Windows dir junction probe: SSH disconnect (Unreachable, sftp_status: None) -> Err
        let t_win = DropOnReadLinkTransport {
            exts: Default::default(),
            node_is_dir: true,
            read_link_err: BrowserError::new(ErrorKind::Unreachable, "connection reset"),
        };
        let err_win = build_plan_cancellable(
            &t_win,
            "/src",
            &["item".into()],
            true,
            &CancellationToken::new(),
            None,
        )
        .await
        .expect_err("Windows read_link disconnect MUST fail instead of silently skipping");
        assert_eq!(err_win.kind, ErrorKind::Unreachable, "{err_win:?}");

        // 2. POSIX symlink read: SSH timeout (Unreachable, sftp_status: None) -> Err
        let t_posix = DropOnReadLinkTransport {
            exts: Default::default(),
            node_is_dir: false,
            read_link_err: BrowserError::new(ErrorKind::Unreachable, "read_link timed out"),
        };
        let err_posix = build_plan_cancellable(
            &t_posix,
            "/src",
            &["item".into()],
            false,
            &CancellationToken::new(),
            None,
        )
        .await
        .expect_err("POSIX read_link timeout MUST fail instead of silently skipping");
        assert_eq!(err_posix.kind, ErrorKind::Unreachable, "{err_posix:?}");

        // 3. SFTP-level permission denied on POSIX symlink (sftp_status: Some(3)) still skips cleanly.
        let mut perm_err = BrowserError::new(ErrorKind::Denied, "permission denied");
        perm_err.sftp_status = Some(3);
        let t_perm = DropOnReadLinkTransport {
            exts: Default::default(),
            node_is_dir: false,
            read_link_err: perm_err,
        };
        let plan_perm = build_plan_cancellable(
            &t_perm,
            "/src",
            &["item".into()],
            false,
            &CancellationToken::new(),
            None,
        )
        .await
        .expect("SFTP-level permission denied on symlink should skip");
        assert_eq!(plan_perm.skipped, 1);
    }

    #[tokio::test]
    async fn remote_torn_read_post_read_drift_rejected() {
        let srv = FakeServer::start(FakeConfig::tailscale(temp_root("remote-torn"))).await;
        let src_path = srv.root.join("live.bin");
        std::fs::write(&src_path, vec![b'A'; 4096]).unwrap();
        let t = srv.connect(&temp_root("trustREMOTETORN")).await;
        let plan = build_plan(&t, "/", &["live.bin".into()], false)
            .await
            .unwrap();

        struct MutateRemoteOnChunk {
            path: std::path::PathBuf,
            done: bool,
        }
        #[async_trait]
        impl CopySink for MutateRemoteOnChunk {
            async fn dir_begin(&mut self, _: &str, _: u32, _: i64) -> Result<(), BrowserError> {
                Ok(())
            }
            async fn dir_end(&mut self) -> Result<(), BrowserError> {
                Ok(())
            }
            async fn file_begin(&mut self, _: &str, _: &FileMeta) -> Result<(), BrowserError> {
                Ok(())
            }
            async fn file_chunk(&mut self, _: &[u8]) -> Result<(), BrowserError> {
                if !self.done {
                    self.done = true;
                    use std::io::Write as _;
                    let mut f = std::fs::OpenOptions::new()
                        .append(true)
                        .open(&self.path)
                        .unwrap();
                    f.write_all(b"APPENDED_DURING_READ").unwrap();
                }
                Ok(())
            }
            async fn file_end(&mut self, _: u32, _: i64) -> Result<(), BrowserError> {
                panic!("file_end must not run on torn read")
            }
            async fn symlink(&mut self, _: &str, _: &str) -> Result<bool, BrowserError> {
                Ok(true)
            }
            async fn place_selective(
                &mut self,
                _: &[String],
                _: bool,
                _: Option<&[String]>,
                _: &CancellationToken,
            ) -> Result<(Vec<String>, Vec<(String, String)>), BrowserError> {
                Ok((vec![], vec![]))
            }
            async fn remove(&mut self) -> Result<(), BrowserError> {
                Ok(())
            }
        }

        let mut sink = MutateRemoteOnChunk {
            path: src_path,
            done: false,
        };
        let mut prog = ProgressReporter::new(plan.total, noop_emit());
        let err = stream_plan(
            &t,
            "/",
            &plan,
            &mut sink,
            &mut prog,
            &CancellationToken::new(),
        )
        .await
        .expect_err("post-read size drift on remote source must be rejected");
        assert!(
            err.message.contains("Source file modified during transfer"),
            "unexpected error: {err:?}"
        );
        Box::new(t).close().await.unwrap();
    }

    #[tokio::test]
    async fn remote_preflight_missing_hardlink_rejects_before_uploading_any_bytes() {
        use std::sync::atomic::{AtomicU64, Ordering};

        struct CountingNoHardlink<'a> {
            inner: &'a dyn SftpTransport,
            creates: Arc<AtomicU64>,
            mkdirs: Arc<AtomicU64>,
        }
        #[async_trait]
        impl SftpTransport for CountingNoHardlink<'_> {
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
                self.mkdirs.fetch_add(1, Ordering::SeqCst);
                self.inner.mkdir(p, perm).await
            }
            async fn remove_file(&self, p: &str) -> Result<(), BrowserError> {
                self.inner.remove_file(p).await
            }
            async fn remove_dir(&self, p: &str) -> Result<(), BrowserError> {
                self.inner.remove_dir(p).await
            }
            async fn rename(&self, from: &str, to: &str) -> Result<(), BrowserError> {
                self.inner.rename(from, to).await
            }
            async fn posix_rename(&self, from: &str, to: &str) -> Result<(), BrowserError> {
                self.inner.posix_rename(from, to).await
            }
            async fn hardlink(&self, _from: &str, _to: &str) -> Result<(), BrowserError> {
                Err(BrowserError::unsupported("no hardlink"))
            }
            async fn symlink(&self, t: &str, p: &str) -> Result<(), BrowserError> {
                self.inner.symlink(t, p).await
            }
            async fn read_link(&self, p: &str) -> Result<String, BrowserError> {
                self.inner.read_link(p).await
            }
            async fn open_read(&self, p: &str) -> Result<Box<dyn RemoteReader>, BrowserError> {
                self.inner.open_read(p).await
            }
            async fn create_exclusive(
                &self,
                p: &str,
                perm: u32,
            ) -> Result<Box<dyn crate::browser::transport::RemoteWriter>, BrowserError>
            {
                self.creates.fetch_add(1, Ordering::SeqCst);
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
                false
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

        let srv_src = FakeServer::start(FakeConfig::tailscale(temp_root("preflight-hl-src"))).await;
        let srv_dst = FakeServer::start(FakeConfig::tailscale(temp_root("preflight-hl-dst"))).await;
        std::fs::write(srv_src.root.join("huge.bin"), vec![7u8; CHUNK * 2]).unwrap();
        let t_src = srv_src.connect(&temp_root("trustHLSRC")).await;
        let t_dst_raw = srv_dst.connect(&temp_root("trustHLDST")).await;
        let creates = Arc::new(AtomicU64::new(0));
        let mkdirs = Arc::new(AtomicU64::new(0));
        let t_dst = CountingNoHardlink {
            inner: &t_dst_raw,
            creates: Arc::clone(&creates),
            mkdirs: Arc::clone(&mkdirs),
        };
        let req = crate::browser::CopyRequest {
            src_target: "src-host".into(),
            src_user: Some("u".into()),
            src_dir: "/".into(),
            dst_target: "dst-host".into(),
            dst_user: Some("u".into()),
            dst_dir: "/".into(),
            names: vec!["huge.bin".into()],
            replace: false,
            replace_names: None,
        };
        let err = crate::browser::transfer::run_copy(
            &req,
            &crate::browser::transfer::Side::Remote {
                transport: &t_src,
                windows: false,
            },
            &crate::browser::transfer::Side::Remote {
                transport: &t_dst,
                windows: false,
            },
            CancellationToken::new(),
            noop_emit(),
        )
        .await
        .expect_err("missing hardlink in keep mode must fail pre-flight");
        assert_eq!(err.kind, ErrorKind::Unsupported);
        assert_eq!(err.destination_changed, Some(false));
        assert_eq!(
            creates.load(Ordering::SeqCst),
            0,
            "ZERO files may be created/uploaded before preflight hardlink rejection"
        );
        assert_eq!(
            mkdirs.load(Ordering::SeqCst),
            0,
            "ZERO staging directories may be created before preflight hardlink rejection"
        );
        assert!(stage_leftovers(&srv_dst.root).is_empty());
        Box::new(t_src).close().await.unwrap();
        Box::new(t_dst_raw).close().await.unwrap();
    }

    #[tokio::test]
    async fn remote_sink_no_per_chunk_flush_barrier() {
        use std::sync::atomic::{AtomicU64, Ordering};

        struct CountingWriter {
            inner: Box<dyn crate::browser::transport::RemoteWriter>,
            writes: Arc<AtomicU64>,
            flushes: Arc<AtomicU64>,
        }
        #[async_trait]
        impl crate::browser::transport::RemoteWriter for CountingWriter {
            async fn write_all(&mut self, data: &[u8]) -> Result<(), BrowserError> {
                self.writes.fetch_add(1, Ordering::SeqCst);
                self.inner.write_all(data).await
            }
            async fn flush(&mut self) -> Result<(), BrowserError> {
                self.flushes.fetch_add(1, Ordering::SeqCst);
                self.inner.flush().await
            }
            async fn close(self: Box<Self>) -> Result<(), BrowserError> {
                self.inner.close().await
            }
        }

        struct CountingWriteTransport<'a> {
            inner: &'a dyn SftpTransport,
            writes: Arc<AtomicU64>,
            flushes: Arc<AtomicU64>,
        }
        #[async_trait]
        impl SftpTransport for CountingWriteTransport<'_> {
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
            async fn rename(&self, from: &str, to: &str) -> Result<(), BrowserError> {
                self.inner.rename(from, to).await
            }
            async fn posix_rename(&self, from: &str, to: &str) -> Result<(), BrowserError> {
                self.inner.posix_rename(from, to).await
            }
            async fn hardlink(&self, from: &str, to: &str) -> Result<(), BrowserError> {
                self.inner.hardlink(from, to).await
            }
            async fn symlink(&self, t: &str, p: &str) -> Result<(), BrowserError> {
                self.inner.symlink(t, p).await
            }
            async fn read_link(&self, p: &str) -> Result<String, BrowserError> {
                self.inner.read_link(p).await
            }
            async fn open_read(&self, p: &str) -> Result<Box<dyn RemoteReader>, BrowserError> {
                self.inner.open_read(p).await
            }
            async fn create_exclusive(
                &self,
                p: &str,
                perm: u32,
            ) -> Result<Box<dyn crate::browser::transport::RemoteWriter>, BrowserError>
            {
                let w = self.inner.create_exclusive(p, perm).await?;
                Ok(Box::new(CountingWriter {
                    inner: w,
                    writes: Arc::clone(&self.writes),
                    flushes: Arc::clone(&self.flushes),
                }))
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

        let srv = FakeServer::start(FakeConfig::tailscale(temp_root("no-flush-barrier"))).await;
        let t_raw = srv.connect(&temp_root("trustNOFLUSH")).await;
        let writes = Arc::new(AtomicU64::new(0));
        let flushes = Arc::new(AtomicU64::new(0));
        let t = CountingWriteTransport {
            inner: &t_raw,
            writes: Arc::clone(&writes),
            flushes: Arc::clone(&flushes),
        };
        let mut sink = RemoteSink::open(&t, "/", &crate::browser::transfer::new_stage_tag())
            .await
            .unwrap();
        let meta = FileMeta {
            size: (CHUNK * 4) as u64,
            mode: 0o644,
            mtime: 0,
        };
        sink.file_begin("stream.bin", &meta).await.unwrap();
        let chunk = vec![0xABu8; CHUNK];
        for _ in 0..4 {
            sink.file_chunk(&chunk).await.unwrap();
        }
        assert_eq!(
            flushes.load(Ordering::SeqCst),
            0,
            "file_chunk must NOT flush every 256 KiB"
        );
        assert_eq!(writes.load(Ordering::SeqCst), 4);
        sink.file_end(0o644, 0).await.unwrap();
        assert_eq!(
            flushes.load(Ordering::SeqCst),
            1,
            "file_end flushes once before closing"
        );
        sink.remove().await.unwrap();
        Box::new(t_raw).close().await.unwrap();
    }

    #[tokio::test]
    async fn remote_to_remote_ring_buffer_streams_multichunk_and_closes_reader_on_error() {
        use std::sync::atomic::{AtomicBool, Ordering};

        // 1. Full multi-chunk remote-to-remote transfer through the bounded ring buffer.
        let srv_src = FakeServer::start(FakeConfig::tailscale(temp_root("r2r-ring-src"))).await;
        let srv_dst = FakeServer::start(FakeConfig::tailscale(temp_root("r2r-ring-dst"))).await;
        let mut payload = vec![0u8; CHUNK * 5 + 12_345];
        for (i, b) in payload.iter_mut().enumerate() {
            *b = ((i * 31) & 0xff) as u8;
        }
        std::fs::write(srv_src.root.join("movie.bin"), &payload).unwrap();
        let t_src = srv_src.connect(&temp_root("trustRINGSRC")).await;
        let t_dst = srv_dst.connect(&temp_root("trustRINGDST")).await;

        let req = crate::browser::CopyRequest {
            src_target: "peer-a".into(),
            src_user: Some("alice".into()),
            src_dir: "/".into(),
            dst_target: "peer-b".into(),
            dst_user: Some("bob".into()),
            dst_dir: "/".into(),
            names: vec!["movie.bin".into()],
            replace: false,
            replace_names: None,
        };
        let outcome = crate::browser::transfer::run_copy_resumable(
            &req,
            &crate::browser::transfer::Side::Remote {
                transport: &t_src,
                windows: false,
            },
            &crate::browser::transfer::Side::Remote {
                transport: &t_dst,
                windows: false,
            },
            CancellationToken::new(),
            noop_emit(),
            None,
        )
        .await
        .expect("ring-buffered remote-to-remote copy must succeed");
        assert_eq!(outcome.bytes, payload.len() as u64);
        assert_eq!(outcome.verified.as_deref(), Some("transport_only"));
        assert_eq!(
            std::fs::read(srv_dst.root.join("movie.bin")).unwrap(),
            payload
        );
        assert!(stage_leftovers(&srv_dst.root).is_empty());

        // 2. Consumer error mid-stream stops producer AND still awaits reader.close()!
        let closed = Arc::new(AtomicBool::new(false));
        struct TrackedReader {
            remaining: usize,
            closed: Arc<AtomicBool>,
        }
        #[async_trait]
        impl RemoteReader for TrackedReader {
            async fn read(&mut self, buf: &mut [u8]) -> Result<usize, BrowserError> {
                let n = self.remaining.min(buf.len());
                buf[..n].fill(0x55);
                self.remaining -= n;
                Ok(n)
            }
            async fn close(self: Box<Self>) -> Result<(), BrowserError> {
                self.closed.store(true, Ordering::SeqCst);
                Ok(())
            }
        }
        struct FailSecondChunkSink {
            calls: usize,
        }
        #[async_trait]
        impl CopySink for FailSecondChunkSink {
            async fn dir_begin(&mut self, _: &str, _: u32, _: i64) -> Result<(), BrowserError> {
                Ok(())
            }
            async fn dir_end(&mut self) -> Result<(), BrowserError> {
                Ok(())
            }
            async fn file_begin(&mut self, _: &str, _: &FileMeta) -> Result<(), BrowserError> {
                Ok(())
            }
            async fn file_chunk(&mut self, _: &[u8]) -> Result<(), BrowserError> {
                self.calls += 1;
                if self.calls >= 2 {
                    return Err(BrowserError::new(
                        ErrorKind::Unreachable,
                        "simulated destination drop",
                    ));
                }
                Ok(())
            }
            async fn file_end(&mut self, _: u32, _: i64) -> Result<(), BrowserError> {
                Ok(())
            }
            async fn symlink(&mut self, _: &str, _: &str) -> Result<bool, BrowserError> {
                Ok(true)
            }
            async fn place_selective(
                &mut self,
                _: &[String],
                _: bool,
                _: Option<&[String]>,
                _: &CancellationToken,
            ) -> Result<(Vec<String>, Vec<(String, String)>), BrowserError> {
                Ok((vec![], vec![]))
            }
            async fn remove(&mut self) -> Result<(), BrowserError> {
                Ok(())
            }
        }
        let item = PlanItem {
            rel: "stream.bin".into(),
            kind: PlanKind::File,
            size: (CHUNK * 10) as u64,
            mode: 0o644,
            mtime: 0,
        };
        let mut failing_sink = FailSecondChunkSink { calls: 0 };
        let mut prog = ProgressReporter::new(item.size, noop_emit());
        let ctx = TransferContext::default();
        let (sha_res, _, close_res) = sink_file_ring_buffered(
            &mut failing_sink,
            "stream.bin",
            &item,
            0,
            Sha256::new(),
            true,
            Box::new(TrackedReader {
                remaining: item.size as usize,
                closed: Arc::clone(&closed),
            }),
            &mut prog,
            &CancellationToken::new(),
            &ctx,
        )
        .await;
        assert_eq!(sha_res.unwrap_err().kind, ErrorKind::Unreachable);
        close_res.unwrap();
        assert!(
            closed.load(Ordering::SeqCst),
            "ring-buffer producer MUST await reader.close() even on consumer error"
        );

        Box::new(t_src).close().await.unwrap();
        Box::new(t_dst).close().await.unwrap();
    }

    #[tokio::test]
    async fn remote_per_file_fault_isolation_continues_past_missing_files() {
        let srv_src = FakeServer::start(FakeConfig::tailscale(temp_root("r-iso-src"))).await;
        let srv_dst = FakeServer::start(FakeConfig::tailscale(temp_root("r-iso-dst"))).await;
        std::fs::write(srv_src.root.join("ok.txt"), b"remote-ok").unwrap();
        let t_src = srv_src.connect(&temp_root("trustRISOSRC")).await;
        let t_dst = srv_dst.connect(&temp_root("trustRISODST")).await;

        let req = crate::browser::CopyRequest {
            src_target: "peer-a".into(),
            src_user: Some("alice".into()),
            src_dir: "/".into(),
            dst_target: "peer-b".into(),
            dst_user: Some("bob".into()),
            dst_dir: "/".into(),
            names: vec!["missing.txt".into(), "ok.txt".into()],
            replace: false,
            replace_names: None,
        };
        let cfg = crate::browser::transfer::CopyResumeConfig {
            job_id: "job-remote-iso".into(),
            stage_tag: None,
            state_db: None,
            isolate_file_errors: true,
        };
        let outcome = crate::browser::transfer::run_copy_resumable(
            &req,
            &crate::browser::transfer::Side::Remote {
                transport: &t_src,
                windows: false,
            },
            &crate::browser::transfer::Side::Remote {
                transport: &t_dst,
                windows: false,
            },
            CancellationToken::new(),
            noop_emit(),
            Some(cfg),
        )
        .await
        .expect("isolated remote batch must succeed for healthy files");
        assert_eq!(
            std::fs::read(srv_dst.root.join("ok.txt")).unwrap(),
            b"remote-ok"
        );
        assert_eq!(outcome.failed_items.len(), 1);
        assert_eq!(outcome.failed_items[0].rel_path, "missing.txt");
        assert_eq!(outcome.failed_items[0].kind, ErrorKind::Notfound);
        Box::new(t_src).close().await.unwrap();
        Box::new(t_dst).close().await.unwrap();
    }

    #[tokio::test]
    async fn p2_wire_remote_statvfs_preflight_disk_full_and_sftp_resume_check_file_sha256() {
        // 1. Remote SFTP destination advertising `statvfs@openssh.com` with low
        //    free space fails pre-flight with typed `ErrorKind::DiskFull` before
        //    creating any stage dir.
        let srv_src = FakeServer::start({
            let mut cfg = FakeConfig::tailscale(temp_root("p2w-src"));
            cfg.advertise_check_file = true;
            cfg
        })
        .await;
        let srv_full = FakeServer::start({
            let mut cfg = FakeConfig::tailscale(temp_root("p2w-full"));
            cfg.advertise_statvfs = true;
            cfg.statvfs_avail_bytes = Some(1024);
            cfg
        })
        .await;
        let payload = vec![0x5Au8; 128 * 1024];
        std::fs::write(srv_src.root.join("big.bin"), &payload).unwrap();

        let t_src = srv_src.connect(&temp_root("trustP2WSRC")).await;
        let t_full = srv_full.connect(&temp_root("trustP2WFULL")).await;
        let req_full = crate::browser::CopyRequest {
            src_target: "peer-a".into(),
            src_user: Some("alice".into()),
            src_dir: "/".into(),
            dst_target: "peer-full".into(),
            dst_user: Some("bob".into()),
            dst_dir: "/".into(),
            names: vec!["big.bin".into()],
            replace: false,
            replace_names: None,
        };
        let err = crate::browser::transfer::run_copy_resumable(
            &req_full,
            &crate::browser::transfer::Side::Remote {
                transport: &t_src,
                windows: false,
            },
            &crate::browser::transfer::Side::Remote {
                transport: &t_full,
                windows: false,
            },
            CancellationToken::new(),
            noop_emit(),
            None,
        )
        .await
        .expect_err("low statvfs free space must fail pre-flight with DiskFull");
        assert_eq!(err.kind, ErrorKind::DiskFull, "{err:?}");
        assert_eq!(err.destination_changed, Some(false));
        assert!(stage_leftovers(&srv_full.root).is_empty());
        Box::new(t_full).close().await.unwrap();

        // 2. Resumable RemoteSink + remote source with `check-file` SHA-256 and
        //    `open_read_at` / `open_write_resume`: pre-populate half-staged file
        //    + SQLite checkpoint, resume tail, verify end-to-end SHA-256!
        let srv_dst = FakeServer::start({
            let mut cfg = FakeConfig::tailscale(temp_root("p2w-dst"));
            cfg.advertise_check_file = true;
            cfg.advertise_statvfs = true;
            cfg.statvfs_avail_bytes = Some(512 * 1024 * 1024);
            cfg
        })
        .await;
        let t_dst = srv_dst.connect(&temp_root("trustP2WDST")).await;

        let db_dir = temp_root("p2w-db");
        let db =
            std::sync::Arc::new(crate::state_db::StateDb::open_at(db_dir.join("s.db")).unwrap());
        let job_id = "job-p2w-sftp-resume".to_string();
        let tag = crate::browser::transfer::new_stage_tag();
        let txid = crate::browser::transfer::resumable_txid(&job_id, &tag);
        let stage_dir = srv_dst.root.join(stage_dir_name(&tag));
        std::fs::create_dir_all(&stage_dir).unwrap();
        std::fs::write(stage_dir.join(TXID_MARKER_NAME), format!("{txid}\n")).unwrap();
        let split = 64 * 1024usize;
        std::fs::write(stage_dir.join("big.bin"), &payload[..split]).unwrap();

        let src_meta = t_src.lstat("/big.bin").await.unwrap().unwrap();
        let prefix_sha = crate::browser::transfer::sha256_hex(&payload[..split]);
        let req_ok = crate::browser::CopyRequest {
            src_target: "peer-a".into(),
            src_user: Some("alice".into()),
            src_dir: "/".into(),
            dst_target: "peer-dst".into(),
            dst_user: Some("bob".into()),
            dst_dir: "/".into(),
            names: vec!["big.bin".into()],
            replace: false,
            replace_names: None,
        };
        let now = crate::state_db::now_ms();
        db.upsert_job(&crate::state_db::TransferJobRow {
            id: job_id.clone(),
            kind: crate::state_db::JOB_KIND_BROWSER_COPY.into(),
            request_json: serde_json::to_string(&req_ok).unwrap(),
            status: crate::state_db::JOB_STATUS_RUNNING.into(),
            attempt: 1,
            max_attempts: 5,
            next_retry_at_ms: None,
            bytes_done: split as u64,
            bytes_total: payload.len() as u64,
            resumed_bytes: 0,
            stage_tag: Some(tag.clone()),
            destination_changed: false,
            verified: None,
            error: None,
            error_kind: None,
            created_at_ms: now,
            updated_at_ms: now,
        })
        .unwrap();
        db.upsert_item_checkpoint(&crate::state_db::TransferItemRow {
            job_id: job_id.clone(),
            rel_path: "big.bin".into(),
            item_kind: "file".into(),
            size: payload.len() as u64,
            mtime: src_meta.mtime,
            bytes_committed: split as u64,
            prefix_hash: Some(prefix_sha),
            final_sha256: None,
            status: crate::state_db::ITEM_STATUS_IN_PROGRESS.into(),
            error: None,
            error_kind: None,
            updated_at_ms: now,
        })
        .unwrap();

        let cfg = crate::browser::transfer::CopyResumeConfig {
            job_id: job_id.clone(),
            stage_tag: Some(tag.clone()),
            state_db: Some(Arc::clone(&db)),
            isolate_file_errors: true,
        };
        let outcome = crate::browser::transfer::run_copy_resumable(
            &req_ok,
            &crate::browser::transfer::Side::Remote {
                transport: &t_src,
                windows: false,
            },
            &crate::browser::transfer::Side::Remote {
                transport: &t_dst,
                windows: false,
            },
            CancellationToken::new(),
            noop_emit(),
            Some(cfg),
        )
        .await
        .expect("SFTP resumable copy with open_read_at/open_write_resume/check_file_sha256 must succeed");
        assert_eq!(outcome.resumed_bytes, split as u64);
        assert_eq!(outcome.verified.as_deref(), Some(VERIFIED_END_TO_END));
        assert_eq!(
            std::fs::read(srv_dst.root.join("big.bin")).unwrap(),
            payload
        );
        assert!(stage_leftovers(&srv_dst.root).is_empty());

        // 3. RemoteSink::file_verify_sha256 rejects a mismatched digest with
        //    typed ErrorKind::ChecksumMismatch and deletes the corrupted stage file.
        let tag2 = crate::browser::transfer::new_stage_tag();
        let mut sink = RemoteSink::open(&t_dst, "/", &tag2).await.unwrap();
        let meta = FileMeta {
            size: 5,
            mode: 0o644,
            mtime: 1_700_000_000,
        };
        sink.file_begin("corrupt.bin", &meta).await.unwrap();
        sink.file_chunk(b"hello").await.unwrap();
        let bad_sha = "0".repeat(64);
        let verr = sink
            .file_end_verified(meta.mode, meta.mtime, Some(&bad_sha))
            .await
            .expect_err("mismatched remote SHA-256 must fail");
        assert_eq!(verr.kind, ErrorKind::ChecksumMismatch, "{verr:?}");
        sink.remove().await.unwrap();

        Box::new(t_src).close().await.unwrap();
        Box::new(t_dst).close().await.unwrap();
    }
}
