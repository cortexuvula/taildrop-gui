//! Unix local side: the FULL handle-bound invariant set (report §7.4 rows
//! 1-5, "Local full" — no SFTP ceiling here). Faithful Rust port of the
//! plugin's bound-handle local engine (bin/tailfiles:735-1013):
//!
//!   - destination dir held by fd from open to placement (open_top)
//!   - staging dir created exclusively (mkdirat 0700), opened O_NOFOLLOW,
//!     identity-checked (euid owner, mode 0700, empty), and held by fd from
//!     creation until removal — never looked up by name again while in use
//!   - files created O_WRONLY|O_CREAT|O_EXCL|O_NOFOLLOW 0600, chmod/utime
//!     through the held fd on close
//!   - dirs opened via open_dir_at: lstat-isdir, open O_NOFOLLOW, then
//!     dev/ino re-check against the pre-open lstat (swap detection)
//!   - source files opened O_RDONLY|O_NOFOLLOW|O_NONBLOCK with the same
//!     dev/ino re-check; exactly st_size bytes are read (a file that shrinks
//!     mid-copy fails the copy)
//!   - placement: renameat2(RENAME_NOREPLACE) on Linux, renameatx_np with
//!     RENAME_EXCL on macOS; EINVAL/ENOSYS/EOPNOTSUPP fail CLOSED (the item
//!     is not moved); EEXIST drives the consent/merge/replace matrix from
//!     `place`
//!   - removal: empty the stage through the held fd (depth-bounded), then
//!     unlink the NAME only while lstat(name) still matches the held fd's
//!     dev/ino — a planted lookalike is never touched
//!
//! Non-Unix platforms: the whole module is #[cfg(unix)]; callers fail closed
//! with an `unsupported` error rather than shipping a weaker local engine.

use std::collections::HashSet;
use std::ffi::{CStr, CString, OsString};
use std::os::fd::{AsRawFd, IntoRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStringExt;
use std::sync::Arc;

use async_trait::async_trait;
use sha2::{Digest as _, Sha256};
use tokio_util::sync::CancellationToken;

use crate::browser::agent::{
    is_resume_mismatch, validate_sha256_hex, validate_txid, AGENT_RC_CHECKSUM_MISMATCH,
    AGENT_RC_RESUME_MISMATCH,
};
use crate::browser::guards;
use crate::browser::transfer::place::{
    place_action, rename_errno_outcome, ItemKind, PlaceAction, RenameOutcome,
};
use crate::browser::transfer::{
    is_isolatable_file_error, sha256_hex_bytes, stage_dir_name, CopySink, FileMeta,
    ProgressReporter, TransferContext, CHECKPOINT_INTERVAL_BYTES, CHUNK, EMPTY_SHA256_HEX,
    TXID_MARKER_NAME,
};
use crate::browser::{BrowserError, ErrorKind, MAX_DEPTH};

/// Injectable `fsync` + `close` seam for `LocalSink` durability tests (so `EIO`
/// / `ENOSPC` propagation on `fsync` and `close(fd)` is deterministically
/// tested without corrupting a real disk).
pub trait FileSyncClose: Send + Sync {
    fn fsync(&self, fd: RawFd) -> std::io::Result<()>;
    fn close(&self, fd: RawFd) -> std::io::Result<()>;
}

pub struct RealSyncClose;

impl FileSyncClose for RealSyncClose {
    fn fsync(&self, fd: RawFd) -> std::io::Result<()> {
        loop {
            let rc = unsafe { libc::fsync(fd) };
            if rc == 0 {
                return Ok(());
            }
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(e);
        }
    }

    fn close(&self, fd: RawFd) -> std::io::Result<()> {
        let rc = unsafe { libc::close(fd) };
        if rc == 0 {
            return Ok(());
        }
        let e = std::io::Error::last_os_error();
        // Per POSIX/Linux, EINTR on close leaves the fd closed; propagate all
        // real writeback/storage errors (EIO, ENOSPC, EDQUOT, etc.).
        if e.raw_os_error() == Some(libc::EINTR) {
            return Ok(());
        }
        Err(e)
    }
}

async fn run_blocking<F, T>(f: F) -> Result<T, BrowserError>
where
    F: FnOnce() -> Result<T, BrowserError> + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| BrowserError::other(format!("local I/O worker failed: {e}")))?
}

fn write_all_fd(fd: RawFd, data: &[u8]) -> std::io::Result<()> {
    let mut off = 0usize;
    while off < data.len() {
        let n = unsafe { libc::write(fd, data[off..].as_ptr().cast(), data.len() - off) };
        if n < 0 {
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(e);
        }
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "short write to staged file",
            ));
        }
        off += n as usize;
    }
    Ok(())
}

fn read_chunk_fd(fd: RawFd, buf: &mut [u8]) -> std::io::Result<usize> {
    loop {
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n < 0 {
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(e);
        }
        return Ok(n as usize);
    }
}

fn hash_prefix_fd(fd: RawFd, offset: u64) -> std::io::Result<Option<Sha256>> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; CHUNK];
    let mut left = offset;
    while left > 0 {
        let want = std::cmp::min(left, CHUNK as u64) as usize;
        let n = read_chunk_fd(fd, &mut buf[..want])?;
        if n == 0 {
            return Ok(None);
        }
        hasher.update(&buf[..n]);
        left -= n as u64;
    }
    Ok(Some(hasher))
}

fn finalize_fd_sync_close(
    fd: OwnedFd,
    mode: u32,
    mtime: i64,
    sync_close: &dyn FileSyncClose,
) -> Result<(), BrowserError> {
    let raw = fd.into_raw_fd();
    // Source mode/date through the held fd, then fsync + checked close.
    // FILES are masked 0o777 (W1): setuid/setgid/sticky never propagate.
    unsafe {
        libc::fchmod(raw, (mode & 0o777) as libc::mode_t);
    }
    set_times(raw, mtime);
    let sync_res = sync_close.fsync(raw);
    let close_res = sync_close.close(raw);
    sync_res.map_err(|e| map_io(e, "fsyncing staged file"))?;
    close_res.map_err(|e| map_io(e, "closing staged file"))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// fd primitives
// ---------------------------------------------------------------------------

const O_DIR: libc::c_int = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;

fn cstr(s: &str) -> Result<CString, BrowserError> {
    CString::new(s)
        .map_err(|_| BrowserError::new(ErrorKind::Other, "path contains an interior NUL byte"))
}

fn io_err_kind(e: &std::io::Error) -> ErrorKind {
    match e.raw_os_error() {
        Some(libc::EACCES) | Some(libc::EPERM) => ErrorKind::Denied,
        Some(libc::ENOENT) | Some(libc::ENOTDIR) => ErrorKind::Notfound,
        Some(libc::EEXIST) => ErrorKind::Exists,
        Some(libc::ENOSPC) | Some(libc::EDQUOT) => ErrorKind::DiskFull,
        Some(libc::ETIMEDOUT) => ErrorKind::Timeout,
        _ => match e.kind() {
            std::io::ErrorKind::StorageFull => ErrorKind::DiskFull,
            std::io::ErrorKind::TimedOut => ErrorKind::Timeout,
            _ => ErrorKind::Other,
        },
    }
}

fn map_io(e: std::io::Error, what: &str) -> BrowserError {
    let msg = format!("{what}: {e}");
    match io_err_kind(&e) {
        ErrorKind::DiskFull => BrowserError::disk_full(msg),
        ErrorKind::Timeout => BrowserError::timeout(msg),
        kind => BrowserError::new(kind, msg),
    }
}

/// Open a directory the copy will read from / write into (plugin open_top).
pub fn open_top(path: &str) -> Result<OwnedFd, BrowserError> {
    let c = cstr(path)?;
    let fd = unsafe { libc::open(c.as_ptr(), O_DIR) };
    if fd < 0 {
        let e = std::io::Error::last_os_error();
        let kind = match e.raw_os_error() {
            Some(libc::EACCES) => ErrorKind::Denied,
            _ => ErrorKind::Notfound,
        };
        return Err(BrowserError::new(
            kind,
            format!("Can't open {} ({e})", path),
        ));
    }
    // SAFETY: fd was just created by a successful open().
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

use std::os::fd::FromRawFd as _;

fn fstat_fd(fd: RawFd) -> std::io::Result<libc::stat> {
    let mut st = unsafe { std::mem::zeroed::<libc::stat>() };
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(st)
}

fn statat(fd: RawFd, name: &CStr, follow: bool) -> std::io::Result<libc::stat> {
    let mut st = unsafe { std::mem::zeroed::<libc::stat>() };
    let flags = if follow { 0 } else { libc::AT_SYMLINK_NOFOLLOW };
    if unsafe { libc::fstatat(fd, name.as_ptr(), &mut st, flags) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(st)
}

/// fd of folder `name` inside folder `pfd`, but only if it is a real folder
/// and the VERY one that was examined (dev/ino re-check) — plugin
/// open_dir_at. `Ok(None)` when the check fails; the caller treats that as
/// "changed while it was being copied".
fn open_dir_at(pfd: RawFd, name: &CStr) -> std::io::Result<Option<OwnedFd>> {
    let st = statat(pfd, name, false)?;
    if st.st_mode & libc::S_IFMT != libc::S_IFDIR {
        return Ok(None);
    }
    let fd = unsafe { libc::openat(pfd, name.as_ptr(), O_DIR | libc::O_NOFOLLOW) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: successful openat.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let fst = fstat_fd(owned.as_raw_fd())?;
    if (fst.st_dev, fst.st_ino) != (st.st_dev, st.st_ino) {
        return Ok(None);
    }
    Ok(Some(owned))
}

/// Names in the folder fd holds, rewound first (a listing of an fd that was
/// listed before can otherwise come back stale — plugin names_at). Raw
/// bytes: non-UTF-8 names are surfaced as None text and SKIPPED+COUNTED by
/// the walker (M0: never corrupt, never guess).
struct RawName {
    raw: CString,
    text: Option<String>,
}

/// Reset thread-local `errno` to 0 before calling `libc::readdir` so a NULL
/// return distinguishes genuine EOF (`errno == 0`) from an enumeration error
/// like `EIO` (Finding #18).
#[inline]
unsafe fn clear_errno() {
    set_errno(0);
}

#[inline]
unsafe fn set_errno(value: libc::c_int) {
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
    {
        *libc::__error() = value;
    }
    #[cfg(target_os = "linux")]
    {
        *libc::__errno_location() = value;
    }
}

struct DirGuard(*mut libc::DIR);
impl Drop for DirGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                libc::closedir(self.0);
            }
        }
    }
}

/// Read directory entry names from a held `fd` via `fdopendir(dup(fd))`.
/// Finding #18: resets/checks `errno` around `readdir` so I/O failures are
/// propagated instead of returning a truncated partial listing, and always
/// closes the directory stream via `DirGuard`.
fn names_at(fd: RawFd) -> std::io::Result<Vec<RawName>> {
    names_at_with(fd, |dir| unsafe { libc::readdir(dir) })
}

fn names_at_with(
    fd: RawFd,
    mut next: impl FnMut(*mut libc::DIR) -> *mut libc::dirent,
) -> std::io::Result<Vec<RawName>> {
    unsafe {
        libc::lseek(fd, 0, libc::SEEK_SET);
    }
    let dup = unsafe { libc::dup(fd) };
    if dup < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let dp = unsafe { libc::fdopendir(dup) };
    if dp.is_null() {
        let e = std::io::Error::last_os_error();
        unsafe { libc::close(dup) };
        return Err(e);
    }
    let dir_guard = DirGuard(dp);
    let mut out = Vec::new();
    loop {
        unsafe { clear_errno() };
        let ent = next(dir_guard.0);
        if ent.is_null() {
            let e = std::io::Error::last_os_error();
            if e.raw_os_error().unwrap_or(0) != 0 {
                return Err(e);
            }
            break;
        }
        let name = unsafe { CStr::from_ptr((*ent).d_name.as_ptr()) };
        if name.to_bytes() == b"." || name.to_bytes() == b".." {
            continue;
        }
        let bytes = name.to_bytes().to_vec();
        // Interior NUL impossible from readdir; if it ever happens, drop.
        if let Ok(raw) = CString::new(bytes.clone()) {
            out.push(RawName {
                raw,
                text: String::from_utf8(bytes).ok(),
            });
        }
    }
    drop(dir_guard); // closes dp and dup
    out.sort_by(|a, b| a.raw.as_bytes().cmp(b.raw.as_bytes()));
    Ok(out)
}

/// Read exact raw symlink target bytes without lossy UTF-8 decoding
/// (Finding #23).
fn readlink_at(fd: RawFd, name: &CStr) -> std::io::Result<Vec<u8>> {
    let mut buf = vec![0u8; libc::PATH_MAX as usize];
    let n = unsafe { libc::readlinkat(fd, name.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
    if n < 0 {
        return Err(std::io::Error::last_os_error());
    }
    buf.truncate(n as usize);
    Ok(buf)
}

fn set_times(fd: RawFd, mtime: i64) {
    let ts = libc::timespec {
        tv_sec: mtime as libc::time_t,
        tv_nsec: 0,
    };
    let times = [ts, ts];
    unsafe {
        libc::futimens(fd, times.as_ptr());
    }
}

// ---------------------------------------------------------------------------
// Pre-walk: total size for progress (plugin local_size)
// ---------------------------------------------------------------------------

/// Finding #30: resolve local directory identities `(st_dev, st_ino)` across
/// `dst_dir` and all of its ancestors so symlinks, macOS APFS firmlinks
/// (`/Users` vs `/System/Volumes/Data/Users`), and bind mounts cannot bypass
/// the string-only copy-into-itself guard before staging is created.
pub fn check_local_copy_into_self(
    src_dir: &str,
    dst_dir: &str,
    names: &[String],
) -> Result<(u64, u64), BrowserError> {
    use std::collections::HashSet;
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;

    let dst_meta = std::fs::metadata(dst_dir).map_err(|e| map_io(e, dst_dir))?;
    if !dst_meta.is_dir() {
        return Err(
            BrowserError::new(ErrorKind::Other, format!("{dst_dir} is not a folder"))
                .with_destination_changed(false),
        );
    }
    let dst_id = (dst_meta.dev(), dst_meta.ino());

    // Collect (dev, ino) of dst_dir and every ancestor (both as-written AND
    // canonicalized, so symlinked intermediate parents AND firmlinks/bind mounts
    // are all captured).
    let mut dst_ancestors: HashSet<(u64, u64)> = HashSet::new();
    dst_ancestors.insert(dst_id);
    for root in [
        Some(Path::new(dst_dir).to_path_buf()),
        std::fs::canonicalize(dst_dir).ok(),
    ]
    .into_iter()
    .flatten()
    {
        let mut cur: Option<&Path> = Some(root.as_path());
        while let Some(p) = cur {
            if let Ok(m) = std::fs::metadata(p) {
                dst_ancestors.insert((m.dev(), m.ino()));
            }
            cur = p.parent();
        }
    }

    if let Ok(src_meta) = std::fs::metadata(src_dir) {
        if (src_meta.dev(), src_meta.ino()) == dst_id {
            return Err(
                BrowserError::new(ErrorKind::Other, "Can't copy a folder onto itself")
                    .with_destination_changed(false),
            );
        }
    }

    let pfd = open_top(src_dir)?;
    for n in names {
        let c = cstr(n)?;
        if let Ok(st) = statat(pfd.as_raw_fd(), &c, false) {
            if st.st_mode & libc::S_IFMT == libc::S_IFDIR {
                #[allow(clippy::unnecessary_cast)]
                let id = (st.st_dev as u64, st.st_ino as u64);
                if dst_ancestors.contains(&id) {
                    return Err(BrowserError::new(
                        ErrorKind::Other,
                        "Can't copy a folder into itself",
                    )
                    .with_destination_changed(false));
                }
            }
        }
    }
    Ok(dst_id)
}

/// Pre-walked metadata for local sources: byte total, max single-file size
/// (for FAT32 4 GiB pre-flight), max path component byte length (for `NAME_MAX`),
/// and which top-level names contain regular files (for `RemoteSink` missing-
/// hardlink pre-flight).
#[derive(Debug, Default)]
pub struct LocalInventory {
    pub total_bytes: u64,
    pub max_file_bytes: u64,
    pub max_component_bytes: usize,
    pub top_has_regular_file: HashSet<String>,
}

/// Pre-walked byte total for the progress denominator (the plugin's `T`
/// record for local sources). Symlinks and specials contribute 0.
#[allow(dead_code)]
pub fn total_size(dir: &str, names: &[String]) -> Result<u64, BrowserError> {
    let cancel = std::sync::atomic::AtomicBool::new(false);
    total_size_cancellable(dir, names, &cancel, &[])
}

/// Finding #19 & Audit Bug #13: cooperative-cancellation local inventory
/// designed to run on `tokio::task::spawn_blocking`, aborting if any descended
/// directory matches `forbidden_ids` (e.g. `dst_id` reached mid-tree via APFS
/// firmlink or Linux bind mount).
pub fn total_size_cancellable(
    dir: &str,
    names: &[String],
    cancel: &std::sync::atomic::AtomicBool,
    forbidden_ids: &[(u64, u64)],
) -> Result<u64, BrowserError> {
    Ok(local_inventory_cancellable(dir, names, cancel, forbidden_ids, false)?.total_bytes)
}

/// Full pre-flight local inventory (size totals, max single-file size,
/// `NAME_MAX` component length, and top-level regular-file flags).
pub fn local_inventory_cancellable(
    dir: &str,
    names: &[String],
    cancel: &std::sync::atomic::AtomicBool,
    forbidden_ids: &[(u64, u64)],
    isolate_file_errors: bool,
) -> Result<LocalInventory, BrowserError> {
    use std::sync::atomic::Ordering;
    if cancel.load(Ordering::Acquire) {
        return Err(
            BrowserError::new(ErrorKind::Other, "Cancelled").with_destination_changed(false)
        );
    }
    let pfd = open_top(dir)?;
    let mut inv = LocalInventory::default();
    for n in names {
        if cancel.load(Ordering::Acquire) {
            return Err(
                BrowserError::new(ErrorKind::Other, "Cancelled").with_destination_changed(false)
            );
        }
        inv.max_component_bytes = inv.max_component_bytes.max(n.len());
        let c = cstr(n)?;
        inventory_at(
            pfd.as_raw_fd(),
            &c,
            n,
            0,
            cancel,
            forbidden_ids,
            isolate_file_errors,
            &mut inv,
        )?;
    }
    Ok(inv)
}

#[allow(clippy::too_many_arguments)]
fn inventory_at(
    pfd: RawFd,
    name: &CStr,
    top_name: &str,
    depth: usize,
    cancel: &std::sync::atomic::AtomicBool,
    forbidden_ids: &[(u64, u64)],
    isolate_file_errors: bool,
    inv: &mut LocalInventory,
) -> Result<(), BrowserError> {
    use std::sync::atomic::Ordering;
    if cancel.load(Ordering::Acquire) {
        return Err(
            BrowserError::new(ErrorKind::Other, "Cancelled").with_destination_changed(false)
        );
    }
    if depth > MAX_DEPTH {
        return Err(BrowserError::new(
            ErrorKind::Other,
            "folders nested too deeply to copy",
        ));
    }
    inv.max_component_bytes = inv.max_component_bytes.max(name.to_bytes().len());
    let st = match statat(pfd, name, false) {
        Ok(st) => st,
        Err(_) => return Ok(()), // vanished/unreadable; the streaming walk reports it
    };
    let fmt = st.st_mode & libc::S_IFMT;
    if fmt == libc::S_IFREG {
        let sz = st.st_size.max(0) as u64;
        inv.total_bytes = inv.total_bytes.saturating_add(sz);
        inv.max_file_bytes = inv.max_file_bytes.max(sz);
        inv.top_has_regular_file.insert(top_name.to_string());
        return Ok(());
    }
    if fmt == libc::S_IFDIR {
        #[allow(clippy::unnecessary_cast)]
        let st_id = (st.st_dev as u64, st.st_ino as u64);
        if forbidden_ids.contains(&st_id) {
            return Err(
                BrowserError::new(ErrorKind::Other, "Can't copy a folder into itself")
                    .with_destination_changed(false),
            );
        }
        let open_res = open_dir_at(pfd, name);
        let fd_opt = match open_res {
            Ok(fd) => fd,
            Err(e)
                if isolate_file_errors
                    && matches!(io_err_kind(&e), ErrorKind::Denied | ErrorKind::Notfound) =>
            {
                // Defer per-item fault isolation to the streaming walk so the
                // failed item is accurately recorded in `failed_items`.
                return Ok(());
            }
            Err(e) => return Err(map_io(e, "folder changed")),
        };
        if let Some(fd) = fd_opt {
            if let Ok(fst) = fstat_fd(fd.as_raw_fd()) {
                #[allow(clippy::unnecessary_cast)]
                let fd_id = (fst.st_dev as u64, fst.st_ino as u64);
                if forbidden_ids.contains(&fd_id) {
                    return Err(BrowserError::new(
                        ErrorKind::Other,
                        "Can't copy a folder into itself",
                    )
                    .with_destination_changed(false));
                }
            }
            let entries = match names_at(fd.as_raw_fd()) {
                Ok(e) => e,
                Err(e)
                    if isolate_file_errors
                        && matches!(io_err_kind(&e), ErrorKind::Denied | ErrorKind::Notfound) =>
                {
                    return Ok(());
                }
                Err(e) => return Err(map_io(e, "listing")),
            };
            for entry in entries {
                if cancel.load(Ordering::Acquire) {
                    return Err(BrowserError::new(ErrorKind::Other, "Cancelled")
                        .with_destination_changed(false));
                }
                inventory_at(
                    fd.as_raw_fd(),
                    &entry.raw,
                    top_name,
                    depth + 1,
                    cancel,
                    forbidden_ids,
                    isolate_file_errors,
                    inv,
                )?;
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Streaming walk (plugin local_walk / local_records)
// ---------------------------------------------------------------------------

/// Walk the selected names under `dir`, driving `sink` in depth-first order.
/// Returns the skipped count (specials, control-char names, non-UTF-8 names).
/// Audit Bug #13: aborts with `"Can't copy a folder into itself"` if any
/// descended directory matches `forbidden_ids` (`dst_id` or `stage_id`).
#[cfg_attr(not(test), allow(dead_code))]
pub async fn stream_names(
    dir: &str,
    names: &[String],
    sink: &mut dyn CopySink,
    prog: &mut ProgressReporter,
    cancel: &CancellationToken,
    forbidden_ids: &[(u64, u64)],
) -> Result<u32, BrowserError> {
    let mut ctx = TransferContext::default();
    stream_names_with_ctx(dir, names, sink, prog, cancel, forbidden_ids, &mut ctx).await
}

/// Resumable, SHA-256 verified, torn-read checked, fault-isolated local source
/// walker. All blocking POSIX syscalls run via `tokio::task::spawn_blocking`.
pub(crate) async fn stream_names_with_ctx(
    dir: &str,
    names: &[String],
    sink: &mut dyn CopySink,
    prog: &mut ProgressReporter,
    cancel: &CancellationToken,
    forbidden_ids: &[(u64, u64)],
    ctx: &mut TransferContext,
) -> Result<u32, BrowserError> {
    let dir_owned = dir.to_string();
    let pfd = Arc::new(run_blocking(move || open_top(&dir_owned)).await?);
    let mut skipped = 0u32;
    for n in names {
        if let Some(why) = guards::control_char_problem(n) {
            return Err(BrowserError::new(ErrorKind::Other, format!("{n:?} {why}")));
        }
        let c = cstr(n)?;
        skipped += walk_at(
            Arc::clone(&pfd),
            c,
            n,
            sink,
            prog,
            cancel,
            0,
            forbidden_ids,
            ctx,
        )
        .await?;
    }
    Ok(skipped)
}

#[allow(clippy::unnecessary_cast)]
fn stat_mtime_pair(st: &libc::stat) -> (i64, i64) {
    (st.st_mtime as i64, st.st_mtime_nsec as i64)
}

#[allow(clippy::unnecessary_cast)]
fn stat_mode_u32(mode: libc::mode_t) -> u32 {
    mode as u32
}

/// Boxed return: recursive async walk (E0733) + provably Send for the
/// spawned copy task.
#[allow(clippy::too_many_arguments)]
fn walk_at<'a>(
    pfd: Arc<OwnedFd>,
    name: CString,
    rel: &'a str,
    sink: &'a mut dyn CopySink,
    prog: &'a mut ProgressReporter,
    cancel: &'a CancellationToken,
    depth: usize,
    forbidden_ids: &'a [(u64, u64)],
    ctx: &'a mut TransferContext,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<u32, BrowserError>> + Send + 'a>> {
    Box::pin(async move {
        if cancel.is_cancelled() {
            return Err(BrowserError::new(ErrorKind::Other, "Cancelled"));
        }
        if depth > MAX_DEPTH {
            return Err(BrowserError::new(
                ErrorKind::Other,
                format!(
                    "{rel} has folders nested more than {MAX_DEPTH} deep, so it can't be copied"
                ),
            ));
        }
        let pfd_stat = Arc::clone(&pfd);
        let name_stat = name.clone();
        let rel_stat = rel.to_string();
        let st_res = run_blocking(move || {
            statat(pfd_stat.as_raw_fd(), &name_stat, false).map_err(|e| {
                let kind = io_err_kind(&e);
                if kind == ErrorKind::Notfound {
                    BrowserError::new(
                        ErrorKind::Notfound,
                        format!("{rel_stat} disappeared while it was being copied"),
                    )
                } else {
                    map_io(e, &rel_stat)
                }
            })
        })
        .await;
        let st = match st_res {
            Ok(st) => st,
            Err(err) if ctx.isolate_file_errors && is_isolatable_file_error(&err, cancel) => {
                ctx.record_isolated_failure(rel, "file", 0, 0, &err);
                return Ok(0);
            }
            Err(err) => return Err(err),
        };
        let fmt = st.st_mode & libc::S_IFMT;
        let mut skipped = 0u32;

        if fmt == libc::S_IFLNK {
            // Copied as a link, never followed. Finding #23: preserve raw
            // target bytes on byte-capable sinks; UTF-8 transports skip+count
            // non-UTF-8 targets rather than corrupting them to U+FFFD.
            let pfd_rl = Arc::clone(&pfd);
            let name_rl = name.clone();
            let rel_rl = rel.to_string();
            let target_res = run_blocking(move || {
                readlink_at(pfd_rl.as_raw_fd(), &name_rl)
                    .map_err(|e| map_io(e, &format!("{rel_rl} (readlink)")))
            })
            .await;
            let target = match target_res {
                Ok(t) => t,
                Err(err) if ctx.isolate_file_errors && is_isolatable_file_error(&err, cancel) => {
                    ctx.record_isolated_failure(rel, "symlink", 0, 0, &err);
                    return Ok(0);
                }
                Err(err) => return Err(err),
            };
            if !sink.symlink_bytes(rel, &target).await? {
                skipped += 1;
            }
        } else if fmt == libc::S_IFDIR {
            #[allow(clippy::unnecessary_cast)]
            let st_id = (st.st_dev as u64, st.st_ino as u64);
            if forbidden_ids.contains(&st_id) {
                return Err(BrowserError::new(
                    ErrorKind::Other,
                    "Can't copy a folder into itself",
                ));
            }
            let pfd_dir = Arc::clone(&pfd);
            let name_dir = name.clone();
            let rel_dir = rel.to_string();
            let forbidden_vec = forbidden_ids.to_vec();
            let dir_open_res = run_blocking(move || {
                let fd = open_dir_at(pfd_dir.as_raw_fd(), &name_dir)
                    .map_err(|e| map_io(e, &format!("{rel_dir} changed")))?
                    .ok_or_else(|| {
                        BrowserError::source_mutated(format!(
                            "{rel_dir} changed while it was being copied"
                        ))
                    })?;
                if let Ok(fst) = fstat_fd(fd.as_raw_fd()) {
                    #[allow(clippy::unnecessary_cast)]
                    let fd_id = (fst.st_dev as u64, fst.st_ino as u64);
                    if forbidden_vec.contains(&fd_id) {
                        return Err(BrowserError::new(
                            ErrorKind::Other,
                            "Can't copy a folder into itself",
                        ));
                    }
                }
                let entries = names_at(fd.as_raw_fd()).map_err(|e| map_io(e, "listing"))?;
                Ok((Arc::new(fd), entries))
            })
            .await;
            let (fd, entries) = match dir_open_res {
                Ok(pair) => pair,
                Err(err) if ctx.isolate_file_errors && is_isolatable_file_error(&err, cancel) => {
                    ctx.record_isolated_failure(rel, "dir", 0, st.st_mtime as i64, &err);
                    return Ok(0);
                }
                Err(err) => return Err(err),
            };
            sink.dir_begin(rel, stat_mode_u32(st.st_mode) & 0o7777, st.st_mtime as i64)
                .await?;
            for entry in entries {
                let text = match &entry.text {
                    Some(t) if guards::control_char_problem(t).is_none() => t.clone(),
                    // Unsafe or non-UTF-8 name: skipped and counted, exactly
                    // once, never corrupted or guessed (M0 rule).
                    _ => {
                        skipped += 1;
                        continue;
                    }
                };
                let child_rel = format!("{rel}/{text}");
                skipped += walk_at(
                    Arc::clone(&fd),
                    entry.raw,
                    &child_rel,
                    &mut *sink,
                    &mut *prog,
                    cancel,
                    depth + 1,
                    forbidden_ids,
                    ctx,
                )
                .await?;
            }
            sink.dir_end().await?;
        } else if fmt == libc::S_IFREG {
            let pfd_f = Arc::clone(&pfd);
            let name_f = name.clone();
            let rel_f = rel.to_string();
            let st_dev = st.st_dev;
            let st_ino = st.st_ino;
            let open_res = run_blocking(move || {
                let f = unsafe {
                    libc::openat(
                        pfd_f.as_raw_fd(),
                        name_f.as_ptr(),
                        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
                    )
                };
                if f < 0 {
                    let e = std::io::Error::last_os_error();
                    let kind = io_err_kind(&e);
                    if matches!(kind, ErrorKind::Denied | ErrorKind::Notfound) {
                        return Err(map_io(e, &format!("opening {rel_f}")));
                    }
                    return Err(BrowserError::source_mutated(format!(
                        "{rel_f} changed while it was being copied"
                    )));
                }
                // SAFETY: successful openat.
                let owned = unsafe { OwnedFd::from_raw_fd(f) };
                let fst = fstat_fd(owned.as_raw_fd())
                    .map_err(|e| map_io(e, &format!("{rel_f} (fstat)")))?;
                if fst.st_mode & libc::S_IFMT != libc::S_IFREG
                    || (fst.st_dev, fst.st_ino) != (st_dev, st_ino)
                {
                    return Err(BrowserError::source_mutated(format!(
                        "{rel_f} changed while it was being copied"
                    )));
                }
                Ok((Arc::new(owned), fst))
            })
            .await;
            let (fd, fst) = match open_res {
                Ok(pair) => pair,
                Err(err) if ctx.isolate_file_errors && is_isolatable_file_error(&err, cancel) => {
                    ctx.record_isolated_failure(
                        rel,
                        "file",
                        st.st_size.max(0) as u64,
                        st.st_mtime as i64,
                        &err,
                    );
                    return Ok(0);
                }
                Err(err) => return Err(err),
            };
            let orig_size = fst.st_size.max(0) as u64;
            let orig_mtime_pair = stat_mtime_pair(&fst);
            let meta = FileMeta {
                size: orig_size,
                mode: stat_mode_u32(fst.st_mode) & 0o7777,
                mtime: orig_mtime_pair.0,
            };

            // Determine whether we can resume from a verified checkpointed byte offset.
            let mut resume_offset = 0u64;
            let mut seeded_hasher = Sha256::new();
            if sink.supports_resume() {
                if let Some((ckpt_off, ckpt_prefix)) =
                    ctx.load_resume_checkpoint(rel, orig_size, meta.mtime)
                {
                    let fd_hash = Arc::clone(&fd);
                    let rel_h = rel.to_string();
                    let prefix_res = run_blocking(move || {
                        let maybe_hasher = hash_prefix_fd(fd_hash.as_raw_fd(), ckpt_off)
                            .map_err(|e| map_io(e, &format!("hashing prefix of {rel_h}")))?;
                        Ok(maybe_hasher)
                    })
                    .await?;
                    let source_matches = match prefix_res {
                        Some(h) => {
                            let src_prefix = sha256_hex_bytes(&h.clone().finalize());
                            if src_prefix.eq_ignore_ascii_case(&ckpt_prefix) {
                                seeded_hasher = h;
                                true
                            } else {
                                false
                            }
                        }
                        None => false,
                    };
                    if source_matches {
                        match sink
                            .file_resume_begin(rel, &meta, ckpt_off, &ckpt_prefix)
                            .await
                        {
                            Ok(()) => {
                                resume_offset = ckpt_off;
                                ctx.resumed_bytes = ctx.resumed_bytes.saturating_add(ckpt_off);
                                prog.add(ckpt_off, rel);
                            }
                            Err(err) => {
                                if is_resume_mismatch(&err) {
                                    ctx.clear_item_checkpoint(rel, orig_size, meta.mtime);
                                }
                                return Err(err);
                            }
                        }
                    } else {
                        // Source prefix changed despite matching (size, mtime); rewind to 0.
                        let fd_seek = Arc::clone(&fd);
                        run_blocking(move || {
                            let pos =
                                unsafe { libc::lseek(fd_seek.as_raw_fd(), 0, libc::SEEK_SET) };
                            if pos != 0 {
                                return Err(map_io(
                                    std::io::Error::last_os_error(),
                                    "rewinding source",
                                ));
                            }
                            Ok(())
                        })
                        .await?;
                        seeded_hasher = Sha256::new();
                        sink.file_begin(rel, &meta).await?;
                    }
                } else {
                    sink.file_begin(rel, &meta).await?;
                }
            } else {
                sink.file_begin(rel, &meta).await?;
            }

            let stream_res = stream_fd(
                Arc::clone(&fd),
                orig_size,
                resume_offset,
                meta.mtime,
                seeded_hasher,
                rel,
                sink,
                prog,
                cancel,
                ctx,
            )
            .await;
            let full_sha256 = match stream_res {
                Ok(sha) => sha,
                Err(e) => {
                    drop(fd);
                    return Err(e);
                }
            };

            // Post-read (size, mtime) torn-read detection BEFORE closing fd or finalizing sink!
            let fd_post = Arc::clone(&fd);
            let rel_post = rel.to_string();
            let post_st = run_blocking(move || {
                fstat_fd(fd_post.as_raw_fd())
                    .map_err(|e| map_io(e, &format!("{rel_post} (post-read fstat)")))
            })
            .await?;
            drop(fd);
            let post_size = post_st.st_size.max(0) as u64;
            let post_mtime_pair = stat_mtime_pair(&post_st);
            if post_size != orig_size || post_mtime_pair != orig_mtime_pair {
                return Err(BrowserError::source_mutated(format!(
                    "Source file modified during transfer: {rel}"
                )));
            }

            sink.file_end_verified(meta.mode, meta.mtime, Some(&full_sha256))
                .await?;
            ctx.checkpoint_staged(rel, orig_size, meta.mtime, &full_sha256);
        } else {
            // Sockets, devices, pipes: skipped and counted (the plugin's S).
            skipped += 1;
        }
        Ok(skipped)
    })
}

/// Read remaining `size - start_offset` bytes on `spawn_blocking`, computing
/// streaming SHA-256, checkpointing every 4 MiB, and feeding `sink`. A short
/// read means the file shrank mid-copy: fail, never deliver partial content.
#[allow(clippy::too_many_arguments)]
async fn stream_fd(
    fd: Arc<OwnedFd>,
    size: u64,
    start_offset: u64,
    mtime: i64,
    mut hasher: Sha256,
    rel: &str,
    sink: &mut dyn CopySink,
    prog: &mut ProgressReporter,
    cancel: &CancellationToken,
    ctx: &TransferContext,
) -> Result<String, BrowserError> {
    let mut buf = vec![0u8; CHUNK];
    let mut done = start_offset;
    let mut last_ckpt = start_offset;
    while done < size {
        if cancel.is_cancelled() {
            if super::is_pause_preserving_stage() && done > last_ckpt {
                let prefix_hex = sha256_hex_bytes(&hasher.clone().finalize());
                ctx.checkpoint_progress(rel, size, mtime, done, &prefix_hex);
            }
            return Err(BrowserError::new(ErrorKind::Other, "Cancelled"));
        }
        let want = std::cmp::min(size - done, CHUNK as u64) as usize;
        let fd_r = Arc::clone(&fd);
        let rel_r = rel.to_string();
        let (returned_buf, read_res) = tokio::task::spawn_blocking(move || {
            let res = read_chunk_fd(fd_r.as_raw_fd(), &mut buf[..want])
                .map_err(|e| map_io(e, &format!("reading {rel_r}")));
            (buf, res)
        })
        .await
        .map_err(|e| BrowserError::other(format!("local read worker failed: {e}")))?;
        buf = returned_buf;
        let n = read_res?;
        if n == 0 {
            return Err(BrowserError::source_mutated(format!(
                "{rel} got shorter while it was being copied"
            )));
        }
        if let Err(e) = sink.file_chunk(&buf[..n]).await {
            if e.is_transient() && done > last_ckpt {
                let prefix_hex = sha256_hex_bytes(&hasher.clone().finalize());
                ctx.checkpoint_progress(rel, size, mtime, done, &prefix_hex);
            }
            return Err(e);
        }
        hasher.update(&buf[..n]);
        prog.add(n as u64, rel);
        done += n as u64;
        if done.saturating_sub(last_ckpt) >= CHECKPOINT_INTERVAL_BYTES && done < size {
            let prefix_hex = sha256_hex_bytes(&hasher.clone().finalize());
            ctx.checkpoint_progress(rel, size, mtime, done, &prefix_hex);
            last_ckpt = done;
        }
    }
    Ok(sha256_hex_bytes(&hasher.finalize()))
}

// ---------------------------------------------------------------------------
// Rename seam (injectable for non-atomic-FS / EXDEV injection tests)
// ---------------------------------------------------------------------------

/// The atomic-rename primitives behind an injectable seam so the fail-closed
/// behavior on non-atomic filesystems and cross-device errors is testable
/// without such a filesystem (repo pattern: pure cores + seams).
pub trait RenameNoReplace: Send + Sync {
    /// Atomic no-replace rename relative to two dir fds. Err(errno).
    fn rename_noreplace(
        &self,
        sfd: RawFd,
        sname: &CStr,
        dfd: RawFd,
        dname: &CStr,
    ) -> Result<(), i32>;
    /// Atomic REPLACING rename (consented Replace of a file/link only).
    fn rename_replace(&self, sfd: RawFd, sname: &CStr, dfd: RawFd, dname: &CStr)
        -> Result<(), i32>;
}

pub struct RealRename;

#[cfg(target_os = "linux")]
impl RenameNoReplace for RealRename {
    fn rename_noreplace(
        &self,
        sfd: RawFd,
        sname: &CStr,
        dfd: RawFd,
        dname: &CStr,
    ) -> Result<(), i32> {
        renameat2(sfd, sname, dfd, dname, 1 /* RENAME_NOREPLACE */)
    }
    fn rename_replace(
        &self,
        sfd: RawFd,
        sname: &CStr,
        dfd: RawFd,
        dname: &CStr,
    ) -> Result<(), i32> {
        renameat2(sfd, sname, dfd, dname, 0)
    }
}

#[cfg(target_os = "linux")]
fn renameat2(sfd: RawFd, sname: &CStr, dfd: RawFd, dname: &CStr, flags: u32) -> Result<(), i32> {
    let r = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            sfd as libc::c_int,
            sname.as_ptr(),
            dfd as libc::c_int,
            dname.as_ptr(),
            flags as libc::c_uint,
        )
    };
    if r == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO))
    }
}

#[cfg(target_os = "macos")]
impl RenameNoReplace for RealRename {
    fn rename_noreplace(
        &self,
        sfd: RawFd,
        sname: &CStr,
        dfd: RawFd,
        dname: &CStr,
    ) -> Result<(), i32> {
        // renameatx_np(…, RENAME_EXCL=4): fail with EEXIST instead of
        // replacing (the macOS equivalent of RENAME_NOREPLACE).
        renameatx(sfd, sname, dfd, dname, libc::RENAME_EXCL)
    }
    fn rename_replace(
        &self,
        sfd: RawFd,
        sname: &CStr,
        dfd: RawFd,
        dname: &CStr,
    ) -> Result<(), i32> {
        renameatx(sfd, sname, dfd, dname, 0)
    }
}

#[cfg(target_os = "macos")]
fn renameatx(sfd: RawFd, sname: &CStr, dfd: RawFd, dname: &CStr, flags: u32) -> Result<(), i32> {
    let r = unsafe {
        libc::renameatx_np(
            sfd as libc::c_int,
            sname.as_ptr(),
            dfd as libc::c_int,
            dname.as_ptr(),
            flags,
        )
    };
    if r == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO))
    }
}

#[cfg(all(unix, not(target_os = "linux"), not(target_os = "macos")))]
impl RenameNoReplace for RealRename {
    fn rename_noreplace(
        &self,
        _sfd: RawFd,
        _sname: &CStr,
        _dfd: RawFd,
        _dname: &CStr,
    ) -> Result<(), i32> {
        // No known atomic no-replace primitive: fail CLOSED (ENOSYS →
        // NonAtomic → item not moved), never fall back to a racy rename.
        Err(libc::ENOSYS)
    }
    fn rename_replace(
        &self,
        _sfd: RawFd,
        _sname: &CStr,
        _dfd: RawFd,
        _dname: &CStr,
    ) -> Result<(), i32> {
        Err(libc::ENOSYS)
    }
}

// ---------------------------------------------------------------------------
// LocalSink
// ---------------------------------------------------------------------------

struct StackEntry {
    rel: String,
    /// None for the root entry (its fd is `sfd`, owned separately and held
    /// until removal — the plugin's stack root does the same).
    fd: Option<Arc<OwnedFd>>,
    mode: u32,
    mtime: i64,
}

fn write_txid_marker(
    sfd: RawFd,
    txid: &str,
    sync_close: &dyn FileSyncClose,
) -> Result<(), BrowserError> {
    validate_txid(txid)?;
    let marker = cstr(TXID_MARKER_NAME)?;
    let fd = unsafe {
        libc::openat(
            sfd,
            marker.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600,
        )
    };
    if fd < 0 {
        return Err(map_io(
            std::io::Error::last_os_error(),
            "Can't write stage txid marker",
        ));
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let data = format!("{txid}\n");
    if let Err(e) = write_all_fd(owned.as_raw_fd(), data.as_bytes()) {
        return Err(map_io(e, "Can't write stage txid marker"));
    }
    let raw = owned.into_raw_fd();
    let sync_res = sync_close.fsync(raw);
    let close_res = sync_close.close(raw);
    sync_res.map_err(|e| map_io(e, "Can't fsync stage txid marker"))?;
    close_res.map_err(|e| map_io(e, "Can't close stage txid marker"))?;
    Ok(())
}

fn verify_resumable_stage(sfd: RawFd, txid: &str) -> Result<(), BrowserError> {
    validate_txid(txid)?;
    let fst = fstat_fd(sfd).map_err(|e| map_io(e, "resumable stage (fstat)"))?;
    let euid = unsafe { libc::geteuid() };
    // Allow inherited S_ISGID (02000) while rejecting S_ISUID/S_ISVTX/group/other bits.
    if (fst.st_mode & libc::S_IFMT) != libc::S_IFDIR
        || fst.st_uid != euid
        || (fst.st_mode & 0o5777) != 0o700
    {
        return Err(BrowserError::new(
            ErrorKind::Other,
            "Existing stage failed resumable owner/mode verification",
        ));
    }
    let marker = cstr(TXID_MARKER_NAME)?;
    let fd = unsafe {
        libc::openat(
            sfd,
            marker.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(BrowserError::new(
            ErrorKind::Other,
            "Existing stage is missing a valid .tailfiles-txid marker",
        ));
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let ts = fstat_fd(owned.as_raw_fd()).map_err(|e| map_io(e, "stage txid marker (fstat)"))?;
    if (ts.st_mode & libc::S_IFMT) != libc::S_IFREG || ts.st_uid != euid || ts.st_size > 256 {
        return Err(BrowserError::new(
            ErrorKind::Other,
            "Existing stage .tailfiles-txid marker failed identity verification",
        ));
    }
    let mut buf = vec![0u8; 256];
    let n = read_chunk_fd(owned.as_raw_fd(), &mut buf)
        .map_err(|e| map_io(e, "reading stage txid marker"))?;
    let text = std::str::from_utf8(&buf[..n])
        .map_err(|_| BrowserError::other("Existing stage .tailfiles-txid marker is not UTF-8"))?
        .trim_end_matches(['\r', '\n']);
    if text != txid {
        return Err(BrowserError::new(
            ErrorKind::Other,
            "Existing stage .tailfiles-txid marker does not match this transfer",
        ));
    }
    Ok(())
}

/// Handle-bound local destination (plugin LocalSink). The staging folder is
/// held by fd from creation until removal and never looked up by name again
/// while in use; the name is unlinked at the end only while it still IS the
/// held folder (dev/ino match).
pub struct LocalSink {
    dfd: Arc<OwnedFd>,
    stage_name: CString,
    sfd: Arc<OwnedFd>,
    stack: Vec<StackEntry>,
    current: Option<OwnedFd>,
    /// Parent dir-fd, basename, and rel path of the open staged file (used to
    /// unlink a corrupted staged file if end-to-end SHA-256 verification fails).
    current_rel: Option<(Arc<OwnedFd>, CString, String)>,
    /// Streaming SHA-256 digest computed while writing to the staged fd.
    current_hasher: Option<Sha256>,
    /// Finalized SHA-256 hex digest of the most recently finalized file.
    last_file_sha256: Option<String>,
    renamer: Arc<dyn RenameNoReplace>,
    sync_close: Arc<dyn FileSyncClose>,
    resumable: bool,
    reopened: bool,
    mutated: bool,
    removed: bool,
}

impl std::fmt::Debug for LocalSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalSink").finish_non_exhaustive()
    }
}

impl LocalSink {
    pub fn open(dst_dir: &str, tag: &str) -> Result<Self, BrowserError> {
        Self::open_with(dst_dir, tag, Box::new(RealRename))
    }

    /// Async wrapper running `LocalSink::open` on `tokio::task::spawn_blocking`.
    pub async fn open_async(dst_dir: &str, tag: &str) -> Result<Self, BrowserError> {
        let dst = dst_dir.to_string();
        let tag = tag.to_string();
        run_blocking(move || Self::open(&dst, &tag)).await
    }

    /// Open a resumable local staging directory bound to `txid`:
    /// - If the stage does not exist yet: creates it exclusively (`0700`),
    ///   verifies identity, and writes `.tailfiles-txid` (`O_NOFOLLOW`, `0600`).
    /// - If the stage already exists (`EEXIST`): opens via `O_NOFOLLOW` +
    ///   `(dev, ino)` check, verifies `st_uid == euid`, `(mode & 05777) == 0700`,
    ///   and verifies `.tailfiles-txid` matches `txid` before reusing it!
    pub fn open_resumable(dst_dir: &str, tag: &str, txid: &str) -> Result<Self, BrowserError> {
        Self::open_resumable_with(
            dst_dir,
            tag,
            txid,
            Arc::new(RealRename),
            Arc::new(RealSyncClose),
        )
    }

    /// Async wrapper running `LocalSink::open_resumable` on `spawn_blocking`.
    pub async fn open_resumable_async(
        dst_dir: &str,
        tag: &str,
        txid: &str,
    ) -> Result<Self, BrowserError> {
        let dst = dst_dir.to_string();
        let tag = tag.to_string();
        let txid = txid.to_string();
        run_blocking(move || Self::open_resumable(&dst, &tag, &txid)).await
    }

    fn open_resumable_with(
        dst_dir: &str,
        tag: &str,
        txid: &str,
        renamer: Arc<dyn RenameNoReplace>,
        sync_close: Arc<dyn FileSyncClose>,
    ) -> Result<Self, BrowserError> {
        validate_txid(txid)?;
        let dfd = open_top(dst_dir)?;
        let stage_name = cstr(&stage_dir_name(tag))?;
        let r = unsafe { libc::mkdirat(dfd.as_raw_fd(), stage_name.as_ptr(), 0o700) };
        if r == 0 {
            let sfd = match open_dir_at(dfd.as_raw_fd(), &stage_name) {
                Ok(Some(fd)) => fd,
                Ok(None) => {
                    return Err(BrowserError::new(
                        ErrorKind::Other,
                        "The copy's new folder changed before anything was written",
                    ));
                }
                Err(e) => return Err(map_io(e, "staging folder")),
            };
            let fst = fstat_fd(sfd.as_raw_fd()).map_err(|e| map_io(e, "staging folder (fstat)"))?;
            let empty = names_at(sfd.as_raw_fd())
                .map_err(|e| map_io(e, "staging folder"))?
                .is_empty();
            let euid = unsafe { libc::geteuid() };
            if fst.st_uid != euid || (fst.st_mode & 0o5777) != 0o700 || !empty {
                return Err(BrowserError::new(
                    ErrorKind::Other,
                    "The copy's new folder was swapped for another one, so nothing was copied",
                ));
            }
            if let Err(e) = write_txid_marker(sfd.as_raw_fd(), txid, sync_close.as_ref()) {
                let _ = Self::remove_at(sfd.as_raw_fd(), 0);
                let _ = unsafe {
                    libc::unlinkat(dfd.as_raw_fd(), stage_name.as_ptr(), libc::AT_REMOVEDIR)
                };
                return Err(e);
            }
            Ok(Self {
                dfd: Arc::new(dfd),
                stage_name,
                sfd: Arc::new(sfd),
                stack: vec![StackEntry {
                    rel: String::new(),
                    fd: None,
                    mode: 0,
                    mtime: 0,
                }],
                current: None,
                current_rel: None,
                current_hasher: None,
                last_file_sha256: None,
                renamer,
                sync_close,
                resumable: true,
                reopened: false,
                mutated: false,
                removed: false,
            })
        } else {
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() != Some(libc::EEXIST) {
                let kind = if e.raw_os_error() == Some(libc::EACCES) {
                    ErrorKind::Denied
                } else {
                    io_err_kind(&e)
                };
                return Err(BrowserError::new(kind, format!("Can't write there ({e})")));
            }
            // Reopen existing stage only after strict O_NOFOLLOW + (dev, ino) +
            // owner UID + 0700/02700 + .tailfiles-txid verification.
            let sfd = match open_dir_at(dfd.as_raw_fd(), &stage_name) {
                Ok(Some(fd)) => fd,
                Ok(None) => {
                    return Err(BrowserError::new(
                        ErrorKind::Other,
                        "Existing stage is not a valid directory (symlink or swapped)",
                    ));
                }
                Err(err) => return Err(map_io(err, "reopening resumable stage")),
            };
            verify_resumable_stage(sfd.as_raw_fd(), txid)?;
            Ok(Self {
                dfd: Arc::new(dfd),
                stage_name,
                sfd: Arc::new(sfd),
                stack: vec![StackEntry {
                    rel: String::new(),
                    fd: None,
                    mode: 0,
                    mtime: 0,
                }],
                current: None,
                current_rel: None,
                current_hasher: None,
                last_file_sha256: None,
                renamer,
                sync_close,
                resumable: true,
                reopened: true,
                mutated: false,
                removed: false,
            })
        }
    }

    /// `(st_dev, st_ino)` of the held staging directory handle, used by
    /// `walk_at` to abort mid-tree self-copies (Audit Bug #13).
    pub fn stage_id(&self) -> Option<(u64, u64)> {
        fstat_fd(self.sfd.as_raw_fd()).ok().map(|st| {
            #[allow(clippy::unnecessary_cast)]
            (st.st_dev as u64, st.st_ino as u64)
        })
    }

    /// Test seam: inject the rename behavior (non-atomic FS, EXDEV, ...).
    pub fn open_with(
        dst_dir: &str,
        tag: &str,
        renamer: Box<dyn RenameNoReplace>,
    ) -> Result<Self, BrowserError> {
        Self::open_with_post_mkdir_hook(dst_dir, tag, renamer, None)
    }

    /// Test seam: inject `fsync` + `close` durability behavior (`EIO`/`ENOSPC`).
    #[cfg(test)]
    pub fn open_with_sync_close(
        dst_dir: &str,
        tag: &str,
        sync_close: Arc<dyn FileSyncClose>,
    ) -> Result<Self, BrowserError> {
        let mut sink = Self::open_with(dst_dir, tag, Box::new(RealRename))?;
        sink.sync_close = sync_close;
        Ok(sink)
    }

    /// Audit Bug #19: install a provisional RAII cleanup guard immediately
    /// after `mkdirat` (non-recursive `unlinkat(..., AT_REMOVEDIR)` before
    /// handle verification, identity-safe handle cleanup once opened),
    /// disclosing the retained stage path + `destination_changed(true)` if
    /// cleanup itself fails.
    fn open_with_post_mkdir_hook(
        dst_dir: &str,
        tag: &str,
        renamer: Box<dyn RenameNoReplace>,
        post_mkdir_hook: Option<Box<dyn FnOnce() -> Result<(), BrowserError>>>,
    ) -> Result<Self, BrowserError> {
        struct ProvisionalStageGuard<'a> {
            dfd: RawFd,
            dst_dir: &'a str,
            stage_name: &'a std::ffi::CStr,
            sfd: Option<OwnedFd>,
            armed: bool,
        }
        impl<'a> ProvisionalStageGuard<'a> {
            fn cleanup_inner(&mut self) -> Result<(), String> {
                if !self.armed {
                    return Ok(());
                }
                self.armed = false;
                if let Some(sfd) = self.sfd.take() {
                    // Identity-verified handle cleanup.
                    let st_orig = fstat_fd(sfd.as_raw_fd()).map_err(|e| e.to_string())?;
                    LocalSink::remove_at(sfd.as_raw_fd(), 0).map_err(|e| e.to_string())?;
                    drop(sfd);
                    let st_cur = match statat(self.dfd, self.stage_name, false) {
                        Ok(st) => st,
                        Err(e) if e.raw_os_error() == Some(libc::ENOENT) => return Ok(()),
                        Err(e) => return Err(e.to_string()),
                    };
                    if st_cur.st_dev != st_orig.st_dev || st_cur.st_ino != st_orig.st_ino {
                        return Err("staging directory identity changed before removal".into());
                    }
                    let rc = unsafe {
                        libc::unlinkat(self.dfd, self.stage_name.as_ptr(), libc::AT_REMOVEDIR)
                    };
                    if rc != 0 {
                        let e = std::io::Error::last_os_error();
                        if e.raw_os_error() != Some(libc::ENOENT) {
                            return Err(e.to_string());
                        }
                    }
                    return Ok(());
                }
                // Pre-verification: non-recursive empty-directory removal only
                // (never recursively deletes an unverified/swapped directory),
                // and only if owned by euid + mode 0700.
                let st = match statat(self.dfd, self.stage_name, false) {
                    Ok(st) => st,
                    Err(e) if e.raw_os_error() == Some(libc::ENOENT) => return Ok(()),
                    Err(e) => return Err(e.to_string()),
                };
                let euid = unsafe { libc::geteuid() };
                let is_dir = (st.st_mode & libc::S_IFMT) == libc::S_IFDIR;
                if !is_dir || st.st_uid != euid || (st.st_mode & 0o777) != 0o700 {
                    return Err("staging directory changed before cleanup; removal refused".into());
                }
                let rc = unsafe {
                    libc::unlinkat(self.dfd, self.stage_name.as_ptr(), libc::AT_REMOVEDIR)
                };
                if rc != 0 {
                    let e = std::io::Error::last_os_error();
                    if e.raw_os_error() != Some(libc::ENOENT) {
                        return Err(e.to_string());
                    }
                }
                Ok(())
            }

            fn fail_with(mut self, mut cause: BrowserError) -> BrowserError {
                if let Err(cleanup_err) = self.cleanup_inner() {
                    let retained = format!(
                        "{}/{}",
                        self.dst_dir.trim_end_matches('/'),
                        self.stage_name.to_string_lossy()
                    );
                    cause.message = format!(
                        "{} (staging cleanup failed; retained stage '{}': {})",
                        cause.message, retained, cleanup_err
                    );
                    cause = cause.with_destination_changed(true);
                }
                cause
            }

            fn disarm(mut self) -> Option<OwnedFd> {
                self.armed = false;
                self.sfd.take()
            }
        }
        impl Drop for ProvisionalStageGuard<'_> {
            fn drop(&mut self) {
                let _ = self.cleanup_inner();
            }
        }

        let dfd = open_top(dst_dir)?;
        let stage_name = cstr(&stage_dir_name(tag))?;
        // Exclusive by mkdir semantics. EEXIST on a 64-bit random tag means
        // either a planted lookalike or an astronomical collision — either
        // way: refuse, never write into an existing folder.
        let r = unsafe { libc::mkdirat(dfd.as_raw_fd(), stage_name.as_ptr(), 0o700) };
        if r != 0 {
            let e = std::io::Error::last_os_error();
            let kind = if e.raw_os_error() == Some(libc::EACCES) {
                ErrorKind::Denied
            } else {
                io_err_kind(&e)
            };
            return Err(BrowserError::new(kind, format!("Can't write there ({e})")));
        }
        let mut guard = ProvisionalStageGuard {
            dfd: dfd.as_raw_fd(),
            dst_dir,
            stage_name: &stage_name,
            sfd: None,
            armed: true,
        };
        if let Some(hook) = post_mkdir_hook {
            if let Err(err) = hook() {
                return Err(guard.fail_with(err));
            }
        }
        let sfd = match open_dir_at(dfd.as_raw_fd(), &stage_name) {
            Ok(Some(fd)) => fd,
            Ok(None) => {
                return Err(guard.fail_with(BrowserError::new(
                    ErrorKind::Other,
                    "The copy's new folder changed before anything was written",
                )));
            }
            Err(e) => return Err(guard.fail_with(map_io(e, "staging folder"))),
        };
        // Identity check at creation: owned by this euid, mode 0700, empty
        // (invariant §4.3 — a swapped or pre-planted stage is refused).
        let fst = match fstat_fd(sfd.as_raw_fd()) {
            Ok(st) => st,
            Err(e) => return Err(guard.fail_with(map_io(e, "staging folder (fstat)"))),
        };
        let empty = match names_at(sfd.as_raw_fd()) {
            Ok(names) => names.is_empty(),
            Err(e) => return Err(guard.fail_with(map_io(e, "staging folder"))),
        };
        let euid = unsafe { libc::geteuid() };
        if fst.st_uid != euid || (fst.st_mode & 0o777) != 0o700 || !empty {
            return Err(guard.fail_with(BrowserError::new(
                ErrorKind::Other,
                "The copy's new folder was swapped for another one, so nothing was copied",
            )));
        }
        // Upgrade guard to handle-verified before disarming and constructing Self.
        guard.sfd = Some(sfd);
        let sfd = guard.disarm().expect("sfd armed");
        Ok(Self {
            dfd: Arc::new(dfd),
            stage_name,
            sfd: Arc::new(sfd),
            stack: vec![StackEntry {
                rel: String::new(),
                fd: None,
                mode: 0,
                mtime: 0,
            }],
            current: None,
            current_rel: None,
            current_hasher: None,
            last_file_sha256: None,
            renamer: Arc::from(renamer),
            sync_close: Arc::new(RealSyncClose),
            resumable: false,
            reopened: false,
            mutated: false,
            removed: false,
        })
    }

    #[allow(dead_code)] // staging diagnostics
    pub fn stage_path_str(&self) -> String {
        self.stage_name.to_string_lossy().into_owned()
    }

    fn top_fd_arc(&self) -> Arc<OwnedFd> {
        match self.stack.last().and_then(|e| e.fd.as_ref()) {
            Some(fd) => Arc::clone(fd),
            None => Arc::clone(&self.sfd),
        }
    }

    /// Pop to the parent folder of `rel` (plugin LocalSink.parent). Out of
    /// order streams are a hard error, never an implicit mkdir -p.
    fn align(&mut self, rel: &str) -> Result<(Arc<OwnedFd>, CString), BrowserError> {
        let (parent, name) = match rel.rsplit_once('/') {
            Some((p, n)) => (p, n),
            None => ("", rel),
        };
        if name.is_empty()
            || name == "."
            || name == ".."
            || (parent.is_empty() && name == TXID_MARKER_NAME)
        {
            return Err(BrowserError::new(
                ErrorKind::Other,
                format!("Unexpected item in the copy: {rel}"),
            ));
        }
        while self.stack.len() > 1 && self.stack.last().map(|e| e.rel.as_str()) != Some(parent) {
            self.pop()?;
        }
        if self.stack.last().map(|e| e.rel.as_str()) != Some(parent) {
            return Err(BrowserError::new(
                ErrorKind::Other,
                format!("Unexpected item in the copy: {rel}"),
            ));
        }
        Ok((self.top_fd_arc(), cstr(name)?))
    }

    fn pop(&mut self) -> Result<(), BrowserError> {
        if self.stack.len() <= 1 {
            return Ok(());
        }
        let entry = self.stack.pop().expect("len > 1");
        if let Some(fd) = entry.fd {
            // Final mode/date applied through the held fd, then closed —
            // plugin pop(): fchmod((mode & 0o777) | 0o700), utime, close.
            unsafe {
                libc::fchmod(
                    fd.as_raw_fd(),
                    ((entry.mode & 0o777) | 0o700) as libc::mode_t,
                );
            }
            set_times(fd.as_raw_fd(), entry.mtime);
        }
        Ok(())
    }

    /// place_local port: move everything staged into the destination folder.
    #[allow(clippy::too_many_arguments)]
    fn place_in_blocking(
        renamer: &dyn RenameNoReplace,
        sfd: RawFd,
        dfd: RawFd,
        rel: &str,
        replace: bool,
        replace_allow: Option<&[String]>,
        cancel: &CancellationToken,
        mutated: &mut bool,
        conflicts: &mut Vec<String>,
        errors: &mut Vec<(String, String)>,
        depth: usize,
    ) -> Result<(), BrowserError> {
        for entry in names_at(sfd).map_err(|e| map_io(e, "staged folder"))? {
            if cancel.is_cancelled() {
                return Err(BrowserError::new(ErrorKind::Other, "Cancelled")
                    .with_destination_changed(*mutated));
            }
            let name = match &entry.text {
                Some(t) => t.clone(),
                None => continue, // cannot happen (we created these names)
            };
            // Never place our internal resumable stage marker into dst_dir.
            if depth == 0 && name == TXID_MARKER_NAME {
                continue;
            }
            let item_replace = if depth == 0 {
                replace && replace_allow.is_none_or(|allow| allow.iter().any(|a| a == &name))
            } else {
                replace
            };
            let r = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            let mine = match statat(sfd, &entry.raw, false) {
                Ok(st) => st.st_mode,
                Err(_) => continue,
            };
            let outcome = match renamer.rename_noreplace(sfd, &entry.raw, dfd, &entry.raw) {
                Ok(()) => {
                    *mutated = true;
                    RenameOutcome::Placed
                }
                Err(errno) => rename_errno_outcome(errno),
            };
            let theirs = statat(dfd, &entry.raw, false).ok().map(|st| {
                if st.st_mode & libc::S_IFMT == libc::S_IFDIR {
                    ItemKind::Dir
                } else {
                    ItemKind::FileOrLink
                }
            });
            let mine_kind = if mine & libc::S_IFMT == libc::S_IFDIR {
                ItemKind::Dir
            } else {
                ItemKind::FileOrLink
            };
            match place_action(outcome, item_replace, mine_kind, theirs, depth < MAX_DEPTH) {
                PlaceAction::Placed => {}
                PlaceAction::Conflict => conflicts.push(r),
                PlaceAction::FailNonAtomic => {
                    errors.push((r, "that disk can't rename atomically".to_string()))
                }
                PlaceAction::FailOther => errors.push((r, "rename failed".to_string())),
                PlaceAction::MergeDirs => {
                    if cancel.is_cancelled() {
                        return Err(BrowserError::new(ErrorKind::Other, "Cancelled")
                            .with_destination_changed(*mutated));
                    }
                    let cs =
                        open_dir_at(sfd, &entry.raw).map_err(|e| map_io(e, "staged folder"))?;
                    let cd = open_dir_at(dfd, &entry.raw)
                        .map_err(|e| map_io(e, "destination folder"))?;
                    match (cs, cd) {
                        (Some(cs), Some(cd)) => {
                            Self::place_in_blocking(
                                renamer,
                                cs.as_raw_fd(),
                                cd.as_raw_fd(),
                                &r,
                                true,
                                None,
                                cancel,
                                mutated,
                                conflicts,
                                errors,
                                depth + 1,
                            )?;
                        }
                        _ => conflicts.push(r),
                    }
                }
                PlaceAction::ReplaceAtomic => {
                    if cancel.is_cancelled() {
                        return Err(BrowserError::new(ErrorKind::Other, "Cancelled")
                            .with_destination_changed(*mutated));
                    }
                    // One atomic rename replaces the file or the link itself
                    // (never follows it).
                    match renamer.rename_replace(sfd, &entry.raw, dfd, &entry.raw) {
                        Ok(()) => *mutated = true,
                        Err(_) => conflicts.push(r),
                    }
                }
            }
        }
        Ok(())
    }

    /// remove_at port: empty the stage through held fds only (depth-bounded),
    /// never by re-walking names from the parent.
    /// Finding #24: propagates traversal/unlink/rmdir failures instead of
    /// silently swallowing them.
    fn remove_at(fd: RawFd, depth: usize) -> std::io::Result<()> {
        if depth > MAX_DEPTH {
            return Err(std::io::Error::other("staging cleanup exceeded max depth"));
        }
        let entries = names_at(fd)?;
        let mut first_err: Option<std::io::Error> = None;
        for entry in entries {
            let st = match statat(fd, &entry.raw, false) {
                Ok(st) => st,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                    continue;
                }
            };
            if st.st_mode & libc::S_IFMT == libc::S_IFDIR {
                match open_dir_at(fd, &entry.raw) {
                    Ok(Some(child)) => {
                        if let Err(e) = Self::remove_at(child.as_raw_fd(), depth + 1) {
                            if first_err.is_none() {
                                first_err = Some(e);
                            }
                        }
                        if unsafe { libc::unlinkat(fd, entry.raw.as_ptr(), libc::AT_REMOVEDIR) }
                            != 0
                        {
                            let e = std::io::Error::last_os_error();
                            if e.kind() != std::io::ErrorKind::NotFound && first_err.is_none() {
                                first_err = Some(e);
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => {
                        if first_err.is_none() {
                            first_err = Some(e);
                        }
                    }
                }
            } else if unsafe { libc::unlinkat(fd, entry.raw.as_ptr(), 0) } != 0 {
                let e = std::io::Error::last_os_error();
                if e.kind() != std::io::ErrorKind::NotFound && first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    fn remove_stage_handles(dfd: RawFd, sfd: RawFd, stage_name: &CStr) -> Result<(), BrowserError> {
        let stage_label = stage_name.to_string_lossy().into_owned();
        let inner_err = Self::remove_at(sfd, 0).err();
        let mine = fstat_fd(sfd).ok();
        let named = statat(dfd, stage_name, false);
        let mut root_err: Option<std::io::Error> = None;
        match (mine, named) {
            (Some(mine), Ok(named)) => {
                if (mine.st_dev, mine.st_ino) == (named.st_dev, named.st_ino)
                    && unsafe { libc::unlinkat(dfd, stage_name.as_ptr(), libc::AT_REMOVEDIR) } != 0
                {
                    let e = std::io::Error::last_os_error();
                    if e.kind() != std::io::ErrorKind::NotFound {
                        root_err = Some(e);
                    }
                }
                // else: the name is no longer our folder — leave it alone.
            }
            (_, Err(e)) if e.kind() == std::io::ErrorKind::NotFound => {}
            (_, Err(e)) => {
                root_err = Some(e);
            }
            (None, Ok(_)) => {}
        }
        if let Some(e) = root_err.or(inner_err) {
            return Err(map_io(
                e,
                &format!("staging cleanup failed; retained '{stage_label}'"),
            ));
        }
        Ok(())
    }

    /// LocalSink.remove port: empty through the held handle, then unlink the
    /// NAME only while lstat(name) still matches the held fd's dev/ino. A
    /// planted lookalike (attacker removed our stage and symlinked the name)
    /// is NEVER touched.
    /// Finding #24: propagates cleanup failures and marks `self.removed = true`
    /// only after the stage directory is confirmed removed (or replaced).
    fn do_remove(&mut self) -> Result<(), BrowserError> {
        if self.removed {
            return Ok(());
        }
        // Drop any open file/dir stack entries first.
        self.current = None;
        self.current_rel = None;
        self.current_hasher = None;
        while self.stack.len() > 1 {
            let _ = self.pop();
        }
        Self::remove_stage_handles(self.dfd.as_raw_fd(), self.sfd.as_raw_fd(), &self.stage_name)?;
        self.removed = true;
        Ok(())
    }
}

impl Drop for LocalSink {
    fn drop(&mut self) {
        // Last-resort cleanup on panic/unwind paths; run_copy always calls
        // remove() explicitly on every normal exit path (or sets `self.removed`
        // via `disconnect_preserve_stage` when preserving a resumable stage).
        if !self.removed {
            let _ = self.do_remove();
        }
    }
}

#[async_trait]
impl CopySink for LocalSink {
    async fn dir_begin(&mut self, rel: &str, mode: u32, mtime: i64) -> Result<(), BrowserError> {
        if self.stack.len() > MAX_DEPTH {
            return Err(BrowserError::new(
                ErrorKind::Other,
                format!(
                    "{} has folders nested more than {MAX_DEPTH} deep, so it can't be copied",
                    rel.split('/').next().unwrap_or(rel)
                ),
            ));
        }
        let (pfd, name) = self.align(rel)?;
        let resumable = self.resumable;
        let rel_owned = rel.to_string();
        let fd = run_blocking(move || {
            if unsafe { libc::mkdirat(pfd.as_raw_fd(), name.as_ptr(), 0o700) } != 0 {
                let e = std::io::Error::last_os_error();
                if !(resumable && e.raw_os_error() == Some(libc::EEXIST)) {
                    return Err(map_io(e, &format!("Couldn't write {rel_owned}")));
                }
            }
            let fd = open_dir_at(pfd.as_raw_fd(), &name)
                .map_err(|e| map_io(e, &rel_owned))?
                .ok_or_else(|| {
                    BrowserError::new(
                        ErrorKind::Other,
                        format!("{rel_owned} changed while it was being written"),
                    )
                })?;
            if resumable {
                let fst = fstat_fd(fd.as_raw_fd()).map_err(|e| map_io(e, &rel_owned))?;
                let euid = unsafe { libc::geteuid() };
                if fst.st_uid != euid {
                    return Err(BrowserError::new(
                        ErrorKind::Other,
                        format!("{rel_owned} changed while it was being written"),
                    ));
                }
            }
            Ok(Arc::new(fd))
        })
        .await?;
        self.stack.push(StackEntry {
            rel: rel.to_string(),
            fd: Some(fd),
            mode,
            mtime,
        });
        Ok(())
    }

    async fn dir_end(&mut self) -> Result<(), BrowserError> {
        if self.stack.len() <= 1 {
            return Ok(());
        }
        let entry = self.stack.pop().expect("len > 1");
        if let Some(fd) = entry.fd {
            let mode = entry.mode;
            let mtime = entry.mtime;
            run_blocking(move || {
                unsafe {
                    libc::fchmod(fd.as_raw_fd(), ((mode & 0o777) | 0o700) as libc::mode_t);
                }
                set_times(fd.as_raw_fd(), mtime);
                Ok(())
            })
            .await?;
        }
        Ok(())
    }

    async fn file_begin(&mut self, rel: &str, _meta: &FileMeta) -> Result<(), BrowserError> {
        // `_meta` is the exec-agent's up-front size/mode/mtime channel; the
        // local sink applies source attrs at file_end through the held fd.
        let (pfd, name) = self.align(rel)?;
        let pfd_open = Arc::clone(&pfd);
        let name_open = name.clone();
        let rel_owned = rel.to_string();
        let resumable = self.resumable;
        let fd = run_blocking(move || {
            let mut raw = unsafe {
                libc::openat(
                    pfd_open.as_raw_fd(),
                    name_open.as_ptr(),
                    libc::O_WRONLY
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    0o600,
                )
            };
            if raw < 0 {
                let e = std::io::Error::last_os_error();
                if resumable && e.raw_os_error() == Some(libc::EEXIST) {
                    let st = statat(pfd_open.as_raw_fd(), &name_open, false).map_err(|se| {
                        map_io(se, &format!("Couldn't replace staged {rel_owned}"))
                    })?;
                    let euid = unsafe { libc::geteuid() };
                    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG || st.st_uid != euid {
                        return Err(BrowserError::new(
                            ErrorKind::Other,
                            format!("Can't replace staged {rel_owned}"),
                        ));
                    }
                    if unsafe { libc::unlinkat(pfd_open.as_raw_fd(), name_open.as_ptr(), 0) } != 0 {
                        return Err(map_io(
                            std::io::Error::last_os_error(),
                            &format!("Couldn't replace staged {rel_owned}"),
                        ));
                    }
                    raw = unsafe {
                        libc::openat(
                            pfd_open.as_raw_fd(),
                            name_open.as_ptr(),
                            libc::O_WRONLY
                                | libc::O_CREAT
                                | libc::O_EXCL
                                | libc::O_NOFOLLOW
                                | libc::O_CLOEXEC,
                            0o600,
                        )
                    };
                    if raw < 0 {
                        return Err(map_io(
                            std::io::Error::last_os_error(),
                            &format!("Couldn't write {rel_owned}"),
                        ));
                    }
                } else {
                    return Err(map_io(e, &format!("Couldn't write {rel_owned}")));
                }
            }
            // SAFETY: successful openat.
            Ok(unsafe { OwnedFd::from_raw_fd(raw) })
        })
        .await?;
        self.current = Some(fd);
        self.current_rel = Some((pfd, name, rel.to_string()));
        self.current_hasher = Some(Sha256::new());
        self.last_file_sha256 = None;
        Ok(())
    }

    async fn file_resume_begin(
        &mut self,
        rel: &str,
        meta: &FileMeta,
        offset: u64,
        prefix_sha256: &str,
    ) -> Result<(), BrowserError> {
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
        let (pfd, name) = self.align(rel)?;
        let pfd_open = Arc::clone(&pfd);
        let name_open = name.clone();
        let rel_owned = rel.to_string();
        let (fd, hasher) = run_blocking(move || {
            let raw = unsafe {
                libc::openat(
                    pfd_open.as_raw_fd(),
                    name_open.as_ptr(),
                    libc::O_RDWR | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if raw < 0 {
                return Err(BrowserError::other(format!(
                    "resume prefix mismatch: missing staged {rel_owned}"
                ))
                .with_agent_rc(AGENT_RC_RESUME_MISMATCH));
            }
            let owned = unsafe { OwnedFd::from_raw_fd(raw) };
            let st = fstat_fd(owned.as_raw_fd())
                .map_err(|e| map_io(e, &format!("stat staged {rel_owned}")))?;
            let euid = unsafe { libc::geteuid() };
            if (st.st_mode & libc::S_IFMT) != libc::S_IFREG || st.st_uid != euid {
                return Err(BrowserError::other(format!(
                    "resume prefix mismatch: staged {rel_owned} failed identity check"
                ))
                .with_agent_rc(AGENT_RC_RESUME_MISMATCH));
            }
            let staged_len = st.st_size.max(0) as u64;
            if staged_len < offset {
                return Err(BrowserError::other(format!(
                    "resume prefix mismatch: staged {rel_owned} shorter than offset ({staged_len} < {offset})"
                ))
                .with_agent_rc(AGENT_RC_RESUME_MISMATCH));
            }
            let Some(hasher) = hash_prefix_fd(owned.as_raw_fd(), offset)
                .map_err(|e| map_io(e, &format!("hashing staged prefix for {rel_owned}")))?
            else {
                return Err(BrowserError::other(format!(
                    "resume prefix mismatch: unexpected EOF reading staged {rel_owned}"
                ))
                .with_agent_rc(AGENT_RC_RESUME_MISMATCH));
            };
            let got_prefix = sha256_hex_bytes(&hasher.clone().finalize());
            if got_prefix != norm_prefix {
                return Err(BrowserError::other(format!(
                    "resume prefix sha256 mismatch for {rel_owned}"
                ))
                .with_agent_rc(AGENT_RC_RESUME_MISMATCH));
            }
            if staged_len > offset
                && unsafe { libc::ftruncate(owned.as_raw_fd(), offset as libc::off_t) } != 0
            {
                return Err(map_io(
                    std::io::Error::last_os_error(),
                    &format!("truncating staged {rel_owned}"),
                ));
            }
            let pos = unsafe { libc::lseek(owned.as_raw_fd(), offset as libc::off_t, libc::SEEK_SET) };
            if pos < 0 || pos as u64 != offset {
                return Err(map_io(
                    std::io::Error::last_os_error(),
                    &format!("seeking staged {rel_owned}"),
                ));
            }
            Ok((owned, hasher))
        })
        .await?;
        self.current = Some(fd);
        self.current_rel = Some((pfd, name, rel.to_string()));
        self.current_hasher = Some(hasher);
        self.last_file_sha256 = None;
        Ok(())
    }

    async fn file_chunk(&mut self, data: &[u8]) -> Result<(), BrowserError> {
        let fd = self
            .current
            .take()
            .ok_or_else(|| BrowserError::new(ErrorKind::Other, "no file open"))?;
        if let Some(ref mut hasher) = self.current_hasher {
            hasher.update(data);
        }
        let chunk = data.to_vec();
        let (fd, res) = tokio::task::spawn_blocking(move || {
            let r =
                write_all_fd(fd.as_raw_fd(), &chunk).map_err(|e| map_io(e, "writing staged file"));
            (fd, r)
        })
        .await
        .map_err(|e| BrowserError::other(format!("local write worker failed: {e}")))?;
        self.current = Some(fd);
        res
    }

    async fn file_end(&mut self, mode: u32, mtime: i64) -> Result<(), BrowserError> {
        self.file_end_verified(mode, mtime, None).await
    }

    async fn file_end_verified(
        &mut self,
        mode: u32,
        mtime: i64,
        expected_sha256: Option<&str>,
    ) -> Result<(), BrowserError> {
        let fd = self
            .current
            .take()
            .ok_or_else(|| BrowserError::new(ErrorKind::Other, "no file open"))?;
        let current_rel = self.current_rel.take();
        let actual_sha = self
            .current_hasher
            .take()
            .map(|h| sha256_hex_bytes(&h.finalize()));
        self.last_file_sha256 = actual_sha.clone();

        // Verify end-to-end SHA-256 digest BEFORE fsync + close + placement!
        if let (Some(expected), Some(actual)) = (expected_sha256, actual_sha.as_deref()) {
            let norm = validate_sha256_hex(expected)?;
            if actual != norm {
                let rel_label = current_rel
                    .as_ref()
                    .map(|(_, _, r)| r.clone())
                    .unwrap_or_else(|| "staged file".to_string());
                let _ = run_blocking(move || {
                    drop(fd);
                    if let Some((pfd, name, _)) = current_rel {
                        unsafe {
                            libc::unlinkat(pfd.as_raw_fd(), name.as_ptr(), 0);
                        }
                    }
                    Ok(())
                })
                .await;
                return Err(BrowserError::checksum_mismatch(format!(
                    "SHA-256 checksum mismatch for {rel_label}: expected {norm}, got {actual}"
                ))
                .with_agent_rc(AGENT_RC_CHECKSUM_MISMATCH));
            }
        }

        let sync_close = Arc::clone(&self.sync_close);
        run_blocking(move || finalize_fd_sync_close(fd, mode, mtime, sync_close.as_ref())).await
    }

    async fn file_verify_sha256(&mut self, sha256_hex: &str) -> Result<(), BrowserError> {
        let norm = validate_sha256_hex(sha256_hex)?;
        if let Some(ref actual) = self.last_file_sha256 {
            if actual != &norm {
                return Err(BrowserError::checksum_mismatch(format!(
                    "SHA-256 checksum mismatch: expected {norm}, got {actual}"
                ))
                .with_agent_rc(AGENT_RC_CHECKSUM_MISMATCH));
            }
        }
        Ok(())
    }

    async fn symlink(&mut self, rel: &str, target: &str) -> Result<bool, BrowserError> {
        self.symlink_bytes(rel, target.as_bytes()).await
    }

    async fn symlink_bytes(&mut self, rel: &str, target: &[u8]) -> Result<bool, BrowserError> {
        let (pfd, name) = self.align(rel)?;
        let Ok(t) = CString::new(target) else {
            return Ok(false);
        };
        let resumable = self.resumable;
        let rel_owned = rel.to_string();
        run_blocking(move || {
            if unsafe { libc::symlinkat(t.as_ptr(), pfd.as_raw_fd(), name.as_ptr()) } != 0 {
                let e = std::io::Error::last_os_error();
                if resumable && e.raw_os_error() == Some(libc::EEXIST) {
                    let st = statat(pfd.as_raw_fd(), &name, false)
                        .map_err(|se| map_io(se, &format!("Couldn't replace link {rel_owned}")))?;
                    let euid = unsafe { libc::geteuid() };
                    if (st.st_mode & libc::S_IFMT) != libc::S_IFLNK || st.st_uid != euid {
                        return Err(BrowserError::new(
                            ErrorKind::Other,
                            format!("Can't replace staged link {rel_owned}"),
                        ));
                    }
                    if unsafe { libc::unlinkat(pfd.as_raw_fd(), name.as_ptr(), 0) } != 0 {
                        return Err(map_io(
                            std::io::Error::last_os_error(),
                            &format!("Couldn't replace link {rel_owned}"),
                        ));
                    }
                    if unsafe { libc::symlinkat(t.as_ptr(), pfd.as_raw_fd(), name.as_ptr()) } != 0 {
                        return Err(map_io(
                            std::io::Error::last_os_error(),
                            &format!("Couldn't write link {rel_owned}"),
                        ));
                    }
                } else {
                    return Err(map_io(e, &format!("Couldn't write link {rel_owned}")));
                }
            }
            Ok(true)
        })
        .await
    }

    fn may_have_changed_destination(&self) -> bool {
        self.mutated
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

    async fn place_selective(
        &mut self,
        _top_names: &[String],
        replace: bool,
        replace_allow: Option<&[String]>,
        cancel: &CancellationToken,
    ) -> Result<(Vec<String>, Vec<(String, String)>), BrowserError> {
        if cancel.is_cancelled() {
            return Err(BrowserError::new(ErrorKind::Other, "Cancelled")
                .with_destination_changed(self.mutated));
        }
        // Close any open dir stack entries before placement.
        while self.stack.len() > 1 {
            self.dir_end().await?;
        }
        let sfd = Arc::clone(&self.sfd);
        let dfd = Arc::clone(&self.dfd);
        let renamer = Arc::clone(&self.renamer);
        let allow_owned: Option<Vec<String>> = replace_allow.map(|s| s.to_vec());
        let cancel_clone = cancel.clone();
        let initial_mutated = self.mutated;
        let (mutated, res) = tokio::task::spawn_blocking(move || {
            let mut mutated = initial_mutated;
            let mut conflicts = Vec::new();
            let mut errors = Vec::new();
            let r = Self::place_in_blocking(
                renamer.as_ref(),
                sfd.as_raw_fd(),
                dfd.as_raw_fd(),
                "",
                replace,
                allow_owned.as_deref(),
                &cancel_clone,
                &mut mutated,
                &mut conflicts,
                &mut errors,
                0,
            )
            .map(|()| (conflicts, errors));
            (mutated, r)
        })
        .await
        .map_err(|e| BrowserError::other(format!("local placement worker failed: {e}")))?;
        self.mutated = mutated;
        res
    }

    async fn disconnect_preserve_stage(&mut self) -> Result<(), BrowserError> {
        // Flush/fsync any partially written staged file so resume picks up
        // cleanly from disk, then mark removed=true so Drop preserves stage.
        self.current_rel = None;
        self.current_hasher = None;
        if let Some(fd) = self.current.take() {
            let sync_close = Arc::clone(&self.sync_close);
            let _ = run_blocking(move || {
                let raw = fd.into_raw_fd();
                let _ = sync_close.fsync(raw);
                let _ = sync_close.close(raw);
                Ok(())
            })
            .await;
        }
        while self.stack.len() > 1 {
            let _ = self.dir_end().await;
        }
        self.removed = true;
        Ok(())
    }

    async fn remove(&mut self) -> Result<(), BrowserError> {
        if self.removed {
            return Ok(());
        }
        self.current = None;
        self.current_rel = None;
        self.current_hasher = None;
        while self.stack.len() > 1 {
            let _ = self.dir_end().await;
        }
        let dfd = Arc::clone(&self.dfd);
        let sfd = Arc::clone(&self.sfd);
        let stage_name = self.stage_name.clone();
        run_blocking(move || {
            Self::remove_stage_handles(dfd.as_raw_fd(), sfd.as_raw_fd(), &stage_name)
        })
        .await?;
        self.removed = true;
        Ok(())
    }
}

/// Keep OsString import used (raw-name handling helper for tests/debug).
#[allow(dead_code)]
fn osstring_from_raw(raw: Vec<u8>) -> OsString {
    OsString::from_vec(raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::transfer::{stage_dir_name, CopySink};
    use std::path::{Path, PathBuf};
    use tokio_util::sync::CancellationToken;

    /// Isolated temp dir, removed on drop (invariant: tests never share a
    /// fixed scratch path).
    struct TmpDir(PathBuf);
    impl TmpDir {
        fn new(tag: &str) -> TmpDir {
            use rand::Rng as _;
            let n: u64 = rand::rng().random();
            let dir = std::env::temp_dir().join(format!(
                "taildrop-m1-local-{tag}-{}-{n:016x}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).expect("create temp dir");
            TmpDir(std::fs::canonicalize(&dir).expect("canonicalize"))
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TmpDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Injected rename behavior (the documented test seam): every
    /// no-replace rename fails with `nr`, every replacing rename with `r`.
    struct FakeRename {
        nr: i32,
        r: i32,
    }
    impl RenameNoReplace for FakeRename {
        fn rename_noreplace(
            &self,
            _sfd: RawFd,
            _sname: &CStr,
            _dfd: RawFd,
            _dname: &CStr,
        ) -> Result<(), i32> {
            Err(self.nr)
        }
        fn rename_replace(
            &self,
            _sfd: RawFd,
            _sname: &CStr,
            _dfd: RawFd,
            _dname: &CStr,
        ) -> Result<(), i32> {
            Err(self.r)
        }
    }

    fn stage_leftovers(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .map(|e| e.file_name().to_string_lossy().to_string())
                    .filter(|n| n.starts_with(crate::browser::STAGE_PREFIX))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn set_mtime(path: &Path, secs: i64) {
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(path.as_os_str().as_bytes()).expect("path cstr");
        let ts = libc::timespec {
            tv_sec: secs,
            tv_nsec: 0,
        };
        let times = [ts, ts];
        unsafe {
            libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), 0);
        }
    }

    // ---- staging creation attacks ----

    /// A pre-planted SYMLINK at the exact stage name must be refused
    /// (mkdirat EEXIST) — and never followed, so the victim is untouched.
    #[test]
    fn preplanted_symlink_stage_is_refused() {
        let root = TmpDir::new("preplant-link");
        let dst = root.path().join("dst");
        let victim = root.path().join("victim");
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::create_dir_all(&victim).unwrap();
        std::fs::write(victim.join("secret.txt"), b"secret").unwrap();
        let tag = "0123456789abcdef";
        std::os::unix::fs::symlink(&victim, dst.join(stage_dir_name(tag))).unwrap();

        let e = LocalSink::open(dst.to_str().unwrap(), tag)
            .expect_err("planted symlink at the stage name must be refused");
        assert_eq!(e.kind, ErrorKind::Exists);
        // Victim untouched, link still a link (never followed, never unlinked).
        assert_eq!(std::fs::read(victim.join("secret.txt")).unwrap(), b"secret");
        assert!(dst
            .join(stage_dir_name(tag))
            .symlink_metadata()
            .unwrap()
            .is_symlink());
    }

    /// A pre-planted non-empty DIRECTORY (even with plausible mode) must be
    /// refused — the sink never writes into an existing folder.
    #[test]
    fn preplanted_dir_stage_is_refused() {
        let root = TmpDir::new("preplant-dir");
        let dst = root.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let tag = "fedcba9876543210";
        let planted = dst.join(stage_dir_name(tag));
        std::fs::create_dir(&planted).unwrap();
        std::fs::write(planted.join("attacker.txt"), b"evil").unwrap();

        let e = LocalSink::open(dst.to_str().unwrap(), tag)
            .expect_err("planted directory must be refused");
        assert_eq!(e.kind, ErrorKind::Exists);
        assert_eq!(
            std::fs::read(planted.join("attacker.txt")).unwrap(),
            b"evil"
        );
    }

    /// Swap-before-unlink: after the sink opened its stage, an attacker
    /// replaces the stage NAME with a symlink to a victim dir. Cleanup must
    /// empty only the held fd (the orphaned original) and NEVER unlink the
    /// planted name — dev/ino identity guard.
    #[tokio::test]
    async fn swapped_stage_name_is_never_unlinked() {
        let root = TmpDir::new("swap-stage");
        let dst = root.path().join("dst");
        let victim = root.path().join("victim");
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::create_dir_all(&victim).unwrap();
        std::fs::write(victim.join("secret.txt"), b"secret").unwrap();
        let tag = "aaaaaaaaaaaaaaaa";
        let mut sink = LocalSink::open(dst.to_str().unwrap(), tag).expect("open stage");
        // Stage some content through the normal sink path.
        sink.file_begin(
            "a.txt",
            &FileMeta {
                size: 7,
                mode: 0o644,
                mtime: 0,
            },
        )
        .await
        .unwrap();
        sink.file_chunk(b"payload").await.unwrap();
        sink.file_end(0o644, 0).await.unwrap();

        // Attacker swaps the stage name for a symlink to the victim.
        let stage = dst.join(stage_dir_name(tag));
        std::fs::remove_dir_all(&stage).unwrap();
        std::os::unix::fs::symlink(&victim, &stage).unwrap();

        // Cleanup runs (as it does on every exit path): must not touch the
        // planted name or anything under the victim.
        sink.remove().await.unwrap();
        assert!(victim.join("secret.txt").exists(), "victim untouched");
        assert!(
            stage.symlink_metadata().unwrap().is_symlink(),
            "planted link was NOT unlinked (dev/ino guard)"
        );
    }

    // ---- rename seam injection: EXDEV + non-atomic fail closed ----

    async fn stage_one_file(dst: &str, tag: &str, errno_nr: i32) -> LocalSink {
        let mut sink = LocalSink::open_with(
            dst,
            tag,
            Box::new(FakeRename {
                nr: errno_nr,
                r: libc::EIO,
            }),
        )
        .expect("open_with fake renamer");
        sink.file_begin(
            "a.txt",
            &FileMeta {
                size: 5,
                mode: 0o644,
                mtime: 0,
            },
        )
        .await
        .unwrap();
        sink.file_chunk(b"hello").await.unwrap();
        sink.file_end(0o644, 0).await.unwrap();
        sink
    }

    /// EXDEV (cross-device) must fail closed: the error is aggregated for
    /// the row, and NOTHING is placed by any fallback copy.
    #[tokio::test]
    async fn exdev_rename_fails_closed() {
        let root = TmpDir::new("exdev");
        let dst = root.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let tag = "bbbbbbbbbbbbbbbb";
        let mut sink = stage_one_file(dst.to_str().unwrap(), tag, libc::EXDEV).await;
        let (conflicts, errors) = sink
            .place(&["a.txt".to_string()], false)
            .await
            .expect("place aggregates, never throws for row errors");
        assert!(conflicts.is_empty());
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].0, "a.txt");
        // Fail closed: no fallback copy landed the file.
        assert!(!dst.join("a.txt").exists());
        sink.remove().await.unwrap();
        assert!(stage_leftovers(&dst).is_empty());
    }

    /// A filesystem where renameat2/renameatx_np is unavailable
    /// (EINVAL/ENOSYS/EOPNOTSUPP) must fail closed with the non-atomic
    /// message — never silently downgrade to a replacing rename.
    #[tokio::test]
    async fn non_atomic_fs_fails_closed() {
        let root = TmpDir::new("nonatomic");
        let dst = root.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let tag = "cccccccccccccccc";
        let mut sink = stage_one_file(dst.to_str().unwrap(), tag, libc::EINVAL).await;
        let (conflicts, errors) = sink.place(&["a.txt".to_string()], false).await.unwrap();
        assert!(conflicts.is_empty());
        assert_eq!(errors.len(), 1);
        assert!(
            errors[0].1.contains("atomically"),
            "expected non-atomic message, got {:?}",
            errors[0].1
        );
        assert!(!dst.join("a.txt").exists());
        sink.remove().await.unwrap();
        assert!(stage_leftovers(&dst).is_empty());
    }

    // ---- full local→local copy runs (RealRename, kernel semantics) ----

    use crate::browser::transfer::{self, Side};
    use crate::browser::CopyRequest;
    use std::sync::{Arc, Mutex};

    fn local_req(src: &str, dst: &str, names: &[&str], replace: bool) -> CopyRequest {
        CopyRequest {
            src_target: "local".to_string(),
            src_user: None,
            src_dir: src.to_string(),
            dst_target: "local2".to_string(),
            dst_user: None,
            dst_dir: dst.to_string(),
            names: names.iter().map(|s| s.to_string()).collect(),
            replace,
            replace_names: None,
        }
    }

    fn noop_emit() -> Arc<dyn Fn(u8, String, String) + Send + Sync> {
        Arc::new(|_p, _r, _f| ())
    }

    #[tokio::test]
    async fn local_to_local_fidelity() {
        let root = TmpDir::new("l2l-fidelity");
        let src = root.path().join("src");
        let dst = root.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("hello.txt"), b"hello world").unwrap();
        std::fs::create_dir(src.join("sub")).unwrap();
        std::fs::write(src.join("sub/inner.bin"), vec![5u8; 1000]).unwrap();
        std::os::unix::fs::symlink("hello.txt", src.join("link.txt")).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            src.join("hello.txt"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        std::fs::set_permissions(src.join("sub"), std::fs::Permissions::from_mode(0o750)).unwrap();
        set_mtime(&src.join("hello.txt"), 1_600_000_000);

        let outcome = transfer::run_copy(
            &local_req(
                src.to_str().unwrap(),
                dst.to_str().unwrap(),
                &["hello.txt", "sub", "link.txt"],
                false,
            ),
            &Side::Local,
            &Side::Local,
            CancellationToken::new(),
            noop_emit(),
        )
        .await
        .expect("local→local copy succeeds");
        assert_eq!(outcome.skipped, 0);
        assert_eq!(outcome.bytes, 11 + 1000);

        // Content, links-as-links, modes, mtime.
        assert_eq!(
            std::fs::read(dst.join("hello.txt")).unwrap(),
            b"hello world"
        );
        assert_eq!(
            std::fs::read(dst.join("sub/inner.bin")).unwrap(),
            vec![5u8; 1000]
        );
        let lm = std::fs::symlink_metadata(dst.join("link.txt")).unwrap();
        assert!(lm.is_symlink());
        assert_eq!(
            std::fs::read_link(dst.join("link.txt"))
                .unwrap()
                .to_str()
                .unwrap(),
            "hello.txt"
        );
        assert_eq!(
            std::fs::metadata(dst.join("hello.txt"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o644
        );
        assert_eq!(
            std::fs::metadata(dst.join("sub"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o750
        );
        let mt = std::fs::metadata(dst.join("hello.txt"))
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert_eq!(mt, 1_600_000_000);
        // Cleanup on the done path.
        assert!(stage_leftovers(&dst).is_empty());
    }

    #[tokio::test]
    async fn local_exact_name_conflict_refuses_then_replaces_with_consent() {
        let root = TmpDir::new("l2l-conflict");
        let src = root.path().join("src");
        let dst = root.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("hello.txt"), b"NEW").unwrap();
        std::fs::write(dst.join("hello.txt"), b"OLD").unwrap();

        // Without consent: refused (renameat2 RENAME_NOREPLACE → EEXIST),
        // destination untouched, staging cleaned.
        let e = transfer::run_copy(
            &local_req(
                src.to_str().unwrap(),
                dst.to_str().unwrap(),
                &["hello.txt"],
                false,
            ),
            &Side::Local,
            &Side::Local,
            CancellationToken::new(),
            noop_emit(),
        )
        .await
        .expect_err("conflict without consent");
        assert_eq!(e.kind, ErrorKind::Exists);
        assert_eq!(std::fs::read(dst.join("hello.txt")).unwrap(), b"OLD");
        assert!(stage_leftovers(&dst).is_empty());

        // With explicit consent: replaced atomically.
        transfer::run_copy(
            &local_req(
                src.to_str().unwrap(),
                dst.to_str().unwrap(),
                &["hello.txt"],
                true,
            ),
            &Side::Local,
            &Side::Local,
            CancellationToken::new(),
            noop_emit(),
        )
        .await
        .expect("consented replace");
        assert_eq!(std::fs::read(dst.join("hello.txt")).unwrap(), b"NEW");
        assert!(stage_leftovers(&dst).is_empty());
    }

    /// Case-insensitive clash: the FILESYSTEM decides (renameat2 EEXIST),
    /// never a string comparison. Adaptive: on a case-sensitive volume the
    /// copy simply succeeds and both names coexist.
    #[tokio::test]
    async fn case_clash_asks_the_filesystem() {
        let root = TmpDir::new("l2l-case");
        let src = root.path().join("src");
        let dst = root.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("file.txt"), b"lower").unwrap();
        std::fs::write(dst.join("File.txt"), b"upper").unwrap();
        // Ask the filesystem, not strings:
        let case_insensitive = dst.join("FILE.TXT").exists();

        let r = transfer::run_copy(
            &local_req(
                src.to_str().unwrap(),
                dst.to_str().unwrap(),
                &["file.txt"],
                false,
            ),
            &Side::Local,
            &Side::Local,
            CancellationToken::new(),
            noop_emit(),
        )
        .await;
        if case_insensitive {
            let e = r.expect_err("case-insensitive FS must refuse the clash");
            assert_eq!(e.kind, ErrorKind::Exists);
            assert_eq!(std::fs::read(dst.join("File.txt")).unwrap(), b"upper");
        } else {
            r.expect("case-sensitive FS places both names");
            assert_eq!(std::fs::read(dst.join("file.txt")).unwrap(), b"lower");
            assert_eq!(std::fs::read(dst.join("File.txt")).unwrap(), b"upper");
        }
        assert!(stage_leftovers(&dst).is_empty());
    }

    /// Mid-copy cancel on the LOCAL destination leaves no stage and no
    /// partially placed files (pre-cancelled token: refused before
    /// staging exists).
    #[tokio::test]
    async fn local_precancelled_copy_creates_nothing() {
        let root = TmpDir::new("l2l-cancel");
        let src = root.path().join("src");
        let dst = root.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("a.txt"), b"a").unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let e = transfer::run_copy(
            &local_req(
                src.to_str().unwrap(),
                dst.to_str().unwrap(),
                &["a.txt"],
                false,
            ),
            &Side::Local,
            &Side::Local,
            cancel,
            noop_emit(),
        )
        .await
        .expect_err("pre-cancelled");
        assert!(transfer::is_cancelled(&e));
        assert!(stage_leftovers(&dst).is_empty());
        assert!(!dst.join("a.txt").exists());
    }

    /// Progress events are real-byte based: a multi-chunk local copy emits
    /// through the same ProgressReporter path (smoke: completes and counts
    /// every byte exactly once).
    #[tokio::test]
    async fn local_copy_counts_real_bytes() {
        let root = TmpDir::new("l2l-bytes");
        let src = root.path().join("src");
        let dst = root.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        let big = vec![42u8; crate::browser::transfer::CHUNK * 3 + 17];
        std::fs::write(src.join("big.bin"), &big).unwrap();
        let pcts: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let p2 = pcts.clone();
        let emit: Arc<dyn Fn(u8, String, String) + Send + Sync> =
            Arc::new(move |p: u8, _r: String, _f: String| p2.lock().unwrap().push(p));
        let outcome = transfer::run_copy(
            &local_req(
                src.to_str().unwrap(),
                dst.to_str().unwrap(),
                &["big.bin"],
                false,
            ),
            &Side::Local,
            &Side::Local,
            CancellationToken::new(),
            emit,
        )
        .await
        .unwrap();
        assert_eq!(outcome.bytes as usize, big.len());
        assert_eq!(std::fs::read(dst.join("big.bin")).unwrap(), big);
        assert!(stage_leftovers(&dst).is_empty());
    }

    // ------------------------------------------------------------------
    // U2 planned integration tests (#18, #23, #24)
    // ------------------------------------------------------------------

    /// Finding #18: `names_at` returns an error on an invalid fd and cleanly
    /// enumerates + closes directory streams on a valid fd.
    #[test]
    fn u2_f18_names_at_errors_on_bad_fd_and_lists_valid_dir() {
        let err = names_at(-1).err().expect("invalid fd must fail");
        assert_eq!(err.raw_os_error(), Some(libc::EBADF));
        let tmp = TmpDir::new("u2-f18");
        std::fs::write(tmp.0.join("alpha.txt"), b"1").unwrap();
        std::fs::write(tmp.0.join("beta.txt"), b"2").unwrap();
        let dir_fd = open_top(tmp.0.to_str().unwrap()).unwrap();
        let names = names_at(dir_fd.as_raw_fd()).unwrap();
        let texts: Vec<_> = names.iter().filter_map(|n| n.text.clone()).collect();
        assert_eq!(texts, vec!["alpha.txt", "beta.txt"]);

        // A partial listing followed by EIO must fail rather than treating
        // the null pointer as EOF. The invalid-fd case never reaches readdir.
        let mut returned_entry = false;
        let err = names_at_with(dir_fd.as_raw_fd(), |dir| unsafe {
            if returned_entry {
                set_errno(libc::EIO);
                return std::ptr::null_mut();
            }
            let ent = libc::readdir(dir);
            if !ent.is_null() {
                let name = CStr::from_ptr((*ent).d_name.as_ptr());
                returned_entry = name.to_bytes() != b"." && name.to_bytes() != b"..";
            }
            ent
        })
        .err()
        .expect("mid-enumeration EIO must not return a partial successful listing");
        assert!(returned_entry);
        assert_eq!(err.raw_os_error(), Some(libc::EIO));
    }

    /// Finding #23: local-to-local copy preserves raw non-UTF-8 symlink target
    /// bytes verbatim (never mangling `0xFF` into `EF BF BD`).
    #[tokio::test]
    async fn u2_f23_local_symlink_preserves_raw_non_utf8_target_bytes() {
        use std::os::unix::ffi::OsStrExt;

        let src = TmpDir::new("u2-f23-src");
        let dst = TmpDir::new("u2-f23-dst");
        let raw_target: &[u8] = b"target-\xff-raw";
        let link_src = src.0.join("raw.lnk");
        std::os::unix::fs::symlink(std::ffi::OsStr::from_bytes(raw_target), &link_src).unwrap();

        let emit: Arc<dyn Fn(u8, String, String) + Send + Sync> = Arc::new(|_, _, _| {});
        let outcome = transfer::run_copy(
            &local_req(
                src.0.to_str().unwrap(),
                dst.0.to_str().unwrap(),
                &["raw.lnk"],
                false,
            ),
            &Side::Local,
            &Side::Local,
            CancellationToken::new(),
            emit,
        )
        .await
        .expect("local copy of raw-byte symlink must succeed");
        assert_eq!(outcome.skipped, 0);
        let copied_target = std::fs::read_link(dst.0.join("raw.lnk")).unwrap();
        assert_eq!(
            copied_target.as_os_str().as_bytes(),
            raw_target,
            "raw symlink target bytes must not be corrupted by lossy UTF-8 decoding"
        );
    }

    /// Finding #24: `LocalSink::remove` propagates unlink/rmdir failures and
    /// does not mark `removed = true` until removal is confirmed, allowing retry.
    #[tokio::test]
    async fn u2_f24_local_sink_remove_propagates_failure_and_allows_retry() {
        use std::os::unix::fs::PermissionsExt;

        let dst = TmpDir::new("u2-f24-dst");
        let tag = crate::browser::transfer::new_stage_tag();
        let mut sink = LocalSink::open(dst.0.to_str().unwrap(), &tag).unwrap();
        sink.file_begin(
            "item.txt",
            &FileMeta {
                size: 3,
                mode: 0o644,
                mtime: 1_700_000_000,
            },
        )
        .await
        .unwrap();
        sink.file_chunk(b"abc").await.unwrap();
        sink.file_end(0o644, 1_700_000_000).await.unwrap();

        let stage_path = dst.0.join(stage_dir_name(&tag));
        // Make stage_path read-only so unlinking item.txt inside it fails with EACCES.
        std::fs::set_permissions(&stage_path, std::fs::Permissions::from_mode(0o500)).unwrap();
        let err = sink
            .remove()
            .await
            .expect_err("cleanup must propagate EACCES instead of returning Ok");
        assert!(
            err.message.contains("retained"),
            "error should report retained stage: {err:?}"
        );
        assert!(stage_path.exists(), "stage still exists on disk");

        // Restore permissions and retry: must succeed now that `removed` wasn't prematurely set.
        std::fs::set_permissions(&stage_path, std::fs::Permissions::from_mode(0o700)).unwrap();
        sink.remove()
            .await
            .expect("retry after restoring perms must remove stage");
        assert!(!stage_path.exists(), "retry must remove the stage dir");
    }

    /// Holistic U3 (#6): mid-placement cancellation stops subsequent mutations
    /// in `LocalSink`, settles cleanly, reports accurate `destination_changed`,
    /// and cleans unplaced staged entries on `remove()`.
    #[tokio::test]
    async fn holistic_u3_f6_local_sink_mid_placement_cancel_stops_subsequent_mutations() {
        struct CancelAfterFirstRenamer {
            inner: RealRename,
            cancel: CancellationToken,
            calls: std::sync::atomic::AtomicUsize,
        }
        impl RenameNoReplace for CancelAfterFirstRenamer {
            fn rename_noreplace(
                &self,
                sfd: RawFd,
                s: &std::ffi::CStr,
                dfd: RawFd,
                d: &std::ffi::CStr,
            ) -> Result<(), i32> {
                let res = self.inner.rename_noreplace(sfd, s, dfd, d);
                if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    self.cancel.cancel();
                }
                res
            }
            fn rename_replace(
                &self,
                sfd: RawFd,
                s: &std::ffi::CStr,
                dfd: RawFd,
                d: &std::ffi::CStr,
            ) -> Result<(), i32> {
                self.inner.rename_replace(sfd, s, dfd, d)
            }
        }

        let dst = TmpDir::new("u3-f6-local-dst");
        let cancel = CancellationToken::new();
        let tag = crate::browser::transfer::new_stage_tag();
        let mut sink = LocalSink::open_with(
            dst.0.to_str().unwrap(),
            &tag,
            Box::new(CancelAfterFirstRenamer {
                inner: RealRename,
                cancel: cancel.clone(),
                calls: std::sync::atomic::AtomicUsize::new(0),
            }),
        )
        .unwrap();
        for name in ["a.txt", "b.txt", "c.txt"] {
            sink.file_begin(
                name,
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
        }
        let err = sink
            .place_selective(
                &["a.txt".into(), "b.txt".into(), "c.txt".into()],
                false,
                None,
                &cancel,
            )
            .await
            .expect_err("mid-placement cancel must abort remaining items");
        assert!(crate::browser::transfer::is_cancelled(&err), "{err:?}");
        assert_eq!(err.destination_changed, Some(true));
        assert!(dst.0.join("a.txt").exists(), "first item placed");
        assert!(
            !dst.0.join("b.txt").exists() && !dst.0.join("c.txt").exists(),
            "subsequent items must NOT be placed after cancel"
        );
        sink.remove().await.unwrap();
        assert!(
            !dst.0.join(stage_dir_name(&tag)).exists(),
            "unplaced staged entries must be cleaned on remove"
        );
    }

    #[test]
    fn oracle_provisional_stage_with_changed_mode_is_disclosed() {
        use std::os::unix::fs::PermissionsExt;
        let dst = TmpDir::new("oracle-provisional-mode");
        let tag = crate::browser::transfer::new_stage_tag();
        let stage = dst.0.join(stage_dir_name(&tag));
        let changed_stage = stage.clone();
        let err = match LocalSink::open_with_post_mkdir_hook(
            dst.0.to_str().unwrap(),
            &tag,
            Box::new(RealRename),
            Some(Box::new(move || {
                std::fs::set_permissions(changed_stage, std::fs::Permissions::from_mode(0o500))
                    .unwrap();
                Err(BrowserError::other("post-mkdir failure"))
            })),
        ) {
            Err(err) => err,
            Ok(_) => panic!("injected failure must abort construction"),
        };
        assert!(stage.exists());
        assert_eq!(err.destination_changed, Some(true), "{err:?}");
        assert!(err.message.contains(stage.to_str().unwrap()), "{err:?}");
    }

    /// Audit Bug #19: `LocalSink::open` installs a provisional RAII cleanup
    /// guard immediately after `mkdirat` so a post-mkdir failure removes the
    /// empty stage directory (or discloses the retained stage path +
    /// `destination_changed=true` if cleanup fails).
    #[test]
    fn u3_audit_bug19_local_sink_provisional_guard_cleans_or_discloses_stage() {
        use std::os::unix::fs::PermissionsExt;

        let dst = TmpDir::new("u3-bug19-local");
        // 1. Post-mkdir failure while dst is writable -> guard removes empty stage dir.
        let tag1 = crate::browser::transfer::new_stage_tag();
        let stage1 = stage_dir_name(&tag1);
        let err1 = match LocalSink::open_with_post_mkdir_hook(
            dst.0.to_str().unwrap(),
            &tag1,
            Box::new(RealRename),
            Some(Box::new(|| {
                Err(BrowserError::other(
                    "simulated post-mkdir constructor error",
                ))
            })),
        ) {
            Err(e) => e,
            Ok(_) => panic!("injected post-mkdir failure must fail open"),
        };
        assert!(
            !dst.0.join(&stage1).exists(),
            "provisional RAII guard must remove stage dir on post-mkdir failure"
        );
        assert_ne!(err1.destination_changed, Some(true));

        // 2. Post-mkdir failure when dst becomes read-only (0500) -> cleanup
        //    fails, discloses retained stage path, and sets destination_changed=true.
        let tag2 = crate::browser::transfer::new_stage_tag();
        let stage2 = stage_dir_name(&tag2);
        let dst_clone = dst.0.clone();
        let err2 = match LocalSink::open_with_post_mkdir_hook(
            dst.0.to_str().unwrap(),
            &tag2,
            Box::new(RealRename),
            Some(Box::new(move || {
                std::fs::set_permissions(&dst_clone, std::fs::Permissions::from_mode(0o500))
                    .unwrap();
                Err(BrowserError::other(
                    "simulated post-mkdir failure with locked dst",
                ))
            })),
        ) {
            Err(e) => e,
            Ok(_) => panic!("post-mkdir failure must fail open"),
        };
        std::fs::set_permissions(&dst.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(
            dst.0.join(&stage2).exists(),
            "stage2 was retained because parent was locked 0500"
        );
        assert_eq!(
            err2.destination_changed,
            Some(true),
            "retained stage must mark destination_changed=true: {err2:?}"
        );
        assert!(
            err2.message.contains(&stage2),
            "error must disclose retained stage path: {err2:?}"
        );
    }

    /// Audit Bug #13: `total_size_cancellable` and `stream_names`/`walk_at`
    /// check EVERY descended directory against `dst_id` and `stage_id` so a
    /// mid-tree APFS firmlink or Linux bind mount pointing at `dst_dir` (or
    /// the staging folder) aborts immediately with `"Can't copy a folder into
    /// itself"` instead of recursing to `MAX_DEPTH`.
    #[tokio::test]
    async fn audit_bug13_local_walk_and_size_abort_on_mid_tree_dst_or_stage_id() {
        use std::os::unix::fs::MetadataExt;

        let root = TmpDir::new("bug13-selfcopy");
        let src_tree = root.0.join("top/mid/target");
        std::fs::create_dir_all(&src_tree).unwrap();
        std::fs::write(src_tree.join("inside.txt"), b"payload").unwrap();
        let target_meta = std::fs::metadata(&src_tree).unwrap();
        let target_id = (target_meta.dev(), target_meta.ino());

        // 1. `total_size_cancellable` aborts when a mid-tree directory matches dst_id.
        let cancel_flag = std::sync::atomic::AtomicBool::new(false);
        let err_size = total_size_cancellable(
            root.0.to_str().unwrap(),
            &["top".to_string()],
            &cancel_flag,
            &[target_id],
        )
        .expect_err("total_size_cancellable must abort on mid-tree dst_id match");
        assert!(
            err_size.message.contains("into itself"),
            "unexpected error: {err_size:?}"
        );
        assert_eq!(err_size.destination_changed, Some(false));

        // 2. `stream_names` / `walk_at` aborts when a mid-tree directory matches
        //    `dst_id` OR the created `LocalSink::stage_id()`.
        let dst = TmpDir::new("bug13-dst");
        let tag = crate::browser::transfer::new_stage_tag();
        let mut sink = LocalSink::open(dst.0.to_str().unwrap(), &tag).unwrap();
        let stage_id = sink.stage_id().expect("stage_id available");
        let mut prog = ProgressReporter::new(0, Arc::new(|_, _, _| {}));
        let err_walk = stream_names(
            root.0.to_str().unwrap(),
            &["top".to_string()],
            &mut sink,
            &mut prog,
            &CancellationToken::new(),
            &[target_id, stage_id],
        )
        .await
        .expect_err("walk_at must abort on mid-tree forbidden dir id");
        assert!(
            err_walk.message.contains("into itself"),
            "unexpected walk error: {err_walk:?}"
        );
        sink.remove().await.unwrap();

        // 3. Also test stage_id match directly (simulating the newly created
        //    stage directory appearing inside a walked source tree).
        let tag2 = crate::browser::transfer::new_stage_tag();
        let mut sink2 = LocalSink::open(dst.0.to_str().unwrap(), &tag2).unwrap();
        let stage_id2 = sink2.stage_id().expect("stage_id2 available");
        let mut prog2 = ProgressReporter::new(0, Arc::new(|_, _, _| {}));
        let err_stage = stream_names(
            dst.0.parent().unwrap().to_str().unwrap(),
            &[dst.0.file_name().unwrap().to_string_lossy().into_owned()],
            &mut sink2,
            &mut prog2,
            &CancellationToken::new(),
            &[stage_id2],
        )
        .await
        .expect_err("walk_at must abort when encountering stage_id");
        assert!(
            err_stage.message.contains("into itself"),
            "unexpected stage_id error: {err_stage:?}"
        );
        sink2.remove().await.unwrap();
    }

    #[tokio::test]
    async fn resumable_local_sink_reuses_verified_stage_and_verifies_prefix_sha256() {
        let root = TmpDir::new("resumable-local");
        let dst = root.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let tag = crate::browser::transfer::new_stage_tag();
        let txid = crate::browser::transfer::resumable_txid("job-local-resume", &tag);
        let full_payload = b"hello-prefix-payload-and-tail-bytes!".to_vec();
        let split = 12usize;
        let prefix_sha = crate::browser::transfer::sha256_hex(&full_payload[..split]);
        let full_sha = crate::browser::transfer::sha256_hex(&full_payload);

        // Attempt 1: create resumable stage, write partial prefix, preserve stage on disconnect.
        let mut sink1 = LocalSink::open_resumable(dst.to_str().unwrap(), &tag, &txid)
            .expect("open_resumable fresh");
        assert!(!sink1.reopened_existing_stage());
        assert!(sink1.supports_resume());
        let meta = FileMeta {
            size: full_payload.len() as u64,
            mode: 0o644,
            mtime: 1_700_000_123,
        };
        sink1.file_begin("big.bin", &meta).await.unwrap();
        sink1.file_chunk(&full_payload[..split]).await.unwrap();
        sink1.disconnect_preserve_stage().await.unwrap();
        drop(sink1);

        let stage_dir = dst.join(stage_dir_name(&tag));
        assert!(
            stage_dir.is_dir(),
            "stage must survive disconnect_preserve_stage"
        );
        assert!(stage_dir.join(TXID_MARKER_NAME).is_file());

        // Wrong txid MUST be refused without deleting the stage.
        let wrong_txid = crate::browser::transfer::resumable_txid("other-job", &tag);
        assert!(
            LocalSink::open_resumable(dst.to_str().unwrap(), &tag, &wrong_txid).is_err(),
            "mismatched txid must be rejected"
        );
        assert!(stage_dir.is_dir(), "refused reopen must not delete stage");

        // Reopen with matching txid -> prefix mismatch MUST return AGENT_RC_RESUME_MISMATCH.
        let mut sink2 = LocalSink::open_resumable(dst.to_str().unwrap(), &tag, &txid)
            .expect("reopen matching txid");
        assert!(sink2.reopened_existing_stage());
        let bad_prefix = "0".repeat(64);
        let err_mismatch = sink2
            .file_resume_begin("big.bin", &meta, split as u64, &bad_prefix)
            .await
            .expect_err("wrong prefix SHA-256 must fail");
        assert_eq!(err_mismatch.agent_rc, Some(AGENT_RC_RESUME_MISMATCH));

        // Now resume with exact matching prefix SHA-256, append remaining bytes, verify full SHA-256, place!
        sink2
            .file_resume_begin("big.bin", &meta, split as u64, &prefix_sha)
            .await
            .expect("matching prefix SHA-256 must resume");
        sink2.file_chunk(&full_payload[split..]).await.unwrap();
        sink2
            .file_end_verified(meta.mode, meta.mtime, Some(&full_sha))
            .await
            .expect("end-to-end SHA-256 must verify");
        let (conflicts, errors) = sink2
            .place_selective(&["big.bin".into()], false, None, &CancellationToken::new())
            .await
            .unwrap();
        assert!(conflicts.is_empty() && errors.is_empty());
        sink2.remove().await.unwrap();

        assert_eq!(std::fs::read(dst.join("big.bin")).unwrap(), full_payload);
        assert!(
            !dst.join(TXID_MARKER_NAME).exists(),
            ".tailfiles-txid must never be placed into destination"
        );
        assert!(stage_leftovers(&dst).is_empty());
    }

    #[tokio::test]
    async fn local_sink_end_to_end_sha256_corruption_rejected_and_unlinked() {
        let root = TmpDir::new("sha256-corrupt");
        let dst = root.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let tag = crate::browser::transfer::new_stage_tag();
        let mut sink = LocalSink::open(dst.to_str().unwrap(), &tag).unwrap();
        let meta = FileMeta {
            size: 11,
            mode: 0o644,
            mtime: 1_700_000_000,
        };
        sink.file_begin("corrupt.bin", &meta).await.unwrap();
        sink.file_chunk(b"good-bytes!").await.unwrap();
        let wrong_sha = "f".repeat(64);
        let err = sink
            .file_end_verified(meta.mode, meta.mtime, Some(&wrong_sha))
            .await
            .expect_err("corrupted SHA-256 must be rejected before fsync/placement");
        assert_eq!(err.agent_rc, Some(AGENT_RC_CHECKSUM_MISMATCH));
        assert!(err.message.contains("SHA-256 checksum mismatch"));
        assert!(
            !dst.join(stage_dir_name(&tag)).join("corrupt.bin").exists(),
            "corrupted staged file must be unlinked immediately"
        );
        sink.remove().await.unwrap();
    }

    #[tokio::test]
    async fn local_sink_fsync_and_close_propagate_eio_and_enospc() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct FaultSyncClose {
            fsync_errno: Option<i32>,
            close_errno: Option<i32>,
            fsync_called: AtomicBool,
            close_called: AtomicBool,
        }
        impl FileSyncClose for FaultSyncClose {
            fn fsync(&self, fd: RawFd) -> std::io::Result<()> {
                self.fsync_called.store(true, Ordering::SeqCst);
                if let Some(code) = self.fsync_errno {
                    return Err(std::io::Error::from_raw_os_error(code));
                }
                RealSyncClose.fsync(fd)
            }
            fn close(&self, fd: RawFd) -> std::io::Result<()> {
                self.close_called.store(true, Ordering::SeqCst);
                let _ = RealSyncClose.close(fd);
                if let Some(code) = self.close_errno {
                    return Err(std::io::Error::from_raw_os_error(code));
                }
                Ok(())
            }
        }

        let root = TmpDir::new("fsync-close-err");
        let dst = root.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();

        // 1. fsync EIO propagates AND close is still called (no fd leak).
        let fault1 = Arc::new(FaultSyncClose {
            fsync_errno: Some(libc::EIO),
            close_errno: None,
            fsync_called: AtomicBool::new(false),
            close_called: AtomicBool::new(false),
        });
        let mut sink1 = LocalSink::open_with_sync_close(
            dst.to_str().unwrap(),
            &crate::browser::transfer::new_stage_tag(),
            fault1.clone(),
        )
        .unwrap();
        let meta = FileMeta {
            size: 4,
            mode: 0o644,
            mtime: 0,
        };
        sink1.file_begin("a.bin", &meta).await.unwrap();
        sink1.file_chunk(b"test").await.unwrap();
        let err1 = sink1
            .file_end(0o644, 0)
            .await
            .expect_err("fsync EIO must propagate");
        assert!(err1.message.contains("fsyncing"), "{err1:?}");
        assert!(fault1.fsync_called.load(Ordering::SeqCst));
        assert!(fault1.close_called.load(Ordering::SeqCst));
        sink1.remove().await.unwrap();

        // 2. close ENOSPC propagates instead of being silently dropped!
        let fault2 = Arc::new(FaultSyncClose {
            fsync_errno: None,
            close_errno: Some(libc::ENOSPC),
            fsync_called: AtomicBool::new(false),
            close_called: AtomicBool::new(false),
        });
        let mut sink2 = LocalSink::open_with_sync_close(
            dst.to_str().unwrap(),
            &crate::browser::transfer::new_stage_tag(),
            fault2.clone(),
        )
        .unwrap();
        sink2.file_begin("b.bin", &meta).await.unwrap();
        sink2.file_chunk(b"test").await.unwrap();
        let err2 = sink2
            .file_end(0o644, 0)
            .await
            .expect_err("close ENOSPC must propagate");
        assert!(err2.message.contains("closing"), "{err2:?}");
        assert!(fault2.fsync_called.load(Ordering::SeqCst));
        assert!(fault2.close_called.load(Ordering::SeqCst));
        sink2.remove().await.unwrap();
    }

    #[tokio::test]
    async fn local_torn_read_size_and_mtime_drift_rejected() {
        struct MutatingSink {
            mutate_path: PathBuf,
            change_size: bool,
            mutated: bool,
        }
        #[async_trait]
        impl CopySink for MutatingSink {
            async fn dir_begin(&mut self, _: &str, _: u32, _: i64) -> Result<(), BrowserError> {
                Ok(())
            }
            async fn dir_end(&mut self) -> Result<(), BrowserError> {
                Ok(())
            }
            async fn file_begin(&mut self, _: &str, _: &FileMeta) -> Result<(), BrowserError> {
                Ok(())
            }
            async fn file_chunk(&mut self, _data: &[u8]) -> Result<(), BrowserError> {
                if !self.mutated {
                    self.mutated = true;
                    if self.change_size {
                        use std::io::Write as _;
                        let mut f = std::fs::OpenOptions::new()
                            .append(true)
                            .open(&self.mutate_path)
                            .unwrap();
                        f.write_all(b"EXTRA").unwrap();
                    } else {
                        set_mtime(&self.mutate_path, 1_700_999_999);
                    }
                }
                Ok(())
            }
            async fn file_end(&mut self, _: u32, _: i64) -> Result<(), BrowserError> {
                panic!("file_end must never run after torn-read detection")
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

        let root = TmpDir::new("torn-read");
        let src_file = root.path().join("growing.bin");
        std::fs::write(&src_file, b"initial-content").unwrap();
        set_mtime(&src_file, 1_700_000_000);

        // 1. Growing file during stream -> rejected!
        let mut sink_grow = MutatingSink {
            mutate_path: src_file.clone(),
            change_size: true,
            mutated: false,
        };
        let mut prog = ProgressReporter::new(15, Arc::new(|_, _, _| {}));
        let err_grow = stream_names(
            root.path().to_str().unwrap(),
            &["growing.bin".into()],
            &mut sink_grow,
            &mut prog,
            &CancellationToken::new(),
            &[],
        )
        .await
        .expect_err("growing file must trigger torn-read rejection");
        assert!(
            err_grow
                .message
                .contains("Source file modified during transfer"),
            "unexpected error: {err_grow:?}"
        );

        // 2. Same-size mtime drift during stream -> rejected!
        std::fs::write(&src_file, b"initial-content").unwrap();
        set_mtime(&src_file, 1_700_000_000);
        let mut sink_mtime = MutatingSink {
            mutate_path: src_file.clone(),
            change_size: false,
            mutated: false,
        };
        let mut prog2 = ProgressReporter::new(15, Arc::new(|_, _, _| {}));
        let err_mtime = stream_names(
            root.path().to_str().unwrap(),
            &["growing.bin".into()],
            &mut sink_mtime,
            &mut prog2,
            &CancellationToken::new(),
            &[],
        )
        .await
        .expect_err("mtime drift must trigger torn-read rejection");
        assert!(
            err_mtime
                .message
                .contains("Source file modified during transfer"),
            "unexpected error: {err_mtime:?}"
        );
    }

    #[tokio::test]
    async fn local_per_file_fault_isolation_copies_readable_files_and_records_failures() {
        use std::os::unix::fs::PermissionsExt;

        let root = TmpDir::new("fault-isolate-local");
        let src = root.path().join("src");
        let dst = root.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("good.txt"), b"healthy-data").unwrap();
        let denied_path = src.join("secret.txt");
        std::fs::write(&denied_path, b"unreadable").unwrap();
        std::fs::set_permissions(&denied_path, std::fs::Permissions::from_mode(0o000)).unwrap();

        let is_root = unsafe { libc::geteuid() } == 0;
        let mut names = vec!["good.txt".to_string(), "missing.txt".to_string()];
        if !is_root {
            names.push("secret.txt".to_string());
        }

        let req = crate::browser::CopyRequest {
            src_target: "local".into(),
            src_user: None,
            src_dir: src.to_str().unwrap().into(),
            dst_target: "local".into(),
            dst_user: None,
            dst_dir: dst.to_str().unwrap().into(),
            names,
            replace: false,
            replace_names: None,
        };
        let cfg = crate::browser::transfer::CopyResumeConfig {
            job_id: "job-isolate-1".into(),
            stage_tag: None,
            state_db: None,
            isolate_file_errors: true,
        };
        let outcome = crate::browser::transfer::run_copy_resumable(
            &req,
            &crate::browser::transfer::Side::Local,
            &crate::browser::transfer::Side::Local,
            CancellationToken::new(),
            Arc::new(|_, _, _| {}),
            Some(cfg),
        )
        .await
        .expect("batch must succeed with isolated failures");

        // Restore permissions so TmpDir cleanup removes secret.txt cleanly.
        let _ = std::fs::set_permissions(&denied_path, std::fs::Permissions::from_mode(0o644));

        assert_eq!(
            std::fs::read(dst.join("good.txt")).unwrap(),
            b"healthy-data"
        );
        assert_eq!(outcome.verified.as_deref(), Some("end_to_end"));
        assert!(
            outcome
                .failed_items
                .iter()
                .any(|f| f.rel_path == "missing.txt" && f.kind == ErrorKind::Notfound),
            "missing.txt must be isolated: {:?}",
            outcome.failed_items
        );
        if !is_root {
            assert!(
                outcome
                    .failed_items
                    .iter()
                    .any(|f| f.rel_path == "secret.txt" && f.kind == ErrorKind::Denied),
                "secret.txt must be isolated: {:?}",
                outcome.failed_items
            );
        }
    }
}
