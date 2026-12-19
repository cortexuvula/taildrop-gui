use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Host header used in all raw HTTP requests to the Tailscale localapi.
/// Tailscale's daemon expects this exact value.
const LOCALAPI_HOST: &str = "local-tailscaled.sock";

/// Error type for socket/pipe operations that distinguishes "transport
/// unavailable" (socket/pipe missing — safe to fall back to CLI) from
/// "transport connected but request failed" (HTTP error — must propagate).
/// Used by macOS `try_socket_get`/`try_socket_get_to_file` and Windows
/// `try_pipe_get`, and consumed by `get_incoming_files`/`accept_file` to
/// decide whether the CLI fallback is appropriate.
#[derive(Debug)]
#[allow(dead_code)] // Only used on macOS/Windows; Linux uses hyper directly
pub(crate) enum SocketGetError {
    /// `UnixStream::connect` / pipe open failed — the socket/pipe is missing
    /// or inaccessible. Falling back to the CLI is the intended behaviour.
    Connect(String),
    /// The socket/pipe connected but the HTTP request/response failed (HTTP
    /// error status, transport failure mid-response, malformed headers, disk
    /// write error, …). Must be propagated, not swallowed.
    Other(String),
}

// --- Tailscale API Types ---

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TailscaleStatus {
    #[serde(rename = "BackendState")]
    pub backend_state: Option<String>,
    #[serde(rename = "AuthURL")]
    pub auth_url: Option<String>,
    #[serde(rename = "Health")]
    pub health: Option<Vec<String>>,
    #[serde(rename = "Self")]
    pub self_node: Option<PeerStatus>,
    #[serde(rename = "Peer")]
    pub peer: Option<HashMap<String, PeerStatus>>,
}

/// Validate Tailscale daemon `BackendState` before publishing discovery
/// results (Holistic Finding #9). Returns `Ok(())` only when the daemon is
/// actively `"Running"`, otherwise returns an actionable error preserving
/// state, login URL, and health details.
pub(crate) fn validate_backend_state(
    backend_state: Option<&str>,
    auth_url: Option<&str>,
    health: Option<&[String]>,
) -> Result<(), String> {
    let state = backend_state.map(str::trim).filter(|s| !s.is_empty());
    match state {
        Some("Running") => Ok(()),
        other => {
            let state_label = other.unwrap_or("Unknown");
            let mut msg = match state_label {
                "NeedsLogin" => {
                    "Tailscale is signed out (NeedsLogin) — sign in to Tailscale to transfer files"
                        .to_string()
                }
                "NeedsMachineAuth" => {
                    "Tailscale is awaiting admin approval (NeedsMachineAuth)".to_string()
                }
                "Stopped" => "Tailscale is stopped — start Tailscale to connect".to_string(),
                "Starting" => "Tailscale is still starting — try again in a moment".to_string(),
                "NoState" => {
                    "Tailscale is not initialized (NoState) — start or sign in to Tailscale"
                        .to_string()
                }
                _ => format!("Tailscale is not running (state: {state_label})"),
            };
            if let Some(url) = auth_url.map(str::trim).filter(|s| !s.is_empty()) {
                msg.push_str(&format!(" — auth URL: {url}"));
            }
            if let Some(h) = health
                .and_then(|list| list.iter().find(|s| !s.trim().is_empty()))
                .map(|s| s.trim())
            {
                msg.push_str(&format!(" ({h})"));
            }
            Err(msg)
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct PeerStatus {
    #[serde(rename = "ID")]
    pub id: Option<String>,
    pub public_key: Option<String>,
    pub host_name: Option<String>,
    #[serde(rename = "DNSName")]
    pub dns_name: Option<String>,
    #[serde(rename = "OS")]
    pub os: Option<String>,
    #[serde(rename = "TailscaleIPs")]
    pub tailscale_ips: Option<Vec<String>>,
    pub online: Option<bool>,
    pub exit_node_option: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Peer {
    pub id: String,
    pub public_key: String,
    pub hostname: String,
    pub dns_name: String,
    pub display_name: String,
    pub machine_name: String,
    pub os: String,
    pub ips: Vec<String>,
    pub online: bool,
    pub is_self: bool,
    pub is_exit_node: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IncomingFile {
    #[serde(alias = "Name")]
    pub name: String,
    #[serde(alias = "Size")]
    pub size: u64,
    /// Peer that sent the file, when the Tailscale localapi exposes it.
    /// Accepts both camelCase (`peerName`) and PascalCase (`PeerName`).
    #[serde(default, alias = "PeerName")]
    pub peer_name: Option<String>,
    /// Explicit landing identity assigned when the CLI fallback already
    /// drained and landed this file (Holistic Finding #4). Absent for live
    /// daemon-listed inbox items.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub landing_id: Option<String>,
}

/// Structured receive error carrying an optional preserved staging directory
/// path so failure receipts never rely on parsing apostrophe-delimited human
/// strings (Holistic Finding #10).
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // Used on CLI-fallback platforms & tests
pub(crate) struct AcceptError {
    pub message: String,
    pub staging_path: Option<String>,
}

#[allow(dead_code)]
impl AcceptError {
    pub(crate) fn inbox(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            staging_path: None,
        }
    }

    pub(crate) fn with_staging(message: impl Into<String>, staging: &std::path::Path) -> Self {
        Self {
            message: message.into(),
            staging_path: Some(staging.to_string_lossy().into_owned()),
        }
    }

    pub(crate) fn recovery(&self) -> crate::receipts::Recovery {
        crate::receipts::ReceiptStore::recovery_from_staging(self.staging_path.as_deref())
    }
}

// ============================================================
// Shared accept_file helper for CLI-based platforms (macOS/Windows)
// ============================================================

/// Single shared inbox-drain lock across CLI accepts, background CLI receive,
/// and catch-up drains (Audit Bug #7). `tailscale file get` drains the WHOLE
/// daemon inbox, so per-filename locks allow two concurrent accepts of
/// different names (or background drain + accept) to race and cause false
/// "did not appear" errors before collateral receipts are published.
#[allow(dead_code)] // Used by CLI receive/accept helpers and tests
fn cli_inbox_drain_lock() -> &'static std::sync::Mutex<()> {
    static LOCK: std::sync::LazyLock<std::sync::Mutex<()>> =
        std::sync::LazyLock::new(|| std::sync::Mutex::new(()));
    &LOCK
}

/// Maximum response body accepted from LocalAPI control/listing endpoints
/// (status, file list, DELETE). Prevents unbounded memory growth if a
/// misbehaving daemon streams indefinitely (Finding #14).
#[allow(dead_code)]
const MAX_LOCALAPI_BODY_BYTES: usize = 16 * 1024 * 1024;

/// Default per-request deadline for LocalAPI status/listing/DELETE endpoints
/// (Finding #14).
#[allow(dead_code)]
const LOCALAPI_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Returns true only when `path` has no directory entry at all — including
/// dangling symlinks (Finding #15). `Path::exists()` follows symlinks and
/// reports `false` for a dangling symlink, while `create_new` fails with
/// `AlreadyExists`, which previously caused an infinite reservation loop.
fn path_slot_is_free(path: &std::path::Path) -> bool {
    matches!(
        std::fs::symlink_metadata(path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound
    )
}

/// Maximum byte length of a single filename component on POSIX/NTFS filesystems.
const MAX_FILENAME_BYTES: usize = 255;
/// Maximum byte length preserved for an extension when shortening collision names.
const MAX_COLLISION_EXT_BYTES: usize = 64;

/// Truncate `s` to at most `max_bytes` UTF-8 bytes without splitting a scalar value.
fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Returns true if `stem` (case-insensitive, after trimming trailing spaces)
/// is a reserved Windows DOS device name (`CON`, `PRN`, `AUX`, `NUL`,
/// `COM1`-`COM9`, `LPT1`-`LPT9`).
#[cfg_attr(not(windows), allow(dead_code))]
fn is_windows_reserved_device_stem(stem: &str) -> bool {
    let trimmed = stem.trim_end_matches(' ');
    let upper = trimmed.to_ascii_uppercase();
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

/// Sanitize a single filename component for Windows filesystems:
/// - Replaces Windows-illegal characters (`< > : " / \ | ? *`) and ASCII
///   control chars (`<= 0x1F`) with `_` so Unix-sent NTFS Alternate Data Stream
///   names (`a.txt:evil.exe`) or illegal chars never create hazardous entries.
/// - Strips trailing spaces and dots (Win32 mangles or rejects them).
/// - Prefixes reserved DOS device names (`CON`, `NUL.txt`, `CON .txt`, etc.)
///   with `_`.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn sanitize_windows_filename(raw: &str) -> String {
    let mut sanitized: String = raw
        .chars()
        .map(|c| {
            if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
                || (c as u32) <= 0x1F
            {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = sanitized.trim_end_matches([' ', '.']).to_string();
    sanitized = if trimmed.is_empty() {
        "file".to_string()
    } else {
        trimmed
    };
    let stem = sanitized.split('.').next().unwrap_or(&sanitized);
    if is_windows_reserved_device_stem(stem) {
        sanitized.insert(0, '_');
    }
    sanitized
}

/// Normalize an incoming filename into a safe single-component local disk name.
fn safe_disk_filename(name: &str) -> String {
    let base = name
        .rsplit(['/', '\\'])
        .find(|s| !s.is_empty())
        .unwrap_or("file");
    let base = if base == "." || base == ".." {
        "file"
    } else {
        base
    };
    #[cfg(windows)]
    {
        sanitize_windows_filename(base)
    }
    #[cfg(not(windows))]
    {
        base.to_string()
    }
}

/// Deterministic candidate path for suffix attempt `attempt` (0 = original name,
/// 1..1000 = `stem (n).ext`, >= 1000 = unique timestamp tag), bounded to
/// [`MAX_FILENAME_BYTES`] UTF-8 bytes so valid 255-byte filenames never fail
/// with `ENAMETOOLONG` on collision (Audit Bug #11), and sanitized for Windows
/// illegal/ADS/reserved names on Windows.
fn candidate_save_path(dir: &std::path::Path, name: &str, attempt: u32) -> std::path::PathBuf {
    let safe = safe_disk_filename(name);
    let name = safe.as_str();
    if attempt == 0 && name.len() <= MAX_FILENAME_BYTES {
        return dir.join(name);
    }
    let stem = std::path::Path::new(name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(name);
    let ext = std::path::Path::new(name)
        .extension()
        .and_then(|s| s.to_str())
        .filter(|e| !e.is_empty() && e.len() <= MAX_COLLISION_EXT_BYTES);

    let dot_ext = ext.map(|e| format!(".{}", e)).unwrap_or_default();
    let suffix = if attempt == 0 {
        String::new()
    } else if attempt < 1000 {
        format!(" ({})", attempt)
    } else {
        format!("-{:016x}", timestamp_tag())
    };
    let overhead = suffix.len() + dot_ext.len();
    let stem_budget = MAX_FILENAME_BYTES.saturating_sub(overhead);
    let trimmed_stem = truncate_utf8_bytes(stem, stem_budget);
    let final_stem = if trimmed_stem.is_empty() {
        truncate_utf8_bytes("file", stem_budget)
    } else {
        trimmed_stem
    };
    let candidate_name = format!("{}{}{}", final_stem, suffix, dot_ext);
    #[cfg(windows)]
    let candidate_name = sanitize_windows_filename(&candidate_name);
    dir.join(candidate_name)
}

/// Reserve a unique output path in `dir` with an exclusive create (`O_EXCL`),
/// advancing suffix indices monotonically whenever `AlreadyExists` is hit
/// (Finding #15). Treats dangling symlinks as occupied via `symlink_metadata`,
/// so reservation never stalls on an unusable link. The returned file is empty;
/// callers stream content into it and must remove it on failure.
fn reserve_unique_file(
    dir: &std::path::Path,
    name: &str,
) -> Result<(std::fs::File, std::path::PathBuf), String> {
    let mut attempt: u32 = 0;
    loop {
        while attempt < 1000 && !path_slot_is_free(&candidate_save_path(dir, name, attempt)) {
            attempt += 1;
        }
        let candidate = candidate_save_path(dir, name, attempt);
        match std::fs::File::create_new(&candidate) {
            Ok(file) => return Ok((file, candidate)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                attempt = attempt.saturating_add(1);
            }
            Err(e) => {
                return Err(format!(
                    "Failed to create file '{}': {}",
                    candidate.display(),
                    e
                ))
            }
        }
    }
}

/// Whether a Unix directory `fsync` error simply indicates that the filesystem
/// (e.g. SMB, FUSE, exFAT, vfat) does not support syncing directory descriptors.
#[cfg(unix)]
fn is_unsupported_dir_sync_error(e: &std::io::Error) -> bool {
    let raw = e.raw_os_error();
    raw == Some(libc::EINVAL)
        || raw == Some(libc::EOPNOTSUPP)
        || raw == Some(libc::ENOTSUP)
        || e.kind() == std::io::ErrorKind::Unsupported
}

/// Sync the parent directory on Unix so an atomic rename is durable across
/// crashes (Finding #1 & Audit Bug #1). Ignores `EINVAL`/`EOPNOTSUPP`/`ENOTSUP`
/// with a warning so SMB/FUSE/exFAT/vfat filesystems work cleanly.
#[cfg(unix)]
fn sync_parent_dir(dir: &std::path::Path) -> Result<(), std::io::Error> {
    let dir_file = std::fs::File::open(dir)?;
    match dir_file.sync_all() {
        Ok(()) => Ok(()),
        Err(e) if is_unsupported_dir_sync_error(&e) => {
            log::warn!(
                "Parent directory sync not supported on '{}': {} (continuing)",
                dir.display(),
                e
            );
            Ok(())
        }
        Err(e) => Err(e),
    }
}

/// Sync a regular file's contents and metadata before publishing it.
fn sync_file_path(path: &std::path::Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        let f = std::fs::File::open(path)
            .map_err(|e| format!("Failed to open '{}' for sync: {}", path.display(), e))?;
        f.sync_all()
            .map_err(|e| format!("Failed to sync '{}': {}", path.display(), e))?;
        Ok(())
    }
    #[cfg(windows)]
    {
        match std::fs::OpenOptions::new().write(true).open(path) {
            Ok(f) => f
                .sync_all()
                .map_err(|e| format!("Failed to sync '{}': {}", path.display(), e))?,
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                // On Windows, `FlushFileBuffers` requires `GENERIC_WRITE`, which
                // fails on read-only staged files. Never block recovery of a
                // read-only staged file.
                log::warn!(
                    "Skipping pre-move sync for read-only/unwritable '{}': {}",
                    path.display(),
                    e
                );
            }
            Err(e) => {
                return Err(format!(
                    "Failed to open '{}' for sync: {}",
                    path.display(),
                    e
                ));
            }
        }
        Ok(())
    }
}

/// Distinguishes pre-rename failures (`src` still intact, `dest` still holds
/// only the empty reservation) from post-rename durability failures (`dest`
/// now holds the SOLE copy of the data and MUST NEVER be unlinked).
#[derive(Debug)]
enum PublishError {
    PreRename(std::io::Error),
    #[allow(dead_code)]
    // Constructed on Unix; Windows relies on pre-move sync_all + MOVEFILE_WRITE_THROUGH
    PostRenameSync(std::io::Error),
}

impl PublishError {
    fn is_post_rename(&self) -> bool {
        matches!(self, PublishError::PostRenameSync(_))
    }
}

impl std::fmt::Display for PublishError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PublishError::PreRename(e) => write!(f, "{}", e),
            PublishError::PostRenameSync(e) => {
                write!(f, "post-rename directory sync failed: {}", e)
            }
        }
    }
}

/// Backoff schedule (milliseconds) for retrying Windows `MoveFileExW` on
/// transient Defender/Indexer sharing or lock violations.
#[allow(dead_code)] // Used on Windows and unit tests on all platforms
const WINDOWS_MOVE_RETRY_BACKOFF_MS: [u64; 5] = [50, 100, 200, 400, 500];

/// Whether a Windows OS error code from `MoveFileExW` is a transient sharing or
/// lock violation (`ERROR_SHARING_VIOLATION = 32` or `ERROR_LOCK_VIOLATION = 33`).
#[allow(dead_code)] // Used on Windows and unit tests on all platforms
fn is_windows_transient_move_error(raw_os_error: Option<i32>) -> bool {
    matches!(raw_os_error, Some(32 | 33))
}

/// Retry helper for Windows atomic move operations on `ERROR_SHARING_VIOLATION`
/// (32) and `ERROR_LOCK_VIOLATION` (33) using [`WINDOWS_MOVE_RETRY_BACKOFF_MS`].
#[allow(dead_code)] // Used on Windows and unit tests on all platforms
fn retry_windows_move_with<F, S>(mut op: F, mut sleep_ms: S) -> Result<(), std::io::Error>
where
    F: FnMut() -> Result<(), std::io::Error>,
    S: FnMut(u64),
{
    let mut attempt = 0usize;
    loop {
        match op() {
            Ok(()) => return Ok(()),
            Err(err) => {
                if is_windows_transient_move_error(err.raw_os_error())
                    && attempt < WINDOWS_MOVE_RETRY_BACKOFF_MS.len()
                {
                    let delay_ms = WINDOWS_MOVE_RETRY_BACKOFF_MS[attempt];
                    attempt += 1;
                    log::warn!(
                        "MoveFileExW transient sharing/lock violation ({}), retrying in {}ms ({}/{})",
                        err,
                        delay_ms,
                        attempt,
                        WINDOWS_MOVE_RETRY_BACKOFF_MS.len()
                    );
                    sleep_ms(delay_ms);
                    continue;
                }
                return Err(err);
            }
        }
    }
}

/// Atomically publish `src` onto the exclusively-reserved `dest` path inside
/// `dir` and flush publication durability BEFORE returning `Ok(())`:
/// - Unix: `rename` + `sync_parent_dir(dir)` (ignoring unsupported-fs errors,
///   and tagging any real post-rename sync failure as `PostRenameSync` so
///   callers NEVER unlink `dest` once `src` has been moved into it).
/// - Windows: callers flush `src` with `sync_all()` beforehand, then
///   `MoveFileExW(src, dest, MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)`
///   atomically publishes and flushes without reopening `dest` `.write(true)`
///   (retrying up to 5 times with 50/100/200/400/500ms backoff on transient
///   `ERROR_SHARING_VIOLATION` / `ERROR_LOCK_VIOLATION` from AV/Indexer).
fn publish_file_durable_sync(
    src: &std::path::Path,
    dest: &std::path::Path,
    dir: &std::path::Path,
) -> Result<(), PublishError> {
    #[cfg(unix)]
    {
        std::fs::rename(src, dest).map_err(PublishError::PreRename)?;
        sync_parent_dir(dir).map_err(PublishError::PostRenameSync)?;
        Ok(())
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
        const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
        #[link(name = "kernel32")]
        extern "system" {
            fn MoveFileExW(
                lpExistingFileName: *const u16,
                lpNewFileName: *const u16,
                dwFlags: u32,
            ) -> i32;
        }
        let _ = dir;
        let src_w: Vec<u16> = src
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let dst_w: Vec<u16> = dest
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        retry_windows_move_with(
            || {
                let ok = unsafe {
                    MoveFileExW(
                        src_w.as_ptr(),
                        dst_w.as_ptr(),
                        MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
                    )
                };
                if ok == 0 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            },
            |delay_ms| std::thread::sleep(std::time::Duration::from_millis(delay_ms)),
        )
        .map_err(PublishError::PreRename)
    }
}

/// Whether an I/O error means "rename across filesystems" (EXDEV on Unix,
/// ERROR_NOT_SAME_DEVICE on Windows) and needs the copy fallback.
#[cfg(unix)]
fn is_cross_device(e: &std::io::Error) -> bool {
    e.raw_os_error() == Some(18) // EXDEV
}

#[cfg(windows)]
fn is_cross_device(e: &std::io::Error) -> bool {
    e.raw_os_error() == Some(17) // ERROR_NOT_SAME_DEVICE
}

/// Move `src` into `dir` under `name`, NEVER overwriting an existing file.
/// Delegates to [`move_file_into_dir_cancellable`] with no cancellation flag.
fn move_file_into_dir(
    src: &std::path::Path,
    dir: &std::path::Path,
    name: &str,
) -> Result<std::path::PathBuf, String> {
    move_file_into_dir_cancellable(src, dir, name, None)
}

/// Cancellation-aware variant of [`move_file_into_dir`] (Finding #12 & Audit
/// Bug #1). Syncs `src` before same-FS rename, checks `cancel` before reserving
/// and on every 64 KiB chunk of cross-device fallback copies, and NEVER unlinks
/// `dest` if rename already succeeded and only post-rename sync failed.
fn move_file_into_dir_cancellable(
    src: &std::path::Path,
    dir: &std::path::Path,
    name: &str,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<std::path::PathBuf, String> {
    use std::io::Write;
    use std::sync::atomic::Ordering;

    let is_cancelled = || cancel.is_some_and(|c| c.load(Ordering::Acquire));
    if is_cancelled() {
        return Err("accept_file cancelled".to_string());
    }
    sync_file_path(src)?;
    let (placeholder, dest) = reserve_unique_file(dir, name)?;
    // Windows cannot replace an open file — close our reservation first.
    // The name stays reserved on disk until the rename replaces it.
    drop(placeholder);
    if is_cancelled() {
        let _ = std::fs::remove_file(&dest);
        return Err("accept_file cancelled".to_string());
    }
    match publish_file_durable_sync(src, &dest, dir) {
        Ok(()) => Ok(dest),
        Err(PublishError::PreRename(e)) if is_cross_device(&e) => {
            // EXDEV fallback: copy into an exclusively-created temp file in
            // `dir` (same filesystem, so the final rename is atomic), then
            // durably publish it onto the reservation path. `dest` is never
            // re-opened by pathname before publish.
            let tmp = dir.join(format!(".taildrop-move-{}", timestamp_tag()));
            let copy_result: Result<(), (bool, String)> = (|| {
                let mut input = std::fs::File::open(src)
                    .map_err(|e| (false, format!("Failed to read '{}': {}", src.display(), e)))?;
                let mut output = std::fs::File::create_new(&tmp).map_err(|e| {
                    (
                        false,
                        format!("Failed to create '{}': {}", tmp.display(), e),
                    )
                })?;
                let mut buf = [0u8; 64 * 1024];
                loop {
                    if is_cancelled() {
                        return Err((false, "accept_file cancelled".to_string()));
                    }
                    let n = read_retry_eintr(&mut input, &mut buf).map_err(|e| {
                        (false, format!("Failed to copy '{}': {}", src.display(), e))
                    })?;
                    if n == 0 {
                        break;
                    }
                    output.write_all(&buf[..n]).map_err(|e| {
                        (false, format!("Failed to copy '{}': {}", src.display(), e))
                    })?;
                }
                output
                    .sync_all()
                    .map_err(|e| (false, format!("Failed to flush '{}': {}", tmp.display(), e)))?;
                drop(output); // Windows cannot move a file that is still open
                if is_cancelled() {
                    return Err((false, "accept_file cancelled".to_string()));
                }
                publish_file_durable_sync(&tmp, &dest, dir).map_err(|e| {
                    (
                        e.is_post_rename(),
                        format!(
                            "Failed to durably publish '{}' to '{}': {}",
                            tmp.display(),
                            dest.display(),
                            e
                        ),
                    )
                })?;
                Ok(())
            })();
            match copy_result {
                Ok(()) => {
                    if let Err(e) = std::fs::remove_file(src) {
                        log::warn!(
                            "Copied '{}' to '{}' but failed to remove the source: {}",
                            src.display(),
                            dest.display(),
                            e
                        );
                    }
                    Ok(dest)
                }
                Err((post_rename, err)) => {
                    if !post_rename {
                        if let Err(e) = std::fs::remove_file(&tmp) {
                            log::warn!(
                                "Failed to remove temp file '{}' after copy failure: {}",
                                tmp.display(),
                                e
                            );
                        }
                        if let Err(e) = std::fs::remove_file(&dest) {
                            log::warn!(
                                "Failed to remove reservation '{}' after copy failure: {}",
                                dest.display(),
                                e
                            );
                        }
                    } else {
                        log::warn!(
                            "Preserving '{}' after post-rename directory sync failure: {}",
                            dest.display(),
                            err
                        );
                    }
                    Err(err)
                }
            }
        }
        Err(PublishError::PreRename(e)) => {
            let _ = std::fs::remove_file(&dest);
            Err(format!(
                "Failed to move '{}' into '{}': {}",
                name,
                dir.display(),
                e
            ))
        }
        Err(PublishError::PostRenameSync(e)) => {
            // `src` was already atomically moved onto `dest` — `dest` is now
            // the sole copy of the user's bytes and MUST NOT be unlinked.
            log::warn!(
                "Moved '{}' to '{}' but post-rename directory sync failed (file preserved): {}",
                name,
                dest.display(),
                e
            );
            Err(format!(
                "Moved '{}' to '{}', but failed to sync directory (file preserved at '{}'): {}",
                name,
                dest.display(),
                dest.display(),
                e
            ))
        }
    }
}

/// Shared accept_file logic for CLI-based platforms.
///
/// `run_get` executes the platform-specific `tailscale file get` command with
/// the given target directory and must return only after the CLI finished.
/// Sanitizes `name` to prevent path traversal attacks.
///
/// The CLI cannot fetch a single named file — it drains every pending inbox
/// entry into the target directory. To keep that from ever touching the
/// user's save directory directly (where `--conflict` handling and half-
/// finished downloads could clobber existing files), the download runs into a
/// private staging directory first; every drained file is then moved into the
/// save dir with exclusive-create semantics, and the exact path the requested
/// file landed at is returned.
#[allow(dead_code)] // Only used on macOS/Windows
fn accept_file_with_getter(
    name: &str,
    save_dir: &str,
    run_get: impl FnOnce(&std::path::Path) -> Result<(), String>,
) -> Result<String, String> {
    accept_file_inner(name, save_dir, run_get, false)
}

/// TD05-A: acknowledgement fast path. Checks whether this exact file was
/// already received and recorded at its actual collision-resolved landing
/// BEFORE invoking the CLI — acknowledging must not re-drain the inbox
/// (which would consume pending files the user hasn't acted on). Only when
/// no recorded landing matches does the caller fall through to a real
/// accept.
#[allow(dead_code)] // Only used on macOS/Windows
fn acknowledge_already_received(
    name: &str,
    save_dir: &str,
    receive_id: Option<&str>,
    landing_id: Option<&str>,
) -> Option<String> {
    let safe_name = std::path::Path::new(name)
        .file_name()
        .and_then(|n| n.to_str())?;
    let path_str = crate::receipts::ReceiptStore::saved_landing_to_ack(
        safe_name,
        std::path::Path::new(save_dir),
        receive_id,
        landing_id,
    )?;
    if let Some(rid) = receive_id {
        crate::receipts::ReceiptStore::attach_receive_id_to_saved_landing(
            safe_name, &path_str, rid, landing_id,
        );
    }
    Some(path_str)
}

#[allow(dead_code)] // Only used on macOS/Windows & tests
fn accept_file_inner(
    name: &str,
    save_dir: &str,
    run_get: impl FnOnce(&std::path::Path) -> Result<(), String>,
    retain_staging_for_salvage: bool,
) -> Result<String, String> {
    accept_file_inner_with_id(name, save_dir, run_get, retain_staging_for_salvage, None)
}

#[allow(dead_code)] // Only used on macOS/Windows & tests
fn accept_file_inner_with_id(
    name: &str,
    save_dir: &str,
    run_get: impl FnOnce(&std::path::Path) -> Result<(), String>,
    retain_staging_for_salvage: bool,
    receive_id: Option<&str>,
) -> Result<String, String> {
    accept_file_inner_cancellable_with_landing(
        name,
        save_dir,
        run_get,
        retain_staging_for_salvage,
        receive_id,
        None,
        None,
    )
    .map_err(|e| e.message)
}

#[allow(dead_code)] // Only used on macOS/Windows & tests
fn accept_file_inner_cancellable(
    name: &str,
    save_dir: &str,
    run_get: impl FnOnce(&std::path::Path) -> Result<(), String>,
    retain_staging_for_salvage: bool,
    receive_id: Option<&str>,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<String, String> {
    accept_file_inner_cancellable_with_landing(
        name,
        save_dir,
        run_get,
        retain_staging_for_salvage,
        receive_id,
        None,
        cancel,
    )
    .map_err(|e| e.message)
}

#[allow(dead_code)] // Only used on macOS/Windows & tests
fn accept_file_inner_cancellable_structured(
    name: &str,
    save_dir: &str,
    run_get: impl FnOnce(&std::path::Path) -> Result<(), String>,
    retain_staging_for_salvage: bool,
    receive_id: Option<&str>,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<String, AcceptError> {
    accept_file_inner_cancellable_with_landing(
        name,
        save_dir,
        run_get,
        retain_staging_for_salvage,
        receive_id,
        None,
        cancel,
    )
}

#[allow(dead_code)] // Only used on macOS/Windows & tests
fn accept_file_inner_cancellable_with_landing(
    name: &str,
    save_dir: &str,
    run_get: impl FnOnce(&std::path::Path) -> Result<(), String>,
    _retain_staging_for_salvage: bool,
    receive_id: Option<&str>,
    landing_id: Option<&str>,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<String, AcceptError> {
    // Sanitize filename to prevent path traversal
    let safe_name = std::path::Path::new(name)
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| AcceptError::inbox("Invalid filename"))?;

    let save_dir_path = std::path::Path::new(save_dir);
    std::fs::create_dir_all(save_dir_path).map_err(|e| {
        AcceptError::inbox(format!(
            "Cannot create save directory '{}': {}",
            save_dir_path.display(),
            e
        ))
    })?;

    // Audit Bug #7: one shared CLI inbox-drain lock serializes all whole-inbox
    // drains (accepts, background receive, catch-up) through staging placement
    // and receipt publication. Recheck exact landing acknowledgement AFTER
    // acquiring the lock so a caller queued behind a drain that already landed
    // its file resolves cleanly instead of draining an empty inbox.
    let _guard = cli_inbox_drain_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    if let Some(recorded) =
        acknowledge_already_received(safe_name, save_dir, receive_id, landing_id)
    {
        return Ok(recorded);
    }

    // Private staging directory so the CLI's conflict renames ("name (1).ext")
    // and collateral downloads are detected by exact name instead of the old
    // "exactly one new entry" heuristic, and nothing in save_dir is touched
    // until each file is atomically moved in.
    let staging = create_private_staging_dir().map_err(AcceptError::inbox)?;
    // A3: while this accept owns the staging dir, recovery scans must never
    // publish it as a recovery group. Dropped on every return path.
    let _active = ActiveStagingGuard::new(&staging);

    let mut pre_drain_arrivals = crate::receipts::ReceiptStore::snapshot_active_inbox_arrivals();
    let result = (|| -> Result<String, AcceptError> {
        if let Err(e) = run_get(&staging) {
            match staging_is_known_empty(&staging) {
                Ok(true) => return Err(AcceptError::inbox(e)),
                _ => {
                    let leftover = count_files_in_dir(&staging);
                    let msg = if leftover > 0 {
                        format!(
                            "tailscale file get failed: {}. {} file(s) it had already \
                             downloaded are preserved for recovery in '{}'",
                            e,
                            leftover,
                            staging.display()
                        )
                    } else {
                        format!(
                            "tailscale file get failed: {}. File(s) it had already \
                             downloaded are preserved for recovery in '{}'",
                            e,
                            staging.display()
                        )
                    };
                    return Err(AcceptError::with_staging(msg, &staging));
                }
            }
        }

        let mut moved_names: Vec<String> = Vec::new();
        let mut requested_path: Option<std::path::PathBuf> = None;
        let mut requested_failure: Option<String> = None;
        let mut collateral_failures: Vec<(String, String)> = Vec::new();
        let entries: Vec<std::path::PathBuf> = std::fs::read_dir(&staging)
            .map_err(|e| {
                AcceptError::with_staging(
                    format!(
                        "Cannot read staging directory '{}': {}",
                        staging.display(),
                        e
                    ),
                    &staging,
                )
            })?
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .collect();
        for path in entries {
            if !path.is_file() {
                continue;
            }
            let file_name = match path.file_name().and_then(|n| n.to_str()) {
                Some(n) => n.to_string(),
                None => continue,
            };
            let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            match move_file_into_dir_cancellable(&path, save_dir_path, &file_name, cancel) {
                Ok(dest) => {
                    if file_name == safe_name {
                        let resolved_lid = crate::receipts::ReceiptStore::take_active_inbox_arrival(
                            &file_name, size, landing_id,
                        );
                        if let Some(ref lid) = resolved_lid {
                            pre_drain_arrivals.retain(|a| &a.arrival_id != lid);
                        }
                        crate::receipts::ReceiptStore::record_saved_with_landing(
                            &file_name,
                            &dest.to_string_lossy(),
                            size,
                            None,
                            receive_id.map(str::to_string),
                            resolved_lid,
                        );
                        requested_path = Some(dest);
                    } else {
                        // Oracle R2 P1: correlate collateral landings strictly
                        // with discovery's PRE-DRAIN snapshot. A concurrent
                        // poll may already describe a newer same-name arrival;
                        // never consume that live identity for these older
                        // bytes. Undiscovered collateral remains uncorrelated.
                        let collateral_lid = pre_drain_arrivals
                            .iter()
                            .position(|a| {
                                a.filename == file_name
                                    && a.size == size
                                    && !crate::receipts::ReceiptStore::has_saved_landing_id(
                                        &a.arrival_id,
                                    )
                            })
                            .and_then(|pos| {
                                let arrival = pre_drain_arrivals.remove(pos);
                                crate::receipts::ReceiptStore::take_active_inbox_arrival(
                                    &file_name,
                                    size,
                                    Some(&arrival.arrival_id),
                                )
                            });
                        crate::receipts::ReceiptStore::record_saved_with_landing(
                            &file_name,
                            &dest.to_string_lossy(),
                            size,
                            None,
                            None,
                            collateral_lid,
                        );
                        moved_names.push(file_name);
                    }
                }
                Err(e) => {
                    if file_name == safe_name {
                        requested_failure = Some(format!("{} ({})", file_name, e));
                    } else {
                        collateral_failures.push((file_name, e));
                    }
                }
            }
        }
        // Audit Bug #12: publish collateral move failures independently under
        // their own filenames and preserved staging path; never override a
        // successful landing of the requested file with a collateral error.
        let staging_str = staging.to_string_lossy().to_string();
        for (col_name, col_err) in &collateral_failures {
            let msg = format!(
                "Failed to move received file '{}' into '{}': {}. Preserved for recovery in '{}'",
                col_name,
                save_dir_path.display(),
                col_err,
                staging.display()
            );
            let col_lid = pre_drain_arrivals
                .iter()
                .position(|a| a.filename == *col_name)
                .map(|pos| pre_drain_arrivals.remove(pos).arrival_id);
            crate::receipts::ReceiptStore::record_failed_with_landing(
                col_name,
                &msg,
                crate::receipts::Recovery::Staging {
                    staging_path: staging_str.clone(),
                },
                None,
                col_lid,
            );
        }
        if let Some(dest) = requested_path {
            return Ok(dest.to_string_lossy().to_string());
        }
        if let Some(req_fail) = requested_failure {
            let mut all_failures = vec![req_fail];
            for (col_name, col_err) in &collateral_failures {
                all_failures.push(format!("{} ({})", col_name, col_err));
            }
            return Err(AcceptError::with_staging(
                format!(
                    "Failed to move received file(s) into '{}': {}. The file(s) \
                     are preserved for recovery in '{}'",
                    save_dir_path.display(),
                    all_failures.join("; "),
                    staging.display()
                ),
                &staging,
            ));
        }
        if !collateral_failures.is_empty() {
            let formatted: Vec<String> = collateral_failures
                .iter()
                .map(|(n, e)| format!("{} ({})", n, e))
                .collect();
            return Err(AcceptError::with_staging(
                format!(
                    "Failed to move received file(s) into '{}': {}. The file(s) \
                     are preserved for recovery in '{}'",
                    save_dir_path.display(),
                    formatted.join("; "),
                    staging.display()
                ),
                &staging,
            ));
        }

        // Oracle R2 P1: when the CLI inbox drain returned empty, resolve ONLY
        // a caller-correlated recorded landing (matching `receive_id` or
        // caller-supplied `landing_id`); fail closed otherwise.
        if let Some(recorded) =
            acknowledge_already_received(safe_name, save_dir, receive_id, landing_id)
        {
            return Ok(recorded);
        }

        let suffix = if moved_names.is_empty() {
            String::new()
        } else {
            format!(" (found instead: {})", moved_names.join(", "))
        };
        Err(AcceptError::inbox(format!(
            "tailscale file get succeeded but '{}' did not appear in {}{}",
            safe_name,
            save_dir_path.display(),
            suffix
        )))
    })();

    // TD-01/A1: only remove staging once it provably holds nothing that needs
    // recovery — a successful enumeration yielding ZERO entries, removed with
    // the NON-RECURSIVE primitive. On success every file was moved out; on
    // failure the error message above already pointed the user at the staging
    // path, which MUST survive unless it is provably empty. An enumeration
    // failure is "contents unknown" (never empty), and any entry — including
    // a file landing in the check/delete race or a nested/non-regular entry —
    // makes `remove_dir` refuse, preserving every byte.
    match staging_is_known_empty(&staging) {
        Ok(true) => {
            let _ = std::fs::remove_dir(&staging);
        }
        _ => log::warn!(
            "accept: preserving staging directory '{}' for manual recovery",
            staging.display()
        ),
    }
    result
}

/// Number of regular files directly inside `dir` (0 if it doesn't exist).
/// Used ONLY for recovery-message counts, never for cleanup decisions (A1:
/// an unreadable/incomplete count must not establish emptiness).
fn count_files_in_dir(dir: &std::path::Path) -> usize {
    std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(|e| e.ok())
                .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
                .count()
        })
        .unwrap_or(0)
}

/// A1: strict emptiness probe for AUTOMATIC staging cleanup. `Ok(true)` is
/// returned ONLY when the directory enumerated successfully AND contains no
/// entries at all. Any read_dir or per-entry iteration failure is `Err`
/// ("contents unknown") — never evidence of emptiness. Any entry — regular,
/// hidden, nested, symlink — is `Ok(false)`, so callers preserve the
/// directory, and the non-recursive `remove_dir` primitive refuses to delete
/// whatever landed in the check/delete race.
pub(crate) fn staging_is_known_empty(dir: &std::path::Path) -> Result<bool, String> {
    match std::fs::read_dir(dir) {
        Ok(mut entries) => {
            // Any entry — regular, hidden, nested, symlink — means "not
            // empty"; a per-entry read failure means "unknown". Only a
            // successful enumeration yielding zero entries is Ok(true).
            if let Some(entry) = entries.next() {
                match entry {
                    Ok(_) => Ok(false),
                    Err(e) => Err(format!("cannot enumerate '{}': {}", dir.display(), e)),
                }
            } else {
                Ok(true)
            }
        }
        Err(e) => Err(format!("cannot read '{}': {}", dir.display(), e)),
    }
}

// --- TD-05: pub wrappers for the receipt-recovery command layer ---

/// Move a preserved staging file into the save dir with the full
/// `move_file_into_dir` guarantees (exclusive-create, never overwrites,
/// collision-resolved). Returns the actual landing path.
pub fn move_file_for_recovery(
    src: &std::path::Path,
    dir: &std::path::Path,
    name: &str,
) -> Result<std::path::PathBuf, String> {
    move_file_into_dir(src, dir, name)
}

// --- A3: active-staging registry (no recovery exposure of live groups) ---
//
// `cli_receive_files` / `accept_file_inner` create a private staging dir and
// clean it up at the end of the call. Between creation and cleanup the dir
// is the ACTIVE WRITER's working area; recovery scans (startup, refocus,
// post-failure reconciliation) must NOT publish it to the recovery UI — a
// user could act on a group whose contents are still in motion. The
// registry is process-lifetime state (a crash clears memory), so preserved
// dirs from dead runs are never marked active.

/// Paths currently owned by an in-flight accept/drain.
static ACTIVE_STAGING: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashSet<std::path::PathBuf>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));

/// Mark a staging dir as owned by an in-flight accept/drain (A3). Scans skip
/// registered dirs; a crash clears the registry.
pub(crate) fn register_active_staging(path: &std::path::Path) {
    if let Ok(mut set) = ACTIVE_STAGING.lock() {
        set.insert(path.to_path_buf());
    }
}

/// Unmark a staging dir (Drop of [`ActiveStagingGuard`] covers every return
/// path).
fn unregister_active_staging(path: &std::path::Path) {
    if let Ok(mut set) = ACTIVE_STAGING.lock() {
        set.remove(path);
    }
}

fn canonical_or_normalized_staging_key(path: &std::path::Path) -> std::path::PathBuf {
    if let Ok(canon) = path.canonicalize() {
        return crate::simplify_canonical_path(canon);
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
        if let Ok(canon_parent) = parent.canonicalize() {
            return crate::simplify_canonical_path(canon_parent).join(name);
        }
    }
    path.to_path_buf()
}

/// Whether a staging dir is currently owned by a live accept/drain — recovery
/// scans and recovery/discard commands must never act on it (A3: no active-group
/// exposure). Matches both exact and canonicalized paths so symlinked roots
/// (e.g. `/var` vs `/private/var` on macOS) cannot bypass the guard.
pub fn is_active_staging(path: &std::path::Path) -> bool {
    ACTIVE_STAGING
        .lock()
        .map(|set| {
            if set.contains(path) {
                return true;
            }
            let target = canonical_or_normalized_staging_key(path);
            set.iter()
                .any(|entry| canonical_or_normalized_staging_key(entry) == target)
        })
        .unwrap_or(false)
}

/// Registers a staging dir as active for the lifetime of this guard (created
/// immediately after the dir is created, dropped on every function return —
/// success, failure and early errors alike).
pub(crate) struct ActiveStagingGuard(std::path::PathBuf);

impl ActiveStagingGuard {
    pub(crate) fn new(path: &std::path::Path) -> Self {
        register_active_staging(path);
        Self(path.to_path_buf())
    }
}

impl Drop for ActiveStagingGuard {
    fn drop(&mut self) {
        unregister_active_staging(&self.0);
    }
}

/// Shared CLI auto-receive logic for macOS/Windows. Runs
/// `tailscale file get --wait=false --verbose --conflict=rename <save_dir>`
/// (via the platform-specific `run_get` closure, which receives the full
/// argument vector), parses the "moved N/N files" output, and returns a JSON
/// array of the received files.
///
/// `--conflict=rename` is load-bearing: the CLI default must never be
/// `overwrite`, or a background poll would silently clobber same-named files
/// already in the user's save dir. With `rename`, a conflicting incoming file
/// is written as "name (1).ext" instead. (This is also the CLI's default
/// conflict policy — passed explicitly so it can't silently regress.)
///
/// `platform_label` is used in log messages ("macOS" / "Windows").
///
/// TD-05: the drain runs into a private staging directory (same scheme as
/// `accept_file_with_getter`) so received-file identity is EXACT, not
/// inferred: every file that lands is one the CLI verifiably delivered this
/// invocation. The previous implementation picked the N newest files in
/// save_dir by modification time, which an unrelated browser download (or a
/// future-dated file) could hijack (repo-audititor). Receipts are recorded
/// per landed file here — the receive loop and the catch-up both route
/// through this function, so both get durable receipts without duplicated
/// recording logic.
#[allow(dead_code)] // Only used on macOS/Windows
fn cli_receive_files(
    save_dir: &str,
    platform_label: &str,
    run_get: impl FnOnce(&[&str]) -> Result<std::process::Output, String>,
) -> Result<Vec<u8>, String> {
    cli_receive_files_cancellable(save_dir, platform_label, run_get, None)
}

#[allow(dead_code)] // Only used on macOS/Windows
fn cli_receive_files_cancellable(
    save_dir: &str,
    platform_label: &str,
    run_get: impl FnOnce(&[&str]) -> Result<std::process::Output, String>,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<Vec<u8>, String> {
    use std::sync::atomic::Ordering;

    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        return Err("get_incoming_files timed out".to_string());
    }
    // Ensure the save directory exists before running the CLI.
    if !std::path::Path::new(save_dir).exists() {
        if let Err(e) = std::fs::create_dir_all(save_dir) {
            log::warn!(
                "{} CLI auto-receive: failed to create save_dir '{}': {}",
                platform_label,
                save_dir,
                e
            );
            return Err(format!(
                "Cannot create save directory '{}': {}",
                save_dir, e
            ));
        }
    }
    // Audit Bug #7: share the single CLI inbox-drain lock with CLI accepts
    // across staging drain, placement, and receipt publication.
    let _guard = cli_inbox_drain_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let staging = create_private_staging_dir()?;
    let _active = ActiveStagingGuard::new(&staging);
    let drain_result =
        cli_drain_into_staging(save_dir, &staging, platform_label, |args| run_get(args));
    match drain_result {
        Ok(()) => {}
        Err(e) => {
            match staging_is_known_empty(&staging) {
                Ok(true) => {
                    let _ = std::fs::remove_dir(&staging);
                }
                _ => log::warn!(
                    "{} CLI auto-receive failed with staged file(s) preserved \
                     for recovery in '{}': {}",
                    platform_label,
                    staging.display(),
                    e
                ),
            }
            return Err(e);
        }
    }

    let save_dir_path = std::path::Path::new(save_dir);
    let mut landed: Vec<IncomingFile> = Vec::new();
    let mut move_failures: Vec<String> = Vec::new();
    let entries: Vec<std::path::PathBuf> = match std::fs::read_dir(&staging) {
        Ok(rd) => rd
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
            .map(|e| e.path())
            .collect(),
        Err(e) => {
            log::warn!(
                "{} CLI auto-receive: cannot list staged files in '{}'; preserving \
                 for recovery: {}",
                platform_label,
                staging.display(),
                e
            );
            return Err(format!(
                "Cannot list staged files in '{}': {}. Staged file(s) are preserved \
                 for recovery in '{}'",
                staging.display(),
                e,
                staging.display()
            ));
        }
    };
    for path in entries {
        let name = match path.file_name().and_then(|n| n.to_str()) {
            Some(n) => n.to_string(),
            None => continue,
        };
        let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        match move_file_into_dir_cancellable(&path, save_dir_path, &name, cancel) {
            Ok(dest) => {
                // Holistic #4: assign an explicit landing identity to each
                // CLI-drained landing so accept_file only acknowledges this
                // exact landing and never confuses a later daemon arrival with
                // an older collateral drain.
                let landing_id = format!("land-{:016x}", timestamp_tag());
                let dest_str = dest.to_string_lossy().to_string();
                crate::receipts::ReceiptStore::record_saved_with_landing(
                    &name,
                    &dest_str,
                    size,
                    None,
                    None,
                    Some(landing_id.clone()),
                );
                landed.push(IncomingFile {
                    name,
                    size,
                    peer_name: None,
                    landing_id: Some(landing_id),
                });
            }
            Err(e) => move_failures.push(format!("{} ({})", name, e)),
        }
    }
    // TD-01/A1 cleanup gate: remove staging only when provably empty — a
    // successful enumeration yielding ZERO entries, removed with the
    // NON-RECURSIVE primitive so anything landing in the check/delete race
    // (or a nested/non-regular entry) survives.
    match staging_is_known_empty(&staging) {
        Ok(true) => {
            let _ = std::fs::remove_dir(&staging);
        }
        _ => log::warn!(
            "{} CLI auto-receive: preserving staging '{}' for recovery ({} \
             failed move(s): {})",
            platform_label,
            staging.display(),
            move_failures.len(),
            move_failures.join("; ")
        ),
    }
    if !move_failures.is_empty() {
        // Files that moved are recorded above (partial success preserved);
        // the failure still surfaces so the loop's error state can trigger.
        return Err(format!(
            "Failed to move received file(s) into '{}': {}; preserved for \
             recovery in '{}'",
            save_dir_path.display(),
            move_failures.join("; "),
            staging.display()
        ));
    }
    log::debug!(
        "{} CLI auto-receive: landed {} file(s) in '{}'",
        platform_label,
        landed.len(),
        save_dir
    );
    let json = serde_json::to_string(&landed)
        .map_err(|e| format!("Failed to serialize file list: {}", e))?;
    Ok(json.into_bytes())
}

/// Run the CLI drain into `staging`, propagating a non-zero exit as an error
/// (TD-04). Split from `cli_receive_files` so tests can exercise the staging
/// semantics independently.
fn cli_drain_into_staging(
    _save_dir: &str,
    staging: &std::path::Path,
    platform_label: &str,
    run_get: impl FnOnce(&[&str]) -> Result<std::process::Output, String>,
) -> Result<(), String> {
    let staging_str = staging.to_string_lossy().to_string();
    let args: Vec<&str> = vec![
        "file",
        "get",
        "--wait=false",
        "--verbose",
        "--conflict=rename",
        &staging_str,
    ];
    let output = run_get(&args)?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    log::debug!(
        "{} CLI auto-receive: exit={} stdout_len={} stderr_len={}",
        platform_label,
        output.status,
        stdout.len(),
        stderr.len()
    );
    // TD-04: a non-zero exit is a receive failure and must surface as an
    // error, not as "no incoming files". Otherwise the receive loop can
    // never reach its consecutive-failure threshold and the UI shows an
    // idle inbox while receives are actually failing.
    if !output.status.success() {
        return Err(format!(
            "tailscale file get failed (exit {}): {}",
            output.status,
            stderr.trim()
        ));
    }
    Ok(())
}

// ============================================================
// Shared accept_file helper for CLI-based platforms (macOS/Windows)
// ============================================================

// ============================================================
// Staging root isolation (RA-01)
// ============================================================
//
// Production code creates staging directories under `std::env::temp_dir()`.
// Tests that exercise staging paths must NOT pollute the shared temp dir —
// leftover `taildrop-accept-*` dirs from interrupted tests become false
// recovery data visible to `scan_staging_dirs()` at app startup.
//
// `staging_root()` returns the base directory for staging.  Production code
// gets `std::env::temp_dir()`; tests override it via `StagingRootGuard`
// which creates an isolated per-test directory and cleans up on drop.

use std::cell::RefCell;

thread_local! {
    static STAGING_ROOT_OVERRIDE: RefCell<Option<std::path::PathBuf>> = const { RefCell::new(None) };
}

/// Default per-user staging root:
/// - Unix: per-user cache directory (`taildrop-gui/staging`) instead of
///   world-writable `/tmp` so other local users cannot spoof or plant symlinks.
/// - Windows: per-user `dirs::data_local_dir()` (`TailDrop/staging`) so OS
///   temp-cleaners (Storage Sense) do not silently purge unrecovered staging
///   files, falling back to `std::env::temp_dir()` only when `data_local_dir()`
///   is unavailable.
fn default_staging_root() -> std::path::PathBuf {
    #[cfg(unix)]
    {
        if let Some(cache) = dirs::cache_dir() {
            return cache.join("taildrop-gui").join("staging");
        }
        let uid = unsafe { libc::geteuid() };
        std::env::temp_dir().join(format!("taildrop-staging-{}", uid))
    }
    #[cfg(not(unix))]
    {
        if let Some(local_data) = dirs::data_local_dir() {
            return local_data.join("TailDrop").join("staging");
        }
        std::env::temp_dir()
    }
}

/// Legacy staging root locations from older TailDrop versions that startup
/// recovery scans may additionally inspect (e.g. `std::env::temp_dir()` on
/// Windows prior to moving staging into `%LOCALAPPDATA%\TailDrop\staging`).
#[allow(dead_code)] // Exposed for Wave 2 control-plane startup recovery
pub fn legacy_staging_roots() -> Vec<std::path::PathBuf> {
    #[cfg(windows)]
    {
        let current = staging_root();
        let legacy = std::env::temp_dir();
        if current != legacy {
            return vec![legacy];
        }
        Vec::new()
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

/// Return the root directory under which `taildrop-accept-*` staging dirs
/// are created and scanned.
pub(crate) fn staging_root() -> std::path::PathBuf {
    STAGING_ROOT_OVERRIDE.with(|r| {
        r.borrow()
            .as_ref()
            .cloned()
            .unwrap_or_else(default_staging_root)
    })
}

/// Create a private `taildrop-accept-*` directory directly under
/// [`staging_root`], enforcing `0700` permissions and owner/non-symlink checks
/// on Unix.
#[allow(dead_code)] // Used by CLI receive/accept helpers and tests
fn create_private_staging_dir() -> Result<std::path::PathBuf, String> {
    let root = staging_root();
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        if let Some(parent) = root.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "Cannot create staging parent directory '{}': {}",
                    parent.display(),
                    e
                )
            })?;
        }
        match std::fs::symlink_metadata(&root) {
            Ok(meta) => {
                if !crate::receipts::is_trusted_staging_dir_meta(&meta) {
                    return Err(format!(
                        "Refusing untrusted staging root '{}': must be a non-symlink directory owned by the current user",
                        root.display()
                    ));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                std::fs::DirBuilder::new()
                    .mode(0o700)
                    .create(&root)
                    .or_else(|create_err| {
                        if create_err.kind() == std::io::ErrorKind::AlreadyExists {
                            Ok(())
                        } else {
                            Err(create_err)
                        }
                    })
                    .map_err(|e| {
                        format!(
                            "Cannot create staging root directory '{}': {}",
                            root.display(),
                            e
                        )
                    })?;
                let meta = std::fs::symlink_metadata(&root).map_err(|e| {
                    format!("Cannot inspect staging root '{}': {}", root.display(), e)
                })?;
                if !crate::receipts::is_trusted_staging_dir_meta(&meta) {
                    return Err(format!(
                        "Refusing untrusted staging root '{}'",
                        root.display()
                    ));
                }
            }
            Err(e) => {
                return Err(format!(
                    "Cannot inspect staging root '{}': {}",
                    root.display(),
                    e
                ));
            }
        }
        let _ = std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700));
        let staging = root.join(format!("taildrop-accept-{:016x}", timestamp_tag()));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&staging)
            .map_err(|e| {
                format!(
                    "Cannot create staging directory '{}': {}",
                    staging.display(),
                    e
                )
            })?;
        Ok(staging)
    }
    #[cfg(not(unix))]
    {
        let staging = root.join(format!("taildrop-accept-{:016x}", timestamp_tag()));
        std::fs::create_dir_all(&staging).map_err(|e| {
            format!(
                "Cannot create staging directory '{}': {}",
                staging.display(),
                e
            )
        })?;
        Ok(staging)
    }
}

#[cfg(test)]
pub(crate) mod staging_guard {
    use super::STAGING_ROOT_OVERRIDE;
    use std::path::PathBuf;

    /// RAII guard that isolates staging dirs for a single test.
    ///
    /// Creates a unique directory under the system temp dir, points
    /// `staging_root()` at it for the current thread's scope, and
    /// removes the entire tree on drop (including on panic).
    pub(crate) struct StagingRootGuard {
        root: PathBuf,
    }

    impl StagingRootGuard {
        pub(crate) fn new(label: &str) -> Self {
            let root = std::env::temp_dir().join(format!(
                "taildrop_test_staging_{}_{:016x}",
                label,
                super::timestamp_tag()
            ));
            std::fs::create_dir_all(&root).unwrap_or_else(|e| {
                panic!(
                    "cannot create isolated staging root '{}': {}",
                    root.display(),
                    e
                )
            });
            STAGING_ROOT_OVERRIDE.with(|r| {
                *r.borrow_mut() = Some(root.clone());
            });
            Self { root }
        }

        /// The isolated staging root for this test.
        #[allow(dead_code)]
        pub(crate) fn root(&self) -> &std::path::Path {
            &self.root
        }
    }

    impl Drop for StagingRootGuard {
        fn drop(&mut self) {
            STAGING_ROOT_OVERRIDE.with(|r| {
                *r.borrow_mut() = None;
            });
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
}

/// Short, unique timestamp suffix for collision resolution.
///
/// Combines wall-clock milliseconds with a monotonic counter so that rapid
/// successive calls never collide. The previous `nanos as u32` implementation
/// wrapped every ~4.29 seconds, causing silent file overwrites.
fn timestamp_tag() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    // ~44 bits of ms (272 years from epoch) + 20 bits of counter (~1M calls/ms)
    (ms << 20) | (n & 0xFFFFF)
}

/// Generate a unique save path to avoid overwriting existing files.
/// e.g. "file.txt" -> "file (1).txt" -> "file (2).txt"; after 999 conflicts,
/// a unique timestamp suffix is appended to guarantee uniqueness.
/// Finding #15: uses `symlink_metadata` so dangling symlinks count as occupied.
#[cfg_attr(not(test), allow(dead_code))]
fn unique_save_path(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
    for attempt in 0..1000 {
        let path = candidate_save_path(dir, name, attempt);
        if path_slot_is_free(&path) {
            return path;
        }
    }
    candidate_save_path(dir, name, 1000)
}

// ============================================================
// Phase 1 Reliability Primitives: progress, stall watchdog,
// torn-read detection, disk-space/FAT32 preflight, error taxonomy
// ============================================================

/// Progress callback invoked during outbound Taildrop file sends with
/// `(bytes_sent, total_bytes)`.
#[allow(dead_code)] // Consumed by Wave 2 control-plane callers
pub type SendProgressCallback = std::sync::Arc<dyn Fn(u64, u64) + Send + Sync>;

/// Per-write / zero-byte progress stall timeout for Taildrop streaming sends.
#[allow(dead_code)] // Used by Unix LocalAPI & macOS CLI streaming paths
const SEND_STALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Streaming chunk size for Taildrop uploads (128 KiB).
#[allow(dead_code)] // Used by Unix LocalAPI & macOS CLI streaming paths
const SEND_CHUNK_BYTES: usize = 128 * 1024;

/// Safety headroom required on the destination volume when checking free space
/// before streaming a receive (16 MiB on normal volumes; 0 on tiny volumes).
const FREE_SPACE_HEADROOM_BYTES: u64 = 16 * 1024 * 1024;

/// Maximum single-file size supported by FAT32 (`4 GiB - 1`).
const FAT32_MAX_FILE_BYTES: u64 = (1u64 << 32) - 1;

/// Compute adaptive final HTTP ACK timeout after streaming all file bytes:
/// `max(120s, file_size / 2 MiB/s)` clamped to `[120s, 600s]`.
#[allow(dead_code)] // Used by Unix streaming & tests
pub(crate) fn adaptive_final_ack_timeout(file_size: u64) -> std::time::Duration {
    let secs = (file_size / (2 * 1024 * 1024)).clamp(120, 600);
    std::time::Duration::from_secs(secs)
}

/// Compute adaptive overall cap for CLI sends: `max(3600s, file_size / 256 KiB/s)`
/// so healthy multi-GB uploads over slow DERP links are never killed at 600s.
#[allow(dead_code)] // Used by macOS/Windows CLI send & tests
pub(crate) fn adaptive_cli_send_cap(file_size: u64) -> std::time::Duration {
    let secs = (file_size / (256 * 1024)).max(3600);
    std::time::Duration::from_secs(secs)
}

/// Snapshot of a source file's `(len, modified)` identity used for pre/post
/// torn-read detection across all Taildrop senders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileIdentitySnapshot {
    len: u64,
    modified: Option<std::time::SystemTime>,
}

fn snapshot_file_identity(meta: &std::fs::Metadata) -> FileIdentitySnapshot {
    FileIdentitySnapshot {
        len: meta.len(),
        modified: meta.modified().ok(),
    }
}

fn verify_file_unchanged(
    file_path: &str,
    before: FileIdentitySnapshot,
    after: FileIdentitySnapshot,
) -> Result<(), String> {
    if before.len != after.len || before.modified != after.modified {
        return Err(format!(
            "Source file modified during transfer: '{}' changed from ({} bytes, {:?}) to ({} bytes, {:?})",
            file_path, before.len, before.modified, after.len, after.modified
        ));
    }
    Ok(())
}

/// Read from a synchronous `Read` stream, retrying transparently on
/// `ErrorKind::Interrupted` (`EINTR`).
fn read_retry_eintr<R: std::io::Read>(reader: &mut R, buf: &mut [u8]) -> std::io::Result<usize> {
    loop {
        match reader.read(buf) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            other => return other,
        }
    }
}

/// Monotonic watchdog timer with OS sleep/wake jump protection.
/// On Windows (QPC) and macOS (`mach_continuous_time`), host suspension can
/// cause a single poll tick's `Instant` delta to jump forward by minutes.
/// Any single tick exceeding `sleep_jump_threshold` is treated as a suspend/wake
/// jump and resets the idle grace window rather than immediately killing an
/// active stream before liveness can be checked.
#[allow(dead_code)] // Used by CLI watchdogs, async loops, and unit tests
struct StallWatchdogClock {
    last_tick: std::time::Instant,
    tick_interval: std::time::Duration,
    sleep_jump_threshold: std::time::Duration,
    idle_elapsed: std::time::Duration,
    wall_elapsed: std::time::Duration,
}

#[allow(dead_code)]
impl StallWatchdogClock {
    const MIN_SLEEP_JUMP_THRESHOLD: std::time::Duration = std::time::Duration::from_secs(5);

    fn new(tick_interval: std::time::Duration) -> Self {
        let sleep_jump_threshold = tick_interval
            .saturating_mul(3)
            .max(Self::MIN_SLEEP_JUMP_THRESHOLD);
        Self {
            last_tick: std::time::Instant::now(),
            tick_interval,
            sleep_jump_threshold,
            idle_elapsed: std::time::Duration::ZERO,
            wall_elapsed: std::time::Duration::ZERO,
        }
    }

    fn tick(&mut self, progress_made: bool) {
        let now = std::time::Instant::now();
        let raw_delta = now.saturating_duration_since(self.last_tick);
        self.last_tick = now;
        self.advance(raw_delta, progress_made);
    }

    fn advance(&mut self, raw_delta: std::time::Duration, progress_made: bool) {
        if progress_made {
            self.idle_elapsed = std::time::Duration::ZERO;
        }
        if raw_delta > self.sleep_jump_threshold {
            log::debug!(
                "Detected monotonic clock/sleep jump of {:?}; preserving liveness grace window",
                raw_delta
            );
            // Reset idle timer so the stream gets a fresh liveness window after
            // OS resume, and bound wall accumulation to a single nominal tick.
            self.idle_elapsed = std::time::Duration::ZERO;
            self.wall_elapsed = self.wall_elapsed.saturating_add(self.tick_interval);
            return;
        }
        if !progress_made {
            self.idle_elapsed = self.idle_elapsed.saturating_add(raw_delta);
        }
        self.wall_elapsed = self.wall_elapsed.saturating_add(raw_delta);
    }

    fn reset_idle(&mut self) {
        self.idle_elapsed = std::time::Duration::ZERO;
    }

    fn idle_elapsed(&self) -> std::time::Duration {
        self.idle_elapsed
    }

    fn wall_elapsed(&self) -> std::time::Duration {
        self.wall_elapsed
    }
}

/// Pure free-space check helper (unit-testable across all platforms).
fn check_free_space_values(
    available_bytes: u64,
    total_bytes: u64,
    required_bytes: u64,
    dir: &std::path::Path,
) -> Result<(), String> {
    let headroom = if total_bytes > FREE_SPACE_HEADROOM_BYTES.saturating_mul(2) {
        FREE_SPACE_HEADROOM_BYTES
    } else {
        0
    };
    let needed = required_bytes.saturating_add(headroom);
    if available_bytes < needed {
        return Err(format!(
            "Insufficient disk space in '{}': need {} bytes (including {} bytes headroom), only {} bytes available",
            dir.display(),
            needed,
            headroom,
            available_bytes
        ));
    }
    Ok(())
}

/// Pure FAT32 4 GiB max file size check helper (unit-testable across platforms).
fn check_fat32_file_size_limit(
    fs_name: &str,
    required_bytes: u64,
    dir: &std::path::Path,
) -> Result<(), String> {
    if required_bytes <= FAT32_MAX_FILE_BYTES {
        return Ok(());
    }
    let lower = fs_name.trim().to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "fat" | "fat16" | "fat32" | "vfat" | "msdos" | "msdosfs"
    ) {
        return Err(format!(
            "Insufficient disk space / filesystem limit in '{}': FAT32 ('{}') does not support files larger than 4 GiB ({} bytes requested)",
            dir.display(),
            fs_name.trim(),
            required_bytes
        ));
    }
    Ok(())
}

/// Pre-flight check verifying that the filesystem backing `dir` has enough free
/// space for `required_bytes` (plus a 16 MiB safety margin on non-tiny volumes)
/// and does not violate the FAT32 4 GiB single-file size limit.
#[allow(dead_code)] // Public pre-flight helper for Wave 2 & internal receive paths
pub fn check_local_free_space(dir: &std::path::Path, required_bytes: u64) -> Result<(), String> {
    // Probe `dir` or its nearest existing ancestor so callers can pre-flight
    // before creating nested subdirectories.
    let mut probe = dir;
    while !probe.exists() {
        match probe.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => probe = parent,
            _ => break,
        }
    }

    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let c_path = match CString::new(probe.as_os_str().as_bytes()) {
            Ok(p) => p,
            Err(_) => return Ok(()),
        };
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut st) };
        if rc == 0 {
            let block_size = if st.f_frsize > 0 {
                st.f_frsize as u64
            } else {
                st.f_bsize as u64
            };
            if block_size > 0 {
                let available_bytes = (st.f_bavail as u64).saturating_mul(block_size);
                let total_bytes = (st.f_blocks as u64).saturating_mul(block_size);
                check_free_space_values(available_bytes, total_bytes, required_bytes, dir)?;
            }
        } else {
            log::debug!(
                "statvfs failed for '{}': {} (skipping pre-flight free space check)",
                probe.display(),
                std::io::Error::last_os_error()
            );
        }

        #[cfg(any(target_os = "macos", target_os = "linux"))]
        if required_bytes > FAT32_MAX_FILE_BYTES {
            let mut sfs: libc::statfs = unsafe { std::mem::zeroed() };
            if unsafe { libc::statfs(c_path.as_ptr(), &mut sfs) } == 0 {
                #[cfg(target_os = "macos")]
                {
                    let cstr = unsafe { std::ffi::CStr::from_ptr(sfs.f_fstypename.as_ptr()) };
                    if let Ok(fs_type) = cstr.to_str() {
                        check_fat32_file_size_limit(fs_type, required_bytes, dir)?;
                    }
                }
                #[cfg(target_os = "linux")]
                {
                    // MSDOS_SUPER_MAGIC (0x4d44) covers vfat / msdos (FAT16/FAT32).
                    if sfs.f_type as u64 == libc::MSDOS_SUPER_MAGIC as u64 {
                        check_fat32_file_size_limit("vfat", required_bytes, dir)?;
                    }
                }
            }
        }
        Ok(())
    }

    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;

        #[link(name = "kernel32")]
        extern "system" {
            fn GetDiskFreeSpaceExW(
                lpDirectoryName: *const u16,
                lpFreeBytesAvailableToCaller: *mut u64,
                lpTotalNumberOfBytes: *mut u64,
                lpTotalNumberOfFreeBytes: *mut u64,
            ) -> i32;
            fn GetVolumePathNameW(
                lpszFileName: *const u16,
                lpszVolumePathName: *mut u16,
                cchBufferLength: u32,
            ) -> i32;
            fn GetVolumeInformationW(
                lpRootPathName: *const u16,
                lpVolumeNameBuffer: *mut u16,
                nVolumeNameSize: u32,
                lpVolumeSerialNumber: *mut u32,
                lpMaximumComponentLength: *mut u32,
                lpFileSystemFlags: *mut u32,
                lpFileSystemNameBuffer: *mut u16,
                nFileSystemNameSize: u32,
            ) -> i32;
        }

        let path_w: Vec<u16> = probe
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut avail: u64 = 0;
        let mut total: u64 = 0;
        let mut total_free: u64 = 0;
        let ok = unsafe {
            GetDiskFreeSpaceExW(path_w.as_ptr(), &mut avail, &mut total, &mut total_free)
        };
        if ok != 0 {
            check_free_space_values(avail, total, required_bytes, dir)?;
        } else {
            log::debug!(
                "GetDiskFreeSpaceExW failed for '{}': {} (skipping pre-flight free space check)",
                probe.display(),
                std::io::Error::last_os_error()
            );
        }

        if required_bytes > FAT32_MAX_FILE_BYTES {
            let mut vol_root = [0u16; 260];
            let got_vol = unsafe {
                GetVolumePathNameW(
                    path_w.as_ptr(),
                    vol_root.as_mut_ptr(),
                    vol_root.len() as u32,
                )
            };
            if got_vol != 0 {
                let mut fs_name_buf = [0u16; 64];
                let got_fs = unsafe {
                    GetVolumeInformationW(
                        vol_root.as_ptr(),
                        std::ptr::null_mut(),
                        0,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        fs_name_buf.as_mut_ptr(),
                        fs_name_buf.len() as u32,
                    )
                };
                if got_fs != 0 {
                    let nul = fs_name_buf
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(fs_name_buf.len());
                    let fs_name = String::from_utf16_lossy(&fs_name_buf[..nul]);
                    check_fat32_file_size_limit(&fs_name, required_bytes, dir)?;
                }
            }
        }
        Ok(())
    }
}

/// Classify whether a Taildrop send/receive error message represents a
/// transient failure safe for automatic retry with jittered backoff (Wave 2).
/// Permanent errors (cancellation, torn source reads, disk full / FAT32 limits,
/// auth/permission denials, missing files, invalid peers, HTTP 400/401/403/404)
/// always return `false`.
#[allow(dead_code)] // Consumed by Wave 2 retry loops & unit tests
pub fn is_transient_taildrop_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();

    // Permanent / non-retryable conditions take strict precedence.
    const PERMANENT_MARKERS: &[&str] = &[
        "cancelled",
        "canceled",
        "source file modified during transfer",
        "changed size while sending",
        "insufficient disk space",
        "no space left",
        "disk full",
        "enospc",
        "fat32",
        "file too large",
        "access denied",
        "permission denied",
        "operation not permitted",
        "unauthorized",
        "forbidden",
        "http 400",
        "http 401",
        "http 403",
        "http 404",
        "(400)",
        "(401)",
        "(403)",
        "(404)",
        "invalid filename",
        "invalid source file",
        "invalid tailscale peer",
        "not a regular file",
        "only regular files are supported",
        "no such file",
        "not found",
        "not in the tailscale inbox",
        "needslogin",
        "needsmachineauth",
        "tailscale is stopped",
        "tailscale is not initialized",
    ];
    if PERMANENT_MARKERS.iter().any(|m| lower.contains(m)) {
        return false;
    }

    const TRANSIENT_MARKERS: &[&str] = &[
        "timed out",
        "timeout",
        "stalled",
        "stall",
        "broken pipe",
        "connection reset",
        "connection refused",
        "connection aborted",
        "connection closed",
        "unexpected eof",
        "truncated download",
        "epipe",
        "econnreset",
        "econnrefused",
        "etimedout",
        "enetunreach",
        "ehostunreach",
        "pipe busy",
        "error_pipe_busy",
        "sharing violation",
        "lock violation",
        "being used by another process",
        "http 408",
        "http 429",
        "http 500",
        "http 502",
        "http 503",
        "http 504",
        "(408)",
        "(429)",
        "(500)",
        "(502)",
        "(503)",
        "(504)",
        "service unavailable",
        "temporarily unavailable",
        "try again",
        "interrupted",
        "eintr",
        "would block",
        "tailscale is still starting",
        "peer may be offline",
        "peer is offline",
        "derp",
        "failed to connect to tailscale daemon",
        "open pipe:",
    ];
    TRANSIENT_MARKERS.iter().any(|m| lower.contains(m))
}

// ============================================================
// TD-07: cancellable child-process execution
// ============================================================

/// Run a child process to completion on the blocking pool with a hard
/// wall-clock cap, TERMINATING and REAPING the child when the cap expires —
/// unlike `tokio::time::timeout(.., spawn_blocking(.. Command::output()))`,
/// which drops the future on elapse and orphans both the blocked thread and
/// the still-running process (TD-07: "timeouts leave operations running").
///
/// Kill-then-wait: `kill()` is async-signal-safe and always issued first;
/// the subsequent `wait()` reaps the zombie so no resources leak. If the
/// child exited between cap-expiry and kill, `kill` reports `InvalidInput`
/// / "no such process", which is success for our purposes.
// Used in production only on macOS/Windows (CLI-based platforms); on Linux the
// socket API is used instead, so it is dead in the Linux lib build but still
// exercised by the shared tests below.
/// Run a blocking worker with a cooperative cancellation flag and deadline
/// (Holistic Finding #7): on deadline expiry, set `cancel` and AWAIT the
/// blocking worker until it actually exits so callers (and `UpdateDrainGate`
/// permits) never return while filesystem moves or CLI children are still
/// running.
#[cfg_attr(not(test), allow(dead_code))]
async fn run_cancellable_blocking_with_deadline<T, F>(
    deadline: std::time::Duration,
    worker: F,
) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce(std::sync::Arc<std::sync::atomic::AtomicBool>) -> Result<T, String> + Send + 'static,
{
    run_cancellable_blocking_with_deadline_and_cancel(deadline, None, worker).await
}

/// Like [`run_cancellable_blocking_with_deadline`], accepting an optional
/// external cancellation flag and guarding the outer deadline against monotonic
/// OS sleep/wake jumps.
#[cfg_attr(not(test), allow(dead_code))]
async fn run_cancellable_blocking_with_deadline_and_cancel<T, F>(
    deadline: std::time::Duration,
    external_cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    worker: F,
) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce(std::sync::Arc<std::sync::atomic::AtomicBool>) -> Result<T, String> + Send + 'static,
{
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    let cancel = external_cancel.unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
    if cancel.load(Ordering::Acquire) {
        return Err("File transfer cancelled".to_string());
    }
    let cancel_worker = Arc::clone(&cancel);
    let mut handle = tokio::task::spawn_blocking(move || worker(cancel_worker));
    let slice = deadline.min(std::time::Duration::from_secs(5));
    let mut clock = StallWatchdogClock::new(slice);
    loop {
        let remaining = deadline.saturating_sub(clock.wall_elapsed());
        if remaining.is_zero() {
            cancel.store(true, Ordering::Release);
            return match handle.await {
                Ok(worker_res) => worker_res,
                Err(e) => Err(format!("Task panicked after timeout: {}", e)),
            };
        }
        let step = remaining.min(slice);
        tokio::select! {
            res = &mut handle => {
                return res.map_err(|e| format!("Task panicked: {}", e))?;
            }
            _ = tokio::time::sleep(step) => {
                clock.tick(false);
            }
        }
    }
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn run_command_with_cap(
    command: std::process::Command,
    cap: std::time::Duration,
) -> Result<std::process::Output, String> {
    run_command_with_cap_cancellable(command, cap, None)
}

/// Maximum stderr bytes retained from a CLI command invocation.
#[cfg_attr(not(test), allow(dead_code))]
const MAX_CLI_STDERR_BYTES: usize = 1024 * 1024;

/// Drain a child stdout/stderr pipe completely (so the child never deadlocks
/// on a full pipe) while storing at most `max_bytes`. Returns `(bytes, truncated)`.
#[cfg_attr(not(test), allow(dead_code))]
fn read_pipe_capped<R: std::io::Read>(mut pipe: R, max_bytes: usize) -> (Vec<u8>, bool) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut truncated = false;
    loop {
        match read_retry_eintr(&mut pipe, &mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                let room = max_bytes.saturating_sub(buf.len());
                if room > 0 {
                    buf.extend_from_slice(&chunk[..n.min(room)]);
                }
                if n > room {
                    truncated = true;
                }
            }
            Err(_) => break,
        }
    }
    (buf, truncated)
}

#[cfg_attr(not(test), allow(dead_code))]
fn run_command_with_cap_cancellable(
    mut command: std::process::Command,
    cap: std::time::Duration,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<std::process::Output, String> {
    use std::sync::atomic::Ordering;

    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        return Err(format!(
            "command '{}' cancelled before spawn",
            command.get_program().to_string_lossy()
        ));
    }

    command
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = command.spawn().map_err(|e| {
        format!(
            "Failed to run {}: {}",
            command.get_program().to_string_lossy(),
            e
        )
    })?;

    // Reopen-finding fix: drain both pipes on dedicated threads WHILE the
    // child runs. Reading only after exit deadlocks — a full pipe (64 KiB on
    // macOS) blocks the child's writes, so it can never exit and gets killed
    // as "timed out" while perfectly healthy. Each drain thread joins when
    // the child exits and the pipe write end closes, and caps stored bytes so
    // a misbehaving child cannot exhaust memory.
    let stdout_handle = child
        .stdout
        .take()
        .map(|s| std::thread::spawn(move || read_pipe_capped(s, MAX_LOCALAPI_BODY_BYTES)));
    let stderr_handle = child
        .stderr
        .take()
        .map(|s| std::thread::spawn(move || read_pipe_capped(s, MAX_CLI_STDERR_BYTES)));

    let poll_interval = std::time::Duration::from_millis(50);
    let mut clock = StallWatchdogClock::new(poll_interval);
    // wait_timeout-style poll: std has no timed wait, so poll at a modest
    // interval — guarded against OS sleep/wake monotonic jumps.
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                let cancelled = cancel.is_some_and(|c| c.load(Ordering::Acquire));
                if cancelled || clock.wall_elapsed() >= cap {
                    log::warn!(
                        "TD-07: command {:?} {} — terminating",
                        command.get_program(),
                        if cancelled {
                            "cancelled"
                        } else {
                            "exceeded cap"
                        }
                    );
                    let _ = child.kill();
                    let _ = child.wait(); // reap
                                          // Drain threads see EOF after the kill closes the pipes;
                                          // join so no thread leaks.
                    let _ = stdout_handle.map(|h| h.join());
                    let _ = stderr_handle.map(|h| h.join());
                    return Err(if cancelled {
                        format!(
                            "command '{}' cancelled (process terminated)",
                            command.get_program().to_string_lossy()
                        )
                    } else {
                        format!(
                            "command '{}' timed out after {:?} (process terminated)",
                            command.get_program().to_string_lossy(),
                            cap
                        )
                    });
                }
                std::thread::sleep(poll_interval);
                clock.tick(false);
            }
            Err(e) => return Err(format!("Failed to wait for child: {}", e)),
        }
    };
    let (stdout, stdout_truncated) = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let (stderr, _stderr_truncated) = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    if stdout_truncated {
        return Err(format!(
            "command '{}' stdout exceeded maximum allowed size ({} bytes)",
            command.get_program().to_string_lossy(),
            MAX_LOCALAPI_BODY_BYTES
        ));
    }
    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}

/// Stream `file` (already opened and validated as a regular file) into a child
/// command's piped stdin in 128 KiB chunks with:
/// - Real byte-progress callback (`on_progress(sent, file_size)`),
/// - Progress-based stall watchdog (`idle_cap`, guarded against OS sleep jumps),
/// - Adaptive final-ACK wait (`ack_cap`) after stdin EOF while child flushes,
/// - Overall safety cap (`cap`),
/// - Prompt cooperative cancellation (`cancel`), and
/// - Post-read `fstat` `(len, modified)` torn-read detection.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[allow(clippy::too_many_arguments)]
fn run_command_stdin_from_file_with_stall_watchdog(
    mut command: std::process::Command,
    file: &mut std::fs::File,
    file_path: &str,
    before_id: FileIdentitySnapshot,
    cap: std::time::Duration,
    idle_cap: std::time::Duration,
    ack_cap: std::time::Duration,
    cancel: Option<&std::sync::atomic::AtomicBool>,
    on_progress: Option<SendProgressCallback>,
) -> Result<std::process::Output, String> {
    use std::io::Write;
    use std::process::Stdio;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        return Err("File transfer cancelled".to_string());
    }

    let file_size = before_id.len;
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|e| {
        format!(
            "Failed to run {}: {}",
            command.get_program().to_string_lossy(),
            e
        )
    })?;

    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| "Failed to capture command stdin".to_string())?;
    let stdout_handle = child
        .stdout
        .take()
        .map(|s| std::thread::spawn(move || read_pipe_capped(s, MAX_LOCALAPI_BODY_BYTES)));
    let stderr_handle = child
        .stderr
        .take()
        .map(|s| std::thread::spawn(move || read_pipe_capped(s, MAX_CLI_STDERR_BYTES)));

    let child = std::sync::Mutex::new(child);
    let progress_seq = AtomicU64::new(0);
    let stdin_done = AtomicBool::new(false);
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();

    enum WatchdogTermination {
        None,
        Cancelled,
        Stalled,
        AckTimeout,
        CapExceeded,
    }

    let (stream_err, termination, status) = std::thread::scope(|scope| {
        let child_ref = &child;
        let progress_ref = &progress_seq;
        let stdin_done_ref = &stdin_done;
        let poll_interval = std::time::Duration::from_millis(25);
        let watchdog = scope.spawn(move || {
            let mut clock = StallWatchdogClock::new(poll_interval);
            let mut seen_seq = 0u64;
            let mut entered_ack = false;
            loop {
                if done_rx.recv_timeout(poll_interval).is_ok() {
                    return WatchdogTermination::None;
                }
                let cur_seq = progress_ref.load(Ordering::Acquire);
                let made_progress = cur_seq != seen_seq;
                if made_progress {
                    seen_seq = cur_seq;
                }
                let in_ack = stdin_done_ref.load(Ordering::Acquire);
                if in_ack && !entered_ack {
                    entered_ack = true;
                    clock.reset_idle();
                }
                clock.tick(made_progress);

                if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                    let _ = child_ref.lock().unwrap_or_else(|p| p.into_inner()).kill();
                    return WatchdogTermination::Cancelled;
                }
                if clock.wall_elapsed() >= cap {
                    let _ = child_ref.lock().unwrap_or_else(|p| p.into_inner()).kill();
                    return WatchdogTermination::CapExceeded;
                }
                if entered_ack {
                    if clock.idle_elapsed() >= ack_cap {
                        let _ = child_ref.lock().unwrap_or_else(|p| p.into_inner()).kill();
                        return WatchdogTermination::AckTimeout;
                    }
                } else if clock.idle_elapsed() >= idle_cap {
                    let _ = child_ref.lock().unwrap_or_else(|p| p.into_inner()).kill();
                    return WatchdogTermination::Stalled;
                }
            }
        });

        if let Some(ref cb) = on_progress {
            cb(0, file_size);
        }

        let mut buf = vec![0u8; SEND_CHUNK_BYTES];
        let mut sent: u64 = 0;
        let mut remaining = file_size;
        let mut broken_pipe = false;
        let mut stream_err: Option<String> = None;

        while remaining > 0 {
            if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                let _ = child.lock().unwrap_or_else(|p| p.into_inner()).kill();
                stream_err = Some("File transfer cancelled".to_string());
                break;
            }
            let to_read = (remaining as usize).min(buf.len());
            let n = match read_retry_eintr(file, &mut buf[..to_read]) {
                Ok(0) => {
                    let _ = child.lock().unwrap_or_else(|p| p.into_inner()).kill();
                    stream_err = Some(format!(
                        "Source file modified during transfer: '{}' shrank (early EOF after {} of {} bytes)",
                        file_path, sent, file_size
                    ));
                    break;
                }
                Ok(n) => n,
                Err(e) => {
                    let _ = child.lock().unwrap_or_else(|p| p.into_inner()).kill();
                    stream_err = Some(format!("Failed to read '{}': {}", file_path, e));
                    break;
                }
            };

            let mut offset = 0usize;
            while offset < n {
                match stdin.write(&buf[offset..n]) {
                    Ok(0) => {
                        broken_pipe = true;
                        break;
                    }
                    Ok(w) => {
                        offset += w;
                        sent += w as u64;
                        remaining -= w as u64;
                        progress_seq.fetch_add(1, Ordering::Release);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {
                        // Child exited early (e.g. peer offline); reap it and
                        // surface its stderr rather than a raw broken pipe.
                        broken_pipe = true;
                        break;
                    }
                    Err(e) => {
                        let _ = child.lock().unwrap_or_else(|p| p.into_inner()).kill();
                        stream_err = Some(format!("Failed to stream file to tailscale CLI: {}", e));
                        break;
                    }
                }
            }
            if broken_pipe || stream_err.is_some() {
                break;
            }
            if let Some(ref cb) = on_progress {
                cb(sent, file_size);
            }
        }

        // Flush and close stdin so the child sees EOF and completes the transfer.
        if stream_err.is_none() && !broken_pipe {
            if let Err(e) = stdin.flush() {
                if e.kind() != std::io::ErrorKind::BrokenPipe {
                    stream_err = Some(format!("Failed to flush stdin to tailscale CLI: {}", e));
                }
            }
        }
        drop(stdin);
        stdin_done.store(true, Ordering::Release);

        // Post-read torn-read check on the exact opened FD before accepting completion.
        if stream_err.is_none() && !broken_pipe {
            match file.metadata() {
                Ok(meta_after) => {
                    if let Err(torn) = verify_file_unchanged(
                        file_path,
                        before_id,
                        snapshot_file_identity(&meta_after),
                    ) {
                        let _ = child.lock().unwrap_or_else(|p| p.into_inner()).kill();
                        stream_err = Some(torn);
                    }
                }
                Err(e) => {
                    let _ = child.lock().unwrap_or_else(|p| p.into_inner()).kill();
                    stream_err = Some(format!(
                        "Failed to re-stat '{}' after send: {}",
                        file_path, e
                    ));
                }
            }
        }

        // Wait for child exit without holding mutex across sleeps so watchdog
        // can terminate a wedged child during final ACK.
        let status = loop {
            let polled = child.lock().unwrap_or_else(|p| p.into_inner()).try_wait();
            match polled {
                Ok(Some(status)) => break Ok(status),
                Ok(None) => std::thread::sleep(std::time::Duration::from_millis(10)),
                Err(e) => {
                    let _ = child.lock().unwrap_or_else(|p| p.into_inner()).kill();
                    break Err(format!("Failed to wait for child: {}", e));
                }
            }
        };
        let _ = done_tx.send(());
        let termination = watchdog.join().unwrap_or(WatchdogTermination::None);
        (stream_err, termination, status)
    });

    match termination {
        WatchdogTermination::Cancelled => {
            return Err("File transfer cancelled (process terminated)".to_string());
        }
        WatchdogTermination::Stalled => {
            return Err(format!(
                "File transfer stalled with no progress for {:?} (process terminated)",
                idle_cap
            ));
        }
        WatchdogTermination::AckTimeout => {
            return Err(format!(
                "Timed out waiting {:?} for Tailscale daemon final ACK (process terminated)",
                ack_cap
            ));
        }
        WatchdogTermination::CapExceeded => {
            return Err(format!(
                "File transfer exceeded overall cap of {:?} (process terminated)",
                cap
            ));
        }
        WatchdogTermination::None => {}
    }

    let (stdout, stdout_truncated) = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let (stderr, _stderr_truncated) = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    if let Some(err) = stream_err {
        return Err(err);
    }
    if stdout_truncated {
        return Err(format!(
            "command '{}' stdout exceeded maximum allowed size ({} bytes)",
            command.get_program().to_string_lossy(),
            MAX_LOCALAPI_BODY_BYTES
        ));
    }
    let status = status?;
    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}

/// Validate a Tailscale `peer_id` before interpolating it into a LocalAPI
/// path segment (`/localapi/v0/file-put/<peer_id>/<filename>`). Rejects empty
/// strings, `.` / `..` traversal segments, path separators, query/fragment
/// delimiters, whitespace, and control characters.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn validate_peer_id(peer_id: &str) -> Result<(), String> {
    if peer_id.is_empty()
        || peer_id == "."
        || peer_id == ".."
        || peer_id.chars().any(|c| {
            matches!(c, '/' | '\\' | '?' | '#' | '\0') || c.is_whitespace() || c.is_control()
        })
    {
        return Err(format!("Invalid Tailscale peer ID '{}'", peer_id));
    }
    Ok(())
}

/// Validate a Tailscale peer name before passing it to `tailscale file cp`.
#[cfg_attr(all(unix, not(target_os = "macos")), allow(dead_code))]
pub(crate) fn validate_cli_peer_name(peer_name: &str) -> Result<(), String> {
    let trimmed = peer_name.trim();
    if trimmed.is_empty()
        || trimmed != peer_name
        || peer_name.starts_with('-')
        || peer_name
            .chars()
            .any(|c| matches!(c, '\0' | '/' | '\\') || c.is_control())
    {
        return Err(format!("Invalid Tailscale peer name '{}'", peer_name));
    }
    Ok(())
}

/// Build the safe argument list for Windows `tailscale file cp`, validating
/// `peer_name` and placing `--` before positional arguments so a leading `-`
/// in `file_path` can never be parsed as a CLI flag.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn windows_send_file_args(
    file_path: &str,
    peer_name: &str,
) -> Result<Vec<String>, String> {
    validate_cli_peer_name(peer_name)?;
    if file_path.is_empty() || file_path.contains('\0') {
        return Err(format!("Invalid source file path '{}'", file_path));
    }
    Ok(vec![
        "file".to_string(),
        "cp".to_string(),
        "--".to_string(),
        file_path.to_string(),
        format!("{}:", peer_name),
    ])
}

/// Whether an error string represents a retryable HTTP 401/403 LocalAPI
/// permission denial (used on macOS/Windows to fall back to the CLI bridge
/// without recording a spurious `"failed"` receipt).
#[cfg_attr(all(unix, not(target_os = "macos")), allow(dead_code))]
fn is_http_auth_error(msg: &str) -> bool {
    msg.contains("Tailscale API error (401)") || msg.contains("Tailscale API error (403)")
}

/// Bounded asynchronous reader capped at `max_bytes` so a misbehaving daemon
/// cannot exhaust memory on control/PUT response reads.
#[allow(dead_code)] // Exercised by Unix unit tests; production uses read_bounded_async_cancellable
async fn read_bounded_async<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    use tokio::io::AsyncReadExt;

    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = reader
            .read(&mut buf)
            .await
            .map_err(|e| format!("Failed to read response: {}", e))?;
        if n == 0 {
            break;
        }
        if out.len().saturating_add(n) > max_bytes {
            return Err(format!(
                "Response body exceeded maximum allowed size ({} bytes)",
                max_bytes
            ));
        }
        out.extend_from_slice(&buf[..n]);
    }
    Ok(out)
}

/// Bounded asynchronous reader with cooperative cancellation, overall timeout,
/// and OS sleep/wake monotonic jump protection (used for Taildrop upload final
/// daemon ACK reads).
#[cfg(unix)]
async fn read_bounded_async_cancellable<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
    timeout: std::time::Duration,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<Vec<u8>, String> {
    use std::sync::atomic::Ordering;
    use tokio::io::AsyncReadExt;

    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    let slice = timeout.min(std::time::Duration::from_millis(250));
    let mut clock = StallWatchdogClock::new(slice);
    loop {
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err("File transfer cancelled".to_string());
        }
        let remaining = timeout.saturating_sub(clock.wall_elapsed());
        if remaining.is_zero() {
            return Err("Timeout reading response from Tailscale daemon".to_string());
        }
        let step = remaining.min(slice);
        match tokio::time::timeout(step, reader.read(&mut buf)).await {
            Ok(Ok(0)) => break,
            Ok(Ok(n)) => {
                clock.tick(true);
                if out.len().saturating_add(n) > max_bytes {
                    return Err(format!(
                        "Response body exceeded maximum allowed size ({} bytes)",
                        max_bytes
                    ));
                }
                out.extend_from_slice(&buf[..n]);
            }
            Ok(Err(e)) => return Err(format!("Failed to read response: {}", e)),
            Err(_) => {
                clock.tick(false);
            }
        }
    }
    Ok(out)
}

/// Per-filename async serializer so concurrent `accept_file` invocations for
/// the same inbox filename (e.g. double-click, webview reload, or auto-accept
/// racing manual accept) execute sequentially instead of streaming twice,
/// publishing collision duplicates, or recording bogus 404 warnings.
struct AcceptSerializer {
    locks: std::sync::Mutex<HashMap<String, std::sync::Weak<tokio::sync::Mutex<()>>>>,
}

impl AcceptSerializer {
    fn new() -> Self {
        Self {
            locks: std::sync::Mutex::new(HashMap::new()),
        }
    }

    fn lock_for(&self, key: &str) -> std::sync::Arc<tokio::sync::Mutex<()>> {
        let mut map = self.locks.lock().unwrap_or_else(|p| p.into_inner());
        map.retain(|_, v| v.strong_count() > 0);
        if let Some(existing) = map.get(key).and_then(|w| w.upgrade()) {
            return existing;
        }
        let mutex = std::sync::Arc::new(tokio::sync::Mutex::new(()));
        map.insert(key.to_string(), std::sync::Arc::downgrade(&mutex));
        mutex
    }
}

static ACCEPT_SERIALIZER: std::sync::LazyLock<AcceptSerializer> =
    std::sync::LazyLock::new(AcceptSerializer::new);

/// RFC 3986 percent-encoding (encode all non-unreserved characters).
// Consumed only by the Unix (Linux/macOS localapi) platform modules and
// their tests; the Windows module shells out to tailscale.exe instead.
#[cfg_attr(not(unix), allow(dead_code))]
fn url_encode(s: &str) -> String {
    let mut encoded = String::with_capacity(s.len() * 3);
    for byte in s.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(byte as char);
            }
            _ => {
                encoded.push_str(&format!("%{:02X}", byte));
            }
        }
    }
    encoded
}

// ============================================================
// HTTP download framing (TD-02: Content-Length enforcement)
// ============================================================

/// Parse the `Content-Length` header from an HTTP response header block
/// (including the status line; header names matched case-insensitively).
///
/// The Tailscale daemon always advertises `Content-Length` on file downloads
/// (localapi `serveFiles` sets it from the file size). A missing, negative,
/// or non-numeric value is therefore an error: falling back to
/// trust-connection-close framing when the header is absent would silently
/// re-admit truncated downloads (TD-02) whenever we are not talking to the
/// daemon we think we are.
// Consumed only by the Unix socket-download paths and their tests.
#[cfg_attr(not(unix), allow(dead_code))]
fn parse_content_length(headers: &str) -> Result<u64, String> {
    for line in headers.lines().skip(1) {
        let mut split = line.splitn(2, ':');
        let name = split.next().unwrap_or("").trim();
        if !name.eq_ignore_ascii_case("content-length") {
            continue;
        }
        let value = split.next().unwrap_or("").trim();
        return value
            .parse::<u64>()
            .map_err(|_| format!("Invalid Content-Length header: {:?}", value));
    }
    Err(
        "Response is missing Content-Length; refusing to trust connection-close framing for a file download"
            .to_string(),
    )
}

/// Verify that a completed HTTP download wrote exactly the number of bytes
/// the response advertised. A short body (connection closed early) is the
/// TD-02 truncated-download case and MUST be treated as an error *before*
/// the caller deletes the file from the daemon inbox. An over-long body
/// (trailing garbage) fails the same equality.
// Consumed only by the Unix socket-download paths and their tests.
#[cfg_attr(not(unix), allow(dead_code))]
fn validate_received_length(advertised: u64, written: u64) -> Result<(), String> {
    if written == advertised {
        Ok(())
    } else {
        Err(format!(
            "Truncated download: received {} of {} advertised bytes before the connection closed",
            written, advertised
        ))
    }
}

/// Read an HTTP/1.0 response from `reader` and stream its body to `writer`,
/// enforcing the advertised `Content-Length` (TD-02).
///
/// The caller has already written the GET request. Non-200 statuses drain
/// the (bounded) error body into the returned message. Header reads are
/// bounded by a 30s timeout; body reads are intentionally unbounded here —
/// the caller's outer accept timeout cancels the whole future if the daemon
/// stalls mid-transfer (matching the pre-TD-02 upload-path semantics).
///
/// Wired into the Linux socket download path; also compiled and unit-tested
/// on macOS so the framing logic is exercised on every Unix CI target.
#[cfg(unix)]
#[cfg_attr(not(test), allow(dead_code))]
async fn read_http_download_async<R, W>(reader: &mut R, writer: &mut W) -> Result<(), String>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    read_http_download_async_with_idle(reader, writer, std::time::Duration::from_secs(30))
        .await
        .map(|_| ())
}

/// Perform an async `read` with an idle timeout guarded against monotonic OS
/// sleep/wake jumps (never lets a single suspend/resume jump expire an active
/// stream before giving it a liveness check window).
#[cfg_attr(target_os = "macos", allow(dead_code))]
async fn async_read_with_sleep_guarded_idle<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut R,
    buf: &mut [u8],
    idle_timeout: std::time::Duration,
    timeout_msg: &str,
) -> Result<std::io::Result<usize>, String> {
    use tokio::io::AsyncReadExt;

    let slice = idle_timeout.min(std::time::Duration::from_secs(5));
    let mut clock = StallWatchdogClock::new(slice);
    loop {
        let remaining = idle_timeout.saturating_sub(clock.idle_elapsed());
        if remaining.is_zero() {
            return Err(timeout_msg.to_string());
        }
        let step = remaining.min(slice);
        match tokio::time::timeout(step, reader.read(buf)).await {
            Ok(res) => return Ok(res),
            Err(_) => {
                clock.tick(false);
            }
        }
    }
}

#[allow(dead_code)] // Wrapper used by Unix framing tests; production uses *_in_dir
async fn read_http_download_async_with_idle<R, W>(
    reader: &mut R,
    writer: &mut W,
    idle_timeout: std::time::Duration,
) -> Result<u64, String>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    read_http_download_async_with_idle_in_dir(reader, writer, idle_timeout, None).await
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
async fn read_http_download_async_with_idle_in_dir<R, W>(
    reader: &mut R,
    writer: &mut W,
    idle_timeout: std::time::Duration,
    dest_dir: Option<&std::path::Path>,
) -> Result<u64, String>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::AsyncWriteExt;

    let mut header_buf: Vec<u8> = Vec::new();
    let mut temp_buf = [0u8; 4096];
    let header_end = loop {
        let n = async_read_with_sleep_guarded_idle(
            reader,
            &mut temp_buf,
            idle_timeout,
            "Timeout reading response headers",
        )
        .await?
        .map_err(|e| format!("Failed to read response: {}", e))?;
        if n == 0 {
            return Err("Connection closed before headers received".to_string());
        }
        header_buf.extend_from_slice(&temp_buf[..n]);
        if let Some(pos) = header_buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if header_buf.len() > 65536 {
            return Err("Response headers too large".to_string());
        }
    };

    let headers = String::from_utf8_lossy(&header_buf[..header_end]).to_string();
    let status_line = headers.lines().next().unwrap_or("");
    let status_code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    if status_code != 200 {
        let mut err_body = header_buf[header_end + 4..].to_vec();
        loop {
            let n = match async_read_with_sleep_guarded_idle(
                reader,
                &mut temp_buf,
                idle_timeout,
                "Timeout reading error body",
            )
            .await
            {
                Ok(Ok(n)) => n,
                Ok(Err(e)) => return Err(format!("Failed to read error body: {}", e)),
                Err(_) => break,
            };
            if n == 0 {
                break;
            }
            err_body.extend_from_slice(&temp_buf[..n]);
            if err_body.len() > 65536 {
                break;
            }
        }
        return Err(format!(
            "Tailscale API error ({}): {}",
            status_code,
            String::from_utf8_lossy(&err_body)
        ));
    }

    let advertised = parse_content_length(&headers)?;
    if let Some(dir) = dest_dir {
        check_local_free_space(dir, advertised)?;
    }

    let mut written: u64 = 0;
    let body_start = header_end + 4;
    if body_start < header_buf.len() {
        let prefix: &[u8] = &header_buf[body_start..];
        writer
            .write_all(prefix)
            .await
            .map_err(|e| format!("Failed to write to file: {}", e))?;
        written += prefix.len() as u64;
    }
    loop {
        let n = async_read_with_sleep_guarded_idle(
            reader,
            &mut temp_buf,
            idle_timeout,
            "Timeout reading response body",
        )
        .await?
        .map_err(|e| format!("Failed to read response body: {}", e))?;
        if n == 0 {
            break;
        }
        writer
            .write_all(&temp_buf[..n])
            .await
            .map_err(|e| format!("Failed to write to file: {}", e))?;
        written += n as u64;
    }

    // Finding #1: drain Tokio's buffered/background file writes before
    // checking length or returning success.
    writer
        .flush()
        .await
        .map_err(|e| format!("Failed to flush downloaded file: {}", e))?;

    validate_received_length(advertised, written)?;
    Ok(written)
}

/// Async twin of [`reserve_unique_file`] (Finding #15).
#[cfg_attr(target_os = "macos", allow(dead_code))]
async fn reserve_unique_file_async(
    dir: &std::path::Path,
    name: &str,
) -> Result<(tokio::fs::File, std::path::PathBuf), String> {
    let mut attempt: u32 = 0;
    loop {
        while attempt < 1000 && !path_slot_is_free(&candidate_save_path(dir, name, attempt)) {
            attempt += 1;
        }
        let candidate = candidate_save_path(dir, name, attempt);
        match tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
            .await
        {
            Ok(file) => return Ok((file, candidate)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                attempt = attempt.saturating_add(1);
            }
            Err(e) => {
                return Err(format!(
                    "Failed to create file '{}': {}",
                    candidate.display(),
                    e
                ))
            }
        }
    }
}

/// Record setup failures before the platform stream pipeline owns the receive.
pub(crate) fn record_inbox_receive_error(
    name: &str,
    message: String,
    receive_id: Option<&str>,
    landing_id: Option<&str>,
) -> String {
    crate::receipts::ReceiptStore::record_failed_with_landing(
        name,
        &message,
        crate::receipts::ReceiptStore::classify_recovery(&message),
        receive_id.map(str::to_string),
        crate::receipts::ReceiptStore::resolve_arrival_id_for_failure(name, landing_id),
    );
    message
}

/// Audit Bug #10: record durable local publication separately from daemon inbox
/// `DELETE` acknowledgement. When `DELETE` succeeds, consumes the arrival and
/// records a clean `"saved"` receipt. When `DELETE` fails, retains a
/// `PendingInboxAck` (keeping the arrival identity alive) and records `"saved"`
/// with a non-fatal cleanup warning so subsequent polls/accepts retry `DELETE`
/// ONLY without re-downloading or publishing a duplicate collision copy.
#[allow(dead_code)] // Convenience wrapper used by callers without publish warnings
fn finalize_durable_landing_with_delete(
    safe_name: &str,
    save_path: &std::path::Path,
    verified_bytes: u64,
    receive_id: Option<String>,
    landing_id: Option<&str>,
    delete_res: Result<(), String>,
) -> String {
    finalize_durable_landing_with_delete_and_warning(
        safe_name,
        save_path,
        verified_bytes,
        receive_id,
        landing_id,
        delete_res,
        None,
    )
}

/// Like [`finalize_durable_landing_with_delete`], optionally preserving a
/// non-fatal `publish_warning` (e.g. post-rename parent directory sync failure
/// after `rename` already safely published the file on disk) so the file is
/// still marked saved and acknowledged via `DELETE` / `PendingInboxAck`.
fn finalize_durable_landing_with_delete_and_warning(
    safe_name: &str,
    save_path: &std::path::Path,
    verified_bytes: u64,
    receive_id: Option<String>,
    landing_id: Option<&str>,
    delete_res: Result<(), String>,
    publish_warning: Option<String>,
) -> String {
    let save_path_str = save_path.to_string_lossy().to_string();
    match delete_res {
        Ok(()) => {
            let resolved_lid = crate::receipts::ReceiptStore::take_active_inbox_arrival(
                safe_name,
                verified_bytes,
                landing_id,
            );
            crate::receipts::ReceiptStore::clear_pending_inbox_ack(
                safe_name,
                &save_path_str,
                resolved_lid.as_deref().or(landing_id),
            );
            if let Some(warn) = publish_warning {
                crate::receipts::ReceiptStore::record_saved_with_landing_and_warning(
                    safe_name,
                    &save_path_str,
                    verified_bytes,
                    None,
                    receive_id,
                    resolved_lid,
                    Some(warn),
                );
            } else {
                crate::receipts::ReceiptStore::record_saved_with_landing(
                    safe_name,
                    &save_path_str,
                    verified_bytes,
                    None,
                    receive_id,
                    resolved_lid,
                );
            }
        }
        Err(del_err) => {
            log::warn!(
                "Saved '{}' durably at '{}', but failed to acknowledge/delete from Tailscale inbox (will retry cleanup without re-downloading): {}",
                safe_name,
                save_path_str,
                del_err
            );
            let retained_lid = crate::receipts::ReceiptStore::resolve_arrival_id_for_failure(
                safe_name, landing_id,
            );
            crate::receipts::ReceiptStore::record_pending_inbox_ack(
                safe_name,
                verified_bytes,
                &save_path_str,
                receive_id.clone(),
                retained_lid.clone(),
            );
            let warning = match publish_warning {
                Some(pub_warn) => format!(
                    "{}; Tailscale inbox cleanup also failed (will retry): {}",
                    pub_warn, del_err
                ),
                None => format!(
                    "Saved locally, but Tailscale inbox cleanup failed (will retry): {}",
                    del_err
                ),
            };
            crate::receipts::ReceiptStore::record_saved_with_landing_and_warning(
                safe_name,
                &save_path_str,
                verified_bytes,
                None,
                receive_id,
                retained_lid,
                Some(warning),
            );
        }
    }
    save_path_str
}

/// Audit Bug #10: if `(safe_name, landing_id)` is already durably saved locally
/// and only waiting for daemon `DELETE` cleanup, retry `DELETE` ONLY without
/// re-downloading or publishing a collision duplicate.
fn try_retry_pending_inbox_ack_sync(
    safe_name: &str,
    landing_id: Option<&str>,
    receive_id: Option<&str>,
    do_delete: impl FnOnce() -> Result<(), String>,
) -> Option<String> {
    let pending = crate::receipts::ReceiptStore::find_pending_inbox_ack(safe_name, landing_id)?;
    if !std::path::Path::new(&pending.saved_path).is_file() {
        return None;
    }
    match do_delete() {
        Ok(()) => {
            let ack_lid = pending.arrival_id.as_deref().or(landing_id);
            crate::receipts::ReceiptStore::clear_pending_inbox_ack(
                safe_name,
                &pending.saved_path,
                ack_lid,
            );
            crate::receipts::ReceiptStore::resolve_saved_pending_ack(
                safe_name,
                &pending.saved_path,
                receive_id,
                ack_lid,
            );
        }
        Err(e) => {
            log::warn!(
                "Pending inbox DELETE retry for '{}' still failed (file remains saved at '{}'): {}",
                safe_name,
                pending.saved_path,
                e
            );
        }
    }
    Some(pending.saved_path)
}

#[allow(dead_code)] // Used on Linux/Windows async paths and tests
async fn try_retry_pending_inbox_ack_async<F, Fut>(
    safe_name: &str,
    landing_id: Option<&str>,
    receive_id: Option<&str>,
    do_delete: F,
) -> Option<String>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    let pending = crate::receipts::ReceiptStore::find_pending_inbox_ack(safe_name, landing_id)?;
    if !std::path::Path::new(&pending.saved_path).is_file() {
        return None;
    }
    match do_delete().await {
        Ok(()) => {
            let ack_lid = pending.arrival_id.as_deref().or(landing_id);
            crate::receipts::ReceiptStore::clear_pending_inbox_ack(
                safe_name,
                &pending.saved_path,
                ack_lid,
            );
            crate::receipts::ReceiptStore::resolve_saved_pending_ack(
                safe_name,
                &pending.saved_path,
                receive_id,
                ack_lid,
            );
        }
        Err(e) => {
            log::warn!(
                "Pending inbox DELETE retry for '{}' still failed (file remains saved at '{}'): {}",
                safe_name,
                pending.saved_path,
                e
            );
        }
    }
    Some(pending.saved_path)
}

/// Parse an authoritative expected byte size for `name` from a LocalAPI
/// `/localapi/v0/files/` JSON listing (Plan Review R1 Note 3: upstream
/// `tailscale debug localapi` ignores `io.Copy` write errors, so exit 0 alone
/// does not guarantee a complete download without an independent size check).
#[allow(dead_code)] // Used by CLI LocalAPI bridge on macOS/Windows & tests
fn expected_size_from_localapi_listing(body: &[u8], name: &str) -> Result<u64, String> {
    let trimmed = String::from_utf8_lossy(body);
    if trimmed.trim() == "null" || trimmed.trim().is_empty() {
        return Err(format!("File '{}' is not in the Tailscale inbox", name));
    }
    let files: Vec<IncomingFile> = serde_json::from_slice(body)
        .map_err(|e| format!("Invalid LocalAPI file listing JSON: {}", e))?;
    files
        .into_iter()
        .find(|f| f.name == name)
        .map(|f| f.size)
        .ok_or_else(|| format!("File '{}' is not in the Tailscale inbox", name))
}

/// Stream a capped, cancellable child command's stdout directly to `dest_file`
/// without buffering the entire file in memory. Returns `(bytes_written, status, stderr)`.
#[allow(dead_code)] // Used by CLI LocalAPI bridge on macOS/Windows & tests
fn run_command_stdout_to_file_capped(
    cmd: std::process::Command,
    dest_file: &mut std::fs::File,
    cap: std::time::Duration,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<(u64, std::process::ExitStatus, String), String> {
    run_command_stdout_to_file_capped_with_idle(cmd, dest_file, cap, None, cancel)
}

/// Like [`run_command_stdout_to_file_capped`], with an optional per-chunk idle
/// progress timeout (`idle_cap`) so healthy large transfers can run up to
/// `cap` (e.g. 3600s) while wedged processes terminate promptly.
#[allow(dead_code)] // Used by CLI LocalAPI bridge on macOS/Windows & tests
fn run_command_stdout_to_file_capped_with_idle(
    mut cmd: std::process::Command,
    dest_file: &mut std::fs::File,
    cap: std::time::Duration,
    idle_cap: Option<std::time::Duration>,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<(u64, std::process::ExitStatus, String), String> {
    use std::io::Write;
    use std::process::Stdio;
    use std::sync::atomic::{AtomicU64, Ordering};

    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        return Err("tailscale debug localapi cancelled before spawn".to_string());
    }

    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to spawn command: {}", e))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| "Failed to capture command stdout".to_string())?;
    let stderr_pipe = child.stderr.take();
    let stderr_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut s) = stderr_pipe {
            let mut chunk = [0u8; 4096];
            loop {
                match read_retry_eintr(&mut s, &mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        let room = 65536usize.saturating_sub(buf.len());
                        if room > 0 {
                            buf.extend_from_slice(&chunk[..n.min(room)]);
                        }
                    }
                    Err(_) => break,
                }
            }
        }
        String::from_utf8_lossy(&buf).to_string()
    });

    let child = std::sync::Mutex::new(child);
    let progress_seq = AtomicU64::new(0);
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let (written, io_err, timed_out, status) = std::thread::scope(|scope| {
        // The stdout read can block indefinitely. Keep the child accessible to
        // a scoped watchdog so expiry/cancellation/idle stall closes its pipe
        // even while the reader is blocked. Uses StallWatchdogClock to guard
        // against Windows/macOS monotonic sleep/wake jumps.
        let child_ref = &child;
        let progress_ref = &progress_seq;
        let poll_interval = std::time::Duration::from_millis(25);
        let watchdog = scope.spawn(move || {
            let mut clock = StallWatchdogClock::new(poll_interval);
            let mut seen_seq = 0u64;
            loop {
                if done_rx.recv_timeout(poll_interval).is_ok() {
                    return false;
                }
                let cur_seq = progress_ref.load(Ordering::Acquire);
                let made_progress = cur_seq != seen_seq;
                if made_progress {
                    seen_seq = cur_seq;
                }
                clock.tick(made_progress);
                let idle_expired = idle_cap.is_some_and(|idle| clock.idle_elapsed() >= idle);
                if cancel.is_some_and(|c| c.load(Ordering::Acquire))
                    || clock.wall_elapsed() >= cap
                    || idle_expired
                {
                    let _ = child_ref.lock().unwrap_or_else(|p| p.into_inner()).kill();
                    return true;
                }
            }
        });

        let mut written: u64 = 0;
        let mut buf = [0u8; 64 * 1024];
        let io_err = loop {
            match read_retry_eintr(&mut stdout, &mut buf) {
                Ok(0) => break None,
                Ok(n) => {
                    progress_seq.fetch_add(1, Ordering::Release);
                    if let Err(e) = dest_file.write_all(&buf[..n]) {
                        let _ = child.lock().unwrap_or_else(|p| p.into_inner()).kill();
                        break Some(format!("Failed to write temporary receive file: {}", e));
                    }
                    written += n as u64;
                }
                Err(e) => {
                    let _ = child.lock().unwrap_or_else(|p| p.into_inner()).kill();
                    break Some(format!(
                        "Failed to read tailscale debug localapi output: {}",
                        e
                    ));
                }
            }
        };

        // EOF does not imply exit. Poll without holding the mutex between
        // calls, allowing the watchdog to terminate a child that closed stdout.
        let status = loop {
            let polled = child.lock().unwrap_or_else(|p| p.into_inner()).try_wait();
            match polled {
                Ok(Some(status)) => break Ok(status),
                Ok(None) => std::thread::sleep(std::time::Duration::from_millis(10)),
                Err(e) => {
                    let _ = child.lock().unwrap_or_else(|p| p.into_inner()).kill();
                    break Err(format!("Failed to wait for command: {}", e));
                }
            }
        };
        let _ = done_tx.send(());
        let timed_out = watchdog.join().unwrap_or(false);
        (written, io_err, timed_out, status)
    });
    let stderr = stderr_handle.join().unwrap_or_default();
    if let Some(err) = io_err {
        return Err(err);
    }
    if timed_out {
        return Err(
            "tailscale debug localapi timed out or was cancelled (process terminated)".to_string(),
        );
    }
    let status = status?;
    Ok((written, status, stderr))
}

/// Non-destructive CLI LocalAPI bridge for listing pending files via
/// `tailscale debug localapi GET /localapi/v0/files/` (Audit Bug #1).
/// Never invokes destructive `tailscale file get`; fails closed with an
/// actionable error if the CLI does not support `debug localapi`.
#[allow(dead_code)] // Used on macOS/Windows & tests
fn cli_localapi_list_with(
    run_cmd: impl FnOnce(&[&str]) -> Result<std::process::Output, String>,
) -> Result<Vec<u8>, String> {
    let output = run_cmd(&["debug", "localapi", "GET", "/localapi/v0/files/"]).map_err(|e| {
        format!(
            "LocalAPI unavailable and tailscale debug localapi failed: {}",
            e
        )
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "Tailscale LocalAPI socket/pipe is unavailable and `tailscale debug localapi` failed (update Tailscale or enable LocalAPI access): {}",
            stderr.trim()
        ));
    }
    // Validate JSON shape (or `null` / empty) so an error message on stdout is
    // never mistaken for an empty listing.
    let body_str = String::from_utf8_lossy(&output.stdout);
    let trimmed = body_str.trim();
    if !trimmed.is_empty() && trimmed != "null" {
        serde_json::from_slice::<Vec<IncomingFile>>(&output.stdout).map_err(|e| {
            format!(
                "tailscale debug localapi returned invalid file listing JSON: {}",
                e
            )
        })?;
    }
    Ok(output.stdout)
}

/// Non-destructive CLI LocalAPI bridge for accepting a single named file
/// (Audit Bug #1 + Plan Review R1 Blocker 2 & Note 3 + Bug #10):
/// 1. Retries `DELETE`-only if a prior durable publish is awaiting ack.
/// 2. Queries `/localapi/v0/files/` for the authoritative expected `Size`.
/// 3. Streams `GET /localapi/v0/files/<encoded>` into a private temp file.
/// 4. Verifies exact written & on-disk byte count == expected `Size`, calls
///    `flush()` + `sync_all()`.
/// 5. Durably publishes (`publish_file_durable_sync` — Unix dir fsync /
///    Windows `MoveFileExW(MOVEFILE_WRITE_THROUGH)` + published file flush),
///    propagating any durability error BEFORE `DELETE`.
/// 6. Issues `DELETE /localapi/v0/files/<encoded>` only after durable publish,
///    retaining `PendingInboxAck` on `DELETE` failure.
#[allow(dead_code, clippy::too_many_arguments)] // Used on macOS/Windows & tests
fn cli_localapi_accept_durable_with(
    name: &str,
    save_dir: &str,
    receive_id: Option<String>,
    landing_id: Option<&str>,
    cancel: Option<&std::sync::atomic::AtomicBool>,
    run_list: impl FnOnce() -> Result<Vec<u8>, String>,
    run_get_to_file: impl FnOnce(&str, &mut std::fs::File) -> Result<u64, String>,
    run_publish: impl FnOnce(&std::path::Path, &std::path::Path, &std::path::Path) -> Result<(), String>,
    mut run_delete: impl FnMut(&str) -> Result<(), String>,
) -> Result<String, String> {
    use std::io::Write;
    use std::sync::atomic::Ordering;

    let safe_name = std::path::Path::new(name)
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| "Invalid filename".to_string())?;
    let api_path = format!("/localapi/v0/files/{}", url_encode(name));
    let arrival_for_failure =
        crate::receipts::ReceiptStore::resolve_arrival_id_for_failure(safe_name, landing_id);

    // Bug #10 fast path: if this exact arrival was already durably published
    // and only daemon DELETE failed earlier, retry DELETE ONLY.
    if let Some(saved_path) =
        try_retry_pending_inbox_ack_sync(safe_name, landing_id, receive_id.as_deref(), || {
            run_delete(&api_path)
        })
    {
        return Ok(saved_path);
    }

    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        let msg = "accept_file timed out".to_string();
        crate::receipts::ReceiptStore::record_failed_with_landing(
            safe_name,
            &msg,
            crate::receipts::Recovery::Inbox,
            receive_id,
            arrival_for_failure,
        );
        return Err(msg);
    }

    let dir_path = std::path::Path::new(save_dir);
    if let Err(e) = std::fs::create_dir_all(dir_path) {
        let msg = format!(
            "Cannot create save directory '{}': {}",
            dir_path.display(),
            e
        );
        crate::receipts::ReceiptStore::record_failed_with_landing(
            safe_name,
            &msg,
            crate::receipts::Recovery::Inbox,
            receive_id,
            arrival_for_failure,
        );
        return Err(msg);
    }

    let listing_body = match run_list() {
        Ok(b) => b,
        Err(e) => {
            crate::receipts::ReceiptStore::record_failed_with_landing(
                safe_name,
                &e,
                crate::receipts::Recovery::Inbox,
                receive_id,
                arrival_for_failure,
            );
            return Err(e);
        }
    };
    let expected_size = match expected_size_from_localapi_listing(&listing_body, name) {
        Ok(sz) => sz,
        Err(e) => {
            crate::receipts::ReceiptStore::record_failed_with_landing(
                safe_name,
                &e,
                crate::receipts::Recovery::Inbox,
                receive_id,
                arrival_for_failure,
            );
            return Err(e);
        }
    };

    // Pre-flight local free space & FAT32 4 GiB limit check before streaming byte 1.
    if let Err(e) = check_local_free_space(dir_path, expected_size) {
        crate::receipts::ReceiptStore::record_failed_with_landing(
            safe_name,
            &e,
            crate::receipts::Recovery::Inbox,
            receive_id,
            arrival_for_failure,
        );
        return Err(e);
    }

    let tmp_path = dir_path.join(format!(".taildrop-recv-{:016x}", timestamp_tag()));
    let mut tmp_opts = std::fs::OpenOptions::new();
    tmp_opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        tmp_opts.mode(0o600);
    }
    let mut tmp_file = match tmp_opts.open(&tmp_path) {
        Ok(f) => f,
        Err(e) => {
            let msg = format!(
                "Failed to create temporary receive file '{}': {}",
                tmp_path.display(),
                e
            );
            crate::receipts::ReceiptStore::record_failed_with_landing(
                safe_name,
                &msg,
                crate::receipts::Recovery::Inbox,
                receive_id,
                arrival_for_failure,
            );
            return Err(msg);
        }
    };

    let download_res: Result<u64, String> = (|| {
        let written = run_get_to_file(&api_path, &mut tmp_file)?;
        if written != expected_size {
            return Err(format!(
                "Truncated download from tailscale debug localapi: expected {} bytes, received {}",
                expected_size, written
            ));
        }
        tmp_file
            .flush()
            .map_err(|e| format!("Failed to flush temporary file: {}", e))?;
        tmp_file
            .sync_all()
            .map_err(|e| format!("Failed to sync temporary file: {}", e))?;
        let actual = tmp_file
            .metadata()
            .map_err(|e| format!("Failed to stat temporary file: {}", e))?
            .len();
        if actual != expected_size {
            return Err(format!(
                "Truncated write on disk: expected {} bytes, got {}",
                expected_size, actual
            ));
        }
        Ok(actual)
    })();

    drop(tmp_file);

    let verified_bytes = match download_res {
        Ok(b) => b,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_path);
            crate::receipts::ReceiptStore::record_failed_with_landing(
                safe_name,
                &e,
                crate::receipts::Recovery::Inbox,
                receive_id,
                arrival_for_failure,
            );
            return Err(e);
        }
    };

    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        let _ = std::fs::remove_file(&tmp_path);
        let msg = "accept_file timed out".to_string();
        crate::receipts::ReceiptStore::record_failed_with_landing(
            safe_name,
            &msg,
            crate::receipts::Recovery::Inbox,
            receive_id,
            arrival_for_failure,
        );
        return Err(msg);
    }

    let (placeholder, save_path) = match reserve_unique_file(dir_path, safe_name) {
        Ok(pair) => pair,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_path);
            crate::receipts::ReceiptStore::record_failed_with_landing(
                safe_name,
                &e,
                crate::receipts::Recovery::Inbox,
                receive_id,
                arrival_for_failure,
            );
            return Err(e);
        }
    };
    drop(placeholder);

    let mut publish_warning: Option<String> = None;
    if let Err(e) = run_publish(&tmp_path, &save_path, dir_path) {
        // Only remove `save_path` and fail if `tmp_path` still exists (i.e.
        // rename failed before moving `tmp_path` onto `save_path`). If
        // `tmp_path` is gone and `save_path` is published on disk, rename
        // succeeded and only post-rename directory sync failed: treat as a
        // non-fatal warning, mark saved, and proceed to DELETE / PendingInboxAck
        // so the inbox entry is never left unacknowledged.
        let tmp_still_present = std::fs::symlink_metadata(&tmp_path).is_ok();
        let dest_published = !tmp_still_present && std::fs::symlink_metadata(&save_path).is_ok();
        if dest_published {
            log::warn!(
                "Published '{}' to '{}' but post-rename directory sync failed (proceeding to inbox DELETE): {}",
                safe_name,
                save_path.display(),
                e
            );
            publish_warning = Some(format!(
                "Saved locally, but post-rename directory sync failed: {}",
                e
            ));
        } else {
            if tmp_still_present {
                let _ = std::fs::remove_file(&tmp_path);
                let _ = std::fs::remove_file(&save_path);
            }
            crate::receipts::ReceiptStore::record_failed_with_landing(
                safe_name,
                &e,
                crate::receipts::Recovery::Inbox,
                receive_id,
                arrival_for_failure,
            );
            return Err(e);
        }
    }

    let delete_res = run_delete(&api_path);
    Ok(finalize_durable_landing_with_delete_and_warning(
        safe_name,
        &save_path,
        verified_bytes,
        receive_id,
        landing_id,
        delete_res,
        publish_warning,
    ))
}

/// Durable async receive pipeline (Findings #1, #13, Audit Bugs #1, #10, #23):
/// receives into a private `0600` temp file in `dir_path`, awaits `flush` +
/// `sync_all` + on-disk length verification, durably publishes onto an
/// exclusively reserved unique name (`publish_file_durable_sync` — Unix dir
/// sync / Windows `MoveFileExW(MOVEFILE_WRITE_THROUGH)` + published file flush)
/// BEFORE calling `on_published` (`DELETE`). Records `landing_id` on failed
/// receipts and retains `PendingInboxAck` on `DELETE` failure without
/// re-downloading.
#[cfg_attr(not(all(unix, not(target_os = "macos"))), allow(dead_code))]
#[allow(clippy::too_many_arguments)]
async fn receive_http_stream_durable_async_with_landing<R, F, Fut>(
    dir_path: &std::path::Path,
    safe_name: &str,
    receive_id: Option<String>,
    landing_id: Option<String>,
    idle_timeout: std::time::Duration,
    overall_cap: std::time::Duration,
    reader: R,
    on_published: F,
) -> Result<String, String>
where
    R: tokio::io::AsyncRead + Unpin,
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    receive_http_stream_durable_async_inner(
        dir_path,
        safe_name,
        receive_id,
        landing_id,
        idle_timeout,
        overall_cap,
        reader,
        on_published,
        false,
    )
    .await
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
#[allow(clippy::too_many_arguments)]
async fn receive_http_stream_durable_async_inner<R, F, Fut>(
    dir_path: &std::path::Path,
    safe_name: &str,
    receive_id: Option<String>,
    landing_id: Option<String>,
    idle_timeout: std::time::Duration,
    overall_cap: std::time::Duration,
    mut reader: R,
    on_published: F,
    suppress_auth_failure_receipt: bool,
) -> Result<String, String>
where
    R: tokio::io::AsyncRead + Unpin,
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    use tokio::io::AsyncWriteExt;

    let arrival_for_failure = crate::receipts::ReceiptStore::resolve_arrival_id_for_failure(
        safe_name,
        landing_id.as_deref(),
    );

    let tmp_path = dir_path.join(format!(".taildrop-recv-{:016x}", timestamp_tag()));
    let mut tmp_opts = tokio::fs::OpenOptions::new();
    tmp_opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        tmp_opts.mode(0o600);
    }
    let mut tmp_file = match tmp_opts.open(&tmp_path).await {
        Ok(f) => f,
        Err(e) => {
            let msg = format!(
                "Failed to create temporary receive file '{}': {}",
                tmp_path.display(),
                e
            );
            crate::receipts::ReceiptStore::record_failed_with_landing(
                safe_name,
                &msg,
                crate::receipts::ReceiptStore::classify_recovery(&msg),
                receive_id,
                arrival_for_failure,
            );
            return Err(msg);
        }
    };

    let io_result: Result<u64, String> = match tokio::time::timeout(overall_cap, async {
        let expected = read_http_download_async_with_idle_in_dir(
            &mut reader,
            &mut tmp_file,
            idle_timeout,
            Some(dir_path),
        )
        .await?;
        tmp_file
            .flush()
            .await
            .map_err(|e| format!("Failed to flush temporary file: {}", e))?;
        tmp_file
            .sync_all()
            .await
            .map_err(|e| format!("Failed to sync temporary file: {}", e))?;
        let actual = tmp_file
            .metadata()
            .await
            .map_err(|e| format!("Failed to stat temporary file: {}", e))?
            .len();
        if actual != expected {
            return Err(format!(
                "Truncated write: expected {} bytes on disk, got {}",
                expected, actual
            ));
        }
        Ok(expected)
    })
    .await
    {
        Ok(res) => res,
        Err(_) => Err("accept_file timed out".to_string()),
    };

    // Wait for any in-flight Tokio blocking I/O on `tmp_file` to settle and
    // close the underlying OS file handle BEFORE unlinking or renaming
    // `tmp_path` (prevents `ERROR_SHARING_VIOLATION` temp-file leaks on
    // Windows timeout).
    let std_tmp = tmp_file.into_std().await;
    drop(std_tmp);

    let verified_bytes = match io_result {
        Ok(bytes) => bytes,
        Err(e) => {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            if !(suppress_auth_failure_receipt && is_http_auth_error(&e)) {
                crate::receipts::ReceiptStore::record_failed_with_landing(
                    safe_name,
                    &e,
                    crate::receipts::ReceiptStore::classify_recovery(&e),
                    receive_id,
                    arrival_for_failure,
                );
            }
            return Err(e);
        }
    };

    let (placeholder, save_path) = match reserve_unique_file_async(dir_path, safe_name).await {
        Ok(pair) => pair,
        Err(e) => {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            crate::receipts::ReceiptStore::record_failed_with_landing(
                safe_name,
                &e,
                crate::receipts::ReceiptStore::classify_recovery(&e),
                receive_id,
                arrival_for_failure,
            );
            return Err(e);
        }
    };
    drop(placeholder);

    let tmp_for_pub = tmp_path.clone();
    let dst_for_pub = save_path.clone();
    let dir_for_pub = dir_path.to_path_buf();
    let pub_res: Result<(), (bool, String)> = tokio::task::spawn_blocking(move || {
        publish_file_durable_sync(&tmp_for_pub, &dst_for_pub, &dir_for_pub).map_err(|e| {
            (
                e.is_post_rename(),
                format!(
                    "Failed to durably publish '{}': {}",
                    dst_for_pub.display(),
                    e
                ),
            )
        })
    })
    .await
    .map_err(|e| (false, format!("Publish durability task failed: {}", e)))
    .and_then(|r| r);
    let mut publish_warning: Option<String> = None;
    if let Err((post_rename, e)) = pub_res {
        if post_rename {
            // `rename` already atomically published the verified, `sync_all`'d
            // file onto `save_path`. Log a non-fatal durability warning, mark
            // saved, and proceed to inbox `DELETE` / `PendingInboxAck` so the
            // file is never left unacknowledged in the daemon inbox.
            log::warn!(
                "Published '{}' to '{}' but post-rename directory sync failed (proceeding to inbox DELETE): {}",
                safe_name,
                save_path.display(),
                e
            );
            publish_warning = Some(format!(
                "Saved locally, but post-rename directory sync failed: {}",
                e
            ));
        } else {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            let _ = tokio::fs::remove_file(&save_path).await;
            crate::receipts::ReceiptStore::record_failed_with_landing(
                safe_name,
                &e,
                crate::receipts::ReceiptStore::classify_recovery(&e),
                receive_id,
                arrival_for_failure,
            );
            return Err(e);
        }
    }

    let delete_res = on_published().await;

    Ok(finalize_durable_landing_with_delete_and_warning(
        safe_name,
        &save_path,
        verified_bytes,
        receive_id,
        landing_id.as_deref(),
        delete_res,
        publish_warning,
    ))
}

#[cfg(all(test, unix))]
#[allow(clippy::too_many_arguments)]
async fn receive_http_stream_durable_async<R, F, Fut>(
    dir_path: &std::path::Path,
    safe_name: &str,
    receive_id: Option<String>,
    idle_timeout: std::time::Duration,
    overall_cap: std::time::Duration,
    reader: R,
    on_published: F,
) -> Result<String, String>
where
    R: tokio::io::AsyncRead + Unpin,
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    receive_http_stream_durable_async_with_landing(
        dir_path,
        safe_name,
        receive_id,
        None,
        idle_timeout,
        overall_cap,
        reader,
        || async move {
            on_published().await;
            Ok(())
        },
    )
    .await
}

#[allow(dead_code)]
type CoalesceTx = tokio::sync::broadcast::Sender<Result<Vec<u8>, String>>;

/// Coalesces concurrent inbox listing/drain calls for the same key so
/// overlapping polls and focus catch-ups share a single active operation
/// instead of piling up blocked handles (Finding #11).
#[allow(dead_code)]
struct IncomingCoalescer {
    inflight: std::sync::Mutex<HashMap<String, CoalesceTx>>,
}

#[allow(dead_code)]
impl IncomingCoalescer {
    fn new() -> Self {
        Self {
            inflight: std::sync::Mutex::new(HashMap::new()),
        }
    }

    async fn run<F, Fut>(&self, key: &str, op: F) -> Result<Vec<u8>, String>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<Vec<u8>, String>>,
    {
        let existing = {
            let mut map = self.inflight.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(tx) = map.get(key) {
                Some(tx.subscribe())
            } else {
                let (tx, _) = tokio::sync::broadcast::channel(1);
                map.insert(key.to_string(), tx);
                None
            }
        };

        if let Some(mut rx) = existing {
            return match rx.recv().await {
                Ok(res) => res,
                Err(_) => Err("Coalesced incoming files request dropped".to_string()),
            };
        }

        struct Guard<'a> {
            coalescer: &'a IncomingCoalescer,
            key: String,
            armed: bool,
        }
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                if !self.armed {
                    return;
                }
                let mut map = self
                    .coalescer
                    .inflight
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                map.remove(&self.key);
            }
        }
        let mut guard = Guard {
            coalescer: self,
            key: key.to_string(),
            armed: true,
        };

        let result = op().await;
        let tx = {
            let mut map = self.inflight.lock().unwrap_or_else(|p| p.into_inner());
            let tx = map.remove(key);
            // Another caller may install the next operation as soon as this
            // lock is released. Our drop guard must not remove its entry.
            guard.armed = false;
            tx
        };
        if let Some(tx) = tx {
            let _ = tx.send(result.clone());
        }
        result
    }
}

/// Bounded synchronous stream reader with overall wall-clock deadline and
/// maximum byte cap (Finding #14 for Unix control/listing/DELETE sockets),
/// retrying transparently on `EINTR` (`ErrorKind::Interrupted`).
#[cfg(unix)]
#[cfg_attr(all(unix, not(target_os = "macos")), allow(dead_code))]
fn read_bounded_sync<R: std::io::Read>(
    reader: &mut R,
    max_bytes: usize,
    deadline: std::time::Instant,
) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        if std::time::Instant::now() >= deadline {
            return Err("Timeout reading response".to_string());
        }
        let n = read_retry_eintr(reader, &mut buf).map_err(|e| format!("read: {}", e))?;
        if n == 0 {
            break;
        }
        if out.len().saturating_add(n) > max_bytes {
            return Err(format!(
                "Response body exceeded maximum allowed size ({} bytes)",
                max_bytes
            ));
        }
        out.extend_from_slice(&buf[..n]);
    }
    Ok(out)
}

/// Synchronous counterpart of [`read_http_download_async`] used by the macOS
/// platform module (its accept path runs inside `spawn_blocking`). Same
/// framing and the same TD-02 Content-Length enforcement; response timeouts
/// come from the caller's stream-level read timeout.
///
/// Wired into the macOS socket download path; also compiled and unit-tested
/// on Linux so the framing logic is exercised on every Unix CI target.
#[cfg(unix)]
#[cfg_attr(not(test), allow(dead_code))]
fn read_http_download_sync<R: std::io::Read>(
    reader: &mut R,
    file: &mut std::fs::File,
) -> Result<(), String> {
    read_http_download_sync_cancellable_in_dir(reader, file, None, None).map(|_| ())
}

#[cfg(unix)]
#[allow(dead_code)]
fn read_http_download_sync_cancellable<R: std::io::Read>(
    reader: &mut R,
    file: &mut std::fs::File,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<u64, String> {
    read_http_download_sync_cancellable_in_dir(reader, file, cancel, None)
}

#[cfg(unix)]
#[cfg_attr(all(unix, not(target_os = "macos")), allow(dead_code))]
fn read_http_download_sync_cancellable_in_dir<R: std::io::Read>(
    reader: &mut R,
    file: &mut std::fs::File,
    cancel: Option<&std::sync::atomic::AtomicBool>,
    dest_dir: Option<&std::path::Path>,
) -> Result<u64, String> {
    use std::io::Write;
    use std::sync::atomic::Ordering;

    let is_cancelled = || cancel.is_some_and(|c| c.load(Ordering::Acquire));

    let mut header_buf: Vec<u8> = Vec::with_capacity(8192);
    let mut temp_buf = [0u8; 8192];
    let header_end = loop {
        if is_cancelled() {
            return Err("accept_file timed out".to_string());
        }
        let n =
            read_retry_eintr(reader, &mut temp_buf).map_err(|e| format!("read headers: {}", e))?;
        if n == 0 {
            return Err("Connection closed before headers received".to_string());
        }
        header_buf.extend_from_slice(&temp_buf[..n]);
        if let Some(pos) = header_buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if header_buf.len() > 65536 {
            return Err("Response headers too large".to_string());
        }
    };

    let headers = String::from_utf8_lossy(&header_buf[..header_end]).to_string();
    let status_line = headers.lines().next().unwrap_or("");
    let status_code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    if status_code != 200 {
        let mut err_body = header_buf[header_end + 4..].to_vec();
        loop {
            if is_cancelled() {
                break;
            }
            let n = read_retry_eintr(reader, &mut temp_buf)
                .map_err(|e| format!("read error body: {}", e))?;
            if n == 0 {
                break;
            }
            err_body.extend_from_slice(&temp_buf[..n]);
            if err_body.len() > 65536 {
                break;
            }
        }
        return Err(format!(
            "Tailscale API error ({}): {}",
            status_code,
            String::from_utf8_lossy(&err_body)
        ));
    }

    let advertised = parse_content_length(&headers)?;
    if let Some(dir) = dest_dir {
        check_local_free_space(dir, advertised)?;
    }

    let mut written: u64 = 0;
    let body_start = header_end + 4;
    if body_start < header_buf.len() {
        if is_cancelled() {
            return Err("accept_file timed out".to_string());
        }
        let prefix: &[u8] = &header_buf[body_start..];
        file.write_all(prefix)
            .map_err(|e| format!("write body to file: {}", e))?;
        written += prefix.len() as u64;
    }
    loop {
        if is_cancelled() {
            return Err("accept_file timed out".to_string());
        }
        let n = read_retry_eintr(reader, &mut temp_buf).map_err(|e| format!("read body: {}", e))?;
        if n == 0 {
            break;
        }
        file.write_all(&temp_buf[..n])
            .map_err(|e| format!("write body to file: {}", e))?;
        written += n as u64;
    }

    if is_cancelled() {
        return Err("accept_file timed out".to_string());
    }

    file.flush().map_err(|e| format!("flush file: {}", e))?;
    file.sync_all().map_err(|e| format!("sync file: {}", e))?;
    let actual = file
        .metadata()
        .map_err(|e| format!("stat file: {}", e))?
        .len();
    if actual != written {
        return Err(format!(
            "Truncated write: expected {} bytes on disk, got {}",
            written, actual
        ));
    }

    validate_received_length(advertised, written)?;
    Ok(written)
}

/// Probe candidate Unix socket paths in order and return the first path that
/// accepts a `UnixStream::connect` (skipping stale/dead socket files). Falls
/// back to the last candidate if none are currently connectable.
#[cfg(unix)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn discover_socket_path_from(candidates: &[&str]) -> String {
    use std::os::unix::net::UnixStream;
    for &candidate in candidates {
        if UnixStream::connect(candidate).is_ok() {
            return candidate.to_string();
        }
    }
    candidates.last().copied().unwrap_or("").to_string()
}

/// Parses the daemon's raw HTTP error response into a human-readable error
/// string. Extracts the status code and body when possible; falls back to
/// including the raw response text if parsing fails.
#[cfg(unix)]
fn parse_daemon_http_error(response: &[u8], write_err: &str, is_broken_pipe: bool) -> String {
    let text = String::from_utf8_lossy(response);

    // Split headers from body at the first "\r\n\r\n".
    let (headers, body) = match text.find("\r\n\r\n") {
        Some(idx) => (&text[..idx], &text[idx + 4..]),
        None => (text.as_ref(), ""),
    };

    // Extract the HTTP status code from the status line, e.g.
    // "HTTP/1.1 400 Bad Request".
    let status_line = headers.lines().next().unwrap_or("");
    let status_code: Option<u16> = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok());

    let body_trimmed = body.trim();

    // Linux socket-permission case: the localapi socket requires root or
    // operator privileges. The daemon returns 403 "file access denied" —
    // which misleadingly sounds like a receiver-side issue. Rewrite it to
    // the actionable guidance the Tailscale CLI itself prints.
    if status_code == Some(403) && body_trimmed.to_ascii_lowercase().contains("access denied") {
        return "Access denied to the Tailscale socket. \
                Run this once: sudo tailscale set --operator=$USER"
            .to_string();
    }

    match status_code {
        Some(code) if code != 200 => {
            if !body_trimmed.is_empty() {
                format!(
                    "Tailscale daemon rejected file transfer (HTTP {}): {}",
                    code, body_trimmed
                )
            } else {
                format!("Tailscale daemon rejected file transfer (HTTP {})", code)
            }
        }
        _ => {
            // Could not parse a useful status code; include the raw
            // daemon response so the user still gets a clue.
            if is_broken_pipe {
                format!(
                    "Tailscale daemon closed connection during file transfer \
                     (broken pipe). Daemon response: {}",
                    text.trim()
                )
            } else {
                format!(
                    "Failed to write file data: {} | Daemon response: {}",
                    write_err,
                    text.trim()
                )
            }
        }
    }
}

/// Attempts to read a bounded HTTP error response from the daemon after a
/// write failure during file upload.
#[cfg(unix)]
async fn read_daemon_error_from<R: tokio::io::AsyncRead + Unpin>(
    stream: &mut R,
    write_err: &std::io::Error,
) -> String {
    use tokio::io::AsyncReadExt;

    let write_err_str = write_err.to_string();
    let is_broken_pipe = write_err_str.contains("Broken pipe")
        || write_err_str.contains("Connection reset")
        || write_err_str.contains("Connection reset by peer");

    let mut error_response = Vec::new();
    let mut limited = stream.take(64 * 1024);
    let read_result = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        limited.read_to_end(&mut error_response),
    )
    .await;

    match read_result {
        Ok(Ok(_)) if !error_response.is_empty() => {
            parse_daemon_http_error(&error_response, &write_err_str, is_broken_pipe)
        }
        _ => {
            if is_broken_pipe {
                "Tailscale daemon closed connection during file transfer \
                 (broken pipe). The peer may be offline or not accepting files."
                    .to_string()
            } else {
                format!(
                    "Failed to write file data: {} \
                     (the peer may be offline or not accepting files)",
                    write_err_str
                )
            }
        }
    }
}

#[cfg(unix)]
enum AsyncWriteStallError {
    Cancelled,
    StallTimeout,
    Io(std::io::Error),
}

/// Write `data` to `stream` enforcing a per-write stall timeout (`stall_timeout`,
/// reset whenever any byte is accepted), cooperative `cancel` checks every 250ms,
/// and OS sleep/wake monotonic jump protection.
#[cfg(unix)]
async fn write_all_cancellable_with_stall<S: tokio::io::AsyncWrite + Unpin>(
    stream: &mut S,
    data: &[u8],
    stall_timeout: std::time::Duration,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<(), AsyncWriteStallError> {
    use std::sync::atomic::Ordering;
    use tokio::io::AsyncWriteExt;

    let mut written = 0usize;
    let slice = stall_timeout.min(std::time::Duration::from_millis(250));
    let mut clock = StallWatchdogClock::new(slice);
    while written < data.len() {
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err(AsyncWriteStallError::Cancelled);
        }
        let remaining = stall_timeout.saturating_sub(clock.idle_elapsed());
        if remaining.is_zero() {
            return Err(AsyncWriteStallError::StallTimeout);
        }
        let step = remaining.min(slice);
        match tokio::time::timeout(step, stream.write(&data[written..])).await {
            Ok(Ok(0)) => {
                return Err(AsyncWriteStallError::Io(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "write zero byte into stream",
                )));
            }
            Ok(Ok(n)) => {
                written += n;
                clock.tick(true);
            }
            Ok(Err(e)) => return Err(AsyncWriteStallError::Io(e)),
            Err(_) => {
                clock.tick(false);
            }
        }
    }
    Ok(())
}

/// Stream a regular file over an async stream using HTTP/1.1 PUT with exact
/// `Content-Length` derived from `fstat` of the opened file handle.
/// - Opens with `O_NONBLOCK` and rejects non-regular files on the opened FD.
/// - Streams AT MOST `file_size` bytes in 128 KiB chunks with a 60s per-write
///   stall timeout, cooperative cancellation, and real byte-progress callbacks.
/// - Errors immediately on early EOF or post-read `(size, mtime)` drift
///   (`"Source file modified during transfer"`).
/// - Uses adaptive final-ACK timeout `max(120s, file_size / 2 MiB/s)` clamped
///   to `[120s, 600s]` and caps response reads at [`MAX_LOCALAPI_BODY_BYTES`].
#[cfg(unix)]
#[cfg_attr(not(test), allow(dead_code))]
async fn stream_file_to_stream<S>(
    stream: &mut S,
    api_path: &str,
    file_path: &str,
) -> Result<Vec<u8>, String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    stream_file_to_stream_with_progress(stream, api_path, file_path, None, None).await
}

#[cfg(unix)]
async fn stream_file_to_stream_with_progress<S>(
    stream: &mut S,
    api_path: &str,
    file_path: &str,
    cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    on_progress: Option<SendProgressCallback>,
) -> Result<Vec<u8>, String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    stream_file_to_stream_with_options(
        stream,
        api_path,
        file_path,
        SEND_STALL_TIMEOUT,
        None,
        cancel,
        on_progress,
    )
    .await
}

#[cfg(unix)]
async fn stream_file_to_stream_with_options<S>(
    stream: &mut S,
    api_path: &str,
    file_path: &str,
    stall_timeout: std::time::Duration,
    ack_timeout_override: Option<std::time::Duration>,
    cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    on_progress: Option<SendProgressCallback>,
) -> Result<Vec<u8>, String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use std::sync::atomic::Ordering;
    use tokio::io::AsyncReadExt;

    if cancel.as_deref().is_some_and(|c| c.load(Ordering::Acquire)) {
        return Err("File transfer cancelled".to_string());
    }

    let mut file = tokio::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(file_path)
        .await
        .map_err(|e| format!("Failed to open file '{}': {}", file_path, e))?;
    let meta_before = file
        .metadata()
        .await
        .map_err(|e| format!("Failed to stat file '{}': {}", file_path, e))?;
    if !meta_before.is_file() {
        return Err(format!("'{}' is not a regular file", file_path));
    }
    let before_id = snapshot_file_identity(&meta_before);
    let file_size = before_id.len;

    let request = format!(
        "PUT {} HTTP/1.1\r\nHost: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        api_path, LOCALAPI_HOST, file_size
    );
    match write_all_cancellable_with_stall(
        stream,
        request.as_bytes(),
        stall_timeout,
        cancel.as_deref(),
    )
    .await
    {
        Ok(()) => {}
        Err(AsyncWriteStallError::Cancelled) => {
            return Err("File transfer cancelled".to_string());
        }
        Err(AsyncWriteStallError::StallTimeout) => {
            return Err("Timeout writing request headers to Tailscale daemon".to_string());
        }
        Err(AsyncWriteStallError::Io(e)) => {
            return Err(format!("Failed to write request: {}", e));
        }
    }

    if let Some(ref cb) = on_progress {
        cb(0, file_size);
    }

    // Stream exactly `file_size` bytes in 128 KiB chunks with per-write stall
    // timeout and real byte-progress reporting.
    let mut buf = vec![0u8; SEND_CHUNK_BYTES];
    let mut sent: u64 = 0;
    let mut remaining = file_size;
    while remaining > 0 {
        if cancel.as_deref().is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err("File transfer cancelled".to_string());
        }
        let to_read = (remaining as usize).min(buf.len());
        let n = tokio::time::timeout(stall_timeout, file.read(&mut buf[..to_read]))
            .await
            .map_err(|_| "Timeout reading file data from disk".to_string())?
            .map_err(|e| format!("Failed to read file: {}", e))?;
        if n == 0 {
            return Err(format!(
                "Source file modified during transfer: '{}' shrank (early EOF after {} of {} bytes)",
                file_path, sent, file_size
            ));
        }
        match write_all_cancellable_with_stall(stream, &buf[..n], stall_timeout, cancel.as_deref())
            .await
        {
            Ok(()) => {
                sent += n as u64;
                remaining -= n as u64;
                if let Some(ref cb) = on_progress {
                    cb(sent, file_size);
                }
            }
            Err(AsyncWriteStallError::Cancelled) => {
                return Err("File transfer cancelled".to_string());
            }
            Err(AsyncWriteStallError::Io(e)) => {
                return Err(read_daemon_error_from(stream, &e).await);
            }
            Err(AsyncWriteStallError::StallTimeout) => {
                return Err(format!(
                    "File transfer stalled writing to Tailscale daemon (no progress for {:?})",
                    stall_timeout
                ));
            }
        }
    }

    // Post-read torn-read detection on the exact opened FD: fail if (size, mtime)
    // drifted while streaming.
    let meta_after = file
        .metadata()
        .await
        .map_err(|e| format!("Failed to re-stat file '{}' after read: {}", file_path, e))?;
    verify_file_unchanged(file_path, before_id, snapshot_file_identity(&meta_after))?;

    let ack_timeout = ack_timeout_override.unwrap_or_else(|| adaptive_final_ack_timeout(file_size));
    let response = read_bounded_async_cancellable(
        stream,
        MAX_LOCALAPI_BODY_BYTES,
        ack_timeout,
        cancel.as_deref(),
    )
    .await?;

    let header_end = response
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "Invalid HTTP response from Tailscale daemon".to_string())?;

    let headers = String::from_utf8_lossy(&response[..header_end]);
    let status_line = headers.lines().next().unwrap_or("");
    let status_code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);

    let body = response[header_end + 4..].to_vec();

    if status_code != 200 {
        return Err(format!(
            "Tailscale API error ({}): {}",
            status_code,
            String::from_utf8_lossy(&body)
        ));
    }
    Ok(body)
}

// ============================================================
// Linux implementation — hyperlocal (Unix socket)
// ============================================================

#[cfg(all(unix, not(target_os = "macos")))]
mod platform {
    use super::url_encode;
    use bytes::Bytes;
    use http_body_util::{BodyExt, Full};
    use hyper::Request;
    use hyper_util::client::legacy::Client;
    use hyper_util::rt::TokioExecutor;

    const SOCKET_PATH: &str = "/var/run/tailscale/tailscaled.sock";

    fn make_client() -> Client<hyperlocal::UnixConnector, Full<Bytes>> {
        Client::builder(TokioExecutor::new()).build(hyperlocal::UnixConnector)
    }

    async fn read_body_with_status(
        resp: hyper::Response<hyper::body::Incoming>,
    ) -> Result<(hyper::StatusCode, Vec<u8>), String> {
        let status = resp.status();
        let mut body = resp.into_body();
        let mut buf = Vec::new();
        while let Some(frame) = body.frame().await {
            let frame = frame.map_err(|e| format!("Failed to read response body: {}", e))?;
            if let Ok(data) = frame.into_data() {
                if buf.len().saturating_add(data.len()) > super::MAX_LOCALAPI_BODY_BYTES {
                    return Err(format!(
                        "Tailscale API response exceeded maximum allowed size ({} bytes)",
                        super::MAX_LOCALAPI_BODY_BYTES
                    ));
                }
                buf.extend_from_slice(&data);
            }
        }
        Ok((status, buf))
    }

    async fn read_body(resp: hyper::Response<hyper::body::Incoming>) -> Result<Vec<u8>, String> {
        let (status, buf) = read_body_with_status(resp).await?;
        if !status.is_success() {
            return Err(format!(
                "Tailscale API error ({}): {}",
                status,
                String::from_utf8_lossy(&buf)
            ));
        }
        Ok(buf)
    }

    async fn get_request(path: &str) -> Result<Vec<u8>, String> {
        let url: hyper::Uri = hyperlocal::Uri::new(SOCKET_PATH, path).into();
        let req = Request::builder()
            .uri(url)
            .header("Host", super::LOCALAPI_HOST)
            .body(Full::new(Bytes::new()))
            .map_err(|e| format!("Failed to build request: {}", e))?;
        tokio::time::timeout(super::LOCALAPI_REQUEST_TIMEOUT, async {
            let resp = make_client()
                .request(req)
                .await
                .map_err(|e| format!("Failed to connect to Tailscale daemon: {}", e))?;
            read_body(resp).await
        })
        .await
        .map_err(|_| format!("Tailscale API GET '{}' timed out", path))?
    }

    async fn delete_request(path: &str) -> Result<(), String> {
        let url: hyper::Uri = hyperlocal::Uri::new(SOCKET_PATH, path).into();
        let req = Request::builder()
            .method(hyper::Method::DELETE)
            .uri(url)
            .header("Host", super::LOCALAPI_HOST)
            .body(Full::new(Bytes::new()))
            .map_err(|e| format!("Failed to build request: {}", e))?;
        tokio::time::timeout(super::LOCALAPI_REQUEST_TIMEOUT, async {
            let resp = make_client()
                .request(req)
                .await
                .map_err(|e| format!("Failed to connect to Tailscale daemon: {}", e))?;
            let (status, buf) = read_body_with_status(resp).await?;
            if status.is_success() || status == hyper::StatusCode::NOT_FOUND {
                return Ok(());
            }
            Err(format!(
                "Tailscale API error ({}): {}",
                status,
                String::from_utf8_lossy(&buf)
            ))
        })
        .await
        .map_err(|_| format!("Tailscale API DELETE '{}' timed out", path))?
    }

    pub async fn delete_inbox_file(name: &str) -> Result<(), String> {
        let api_path = format!("/localapi/v0/files/{}", url_encode(name));
        delete_request(&api_path).await
    }

    pub async fn fetch_status_json() -> Result<Vec<u8>, String> {
        get_request("/localapi/v0/status").await
    }

    async fn stream_file_to_socket_with_progress(
        api_path: &str,
        file_path: &str,
        cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
        on_progress: Option<super::SendProgressCallback>,
    ) -> Result<Vec<u8>, String> {
        let mut stream = tokio::net::UnixStream::connect(SOCKET_PATH)
            .await
            .map_err(|e| format!("Failed to connect to Tailscale daemon: {}", e))?;
        super::stream_file_to_stream_with_progress(
            &mut stream,
            api_path,
            file_path,
            cancel,
            on_progress,
        )
        .await
    }

    /// Streams file from disk to socket instead of loading entire file into memory.
    /// Uses the peer's stable node ID (peer_id) for the localapi path.
    pub async fn send_file_with_progress(
        peer_id: &str,
        _peer_name: &str,
        file_path: &str,
        cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
        on_progress: Option<super::SendProgressCallback>,
    ) -> Result<String, String> {
        super::validate_peer_id(peer_id)?;
        let filename = std::path::Path::new(file_path)
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| !n.is_empty() && *n != "." && *n != "..")
            .ok_or_else(|| format!("Invalid source file path '{}'", file_path))?;
        let api_path = format!(
            "/localapi/v0/file-put/{}/{}",
            url_encode(peer_id),
            url_encode(filename)
        );
        stream_file_to_socket_with_progress(&api_path, file_path, cancel, on_progress).await?;
        log::debug!("Sent {} to {}", filename, peer_id);
        Ok(format!("Sent {} to {}", filename, peer_id))
    }

    #[allow(dead_code)]
    pub async fn send_file(
        peer_id: &str,
        peer_name: &str,
        file_path: &str,
    ) -> Result<String, String> {
        send_file_with_progress(peer_id, peer_name, file_path, None, None).await
    }

    pub async fn get_incoming_files(save_dir: &str) -> Result<Vec<u8>, String> {
        static COALESCER: std::sync::LazyLock<super::IncomingCoalescer> =
            std::sync::LazyLock::new(super::IncomingCoalescer::new);

        COALESCER
            .run(save_dir, || async move {
                match get_request("/localapi/v0/files/").await {
                    Ok(data) => {
                        log::debug!("Linux: incoming files listing OK ({} bytes)", data.len());
                        Ok(data)
                    }
                    Err(e) => {
                        log::debug!("Linux: incoming files listing failed: {}", e);
                        Err(e)
                    }
                }
            })
            .await
    }

    /// Accept an incoming file (Findings #1, #13, Audit Bugs #1, #10, #23):
    /// Serializes concurrent accepts for the same filename, checks for a
    /// pending durable-landing inbox DELETE retry or already-landed arrival
    /// first, then receives into a private temp file, flushes + syncs + checks
    /// exact disk length, atomically publishes and syncs the parent dir BEFORE
    /// issuing `DELETE`, retains pending-ack state on DELETE failure, and
    /// propagates `landing_id` on failure receipts.
    pub async fn accept_file(
        name: &str,
        save_dir: &str,
        receive_id: Option<&str>,
        landing_id: Option<&str>,
    ) -> Result<String, String> {
        use tokio::io::AsyncWriteExt;
        use tokio::net::UnixStream;

        let safe_name = std::path::Path::new(name)
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| "Invalid filename".to_string())?
            .to_string();
        let accept_lock = super::ACCEPT_SERIALIZER.lock_for(&safe_name);
        let _accept_guard = accept_lock.lock().await;

        let delete_path = format!("/localapi/v0/files/{}", url_encode(name));
        if let Some(saved_path) =
            super::try_retry_pending_inbox_ack_async(&safe_name, landing_id, receive_id, || {
                delete_request(&delete_path)
            })
            .await
        {
            return Ok(saved_path);
        }

        if let Some(recorded) =
            super::acknowledge_already_received(&safe_name, save_dir, receive_id, landing_id)
        {
            return Ok(recorded);
        }

        let dir_path = std::path::PathBuf::from(save_dir);
        tokio::fs::create_dir_all(&dir_path).await.map_err(|e| {
            super::record_inbox_receive_error(
                &safe_name,
                format!(
                    "Cannot create save directory '{}': {}",
                    dir_path.display(),
                    e
                ),
                receive_id,
                landing_id,
            )
        })?;

        let api_path = format!("/localapi/v0/files/{}", url_encode(name));
        let mut stream = tokio::time::timeout(
            super::LOCALAPI_REQUEST_TIMEOUT,
            UnixStream::connect(SOCKET_PATH),
        )
        .await
        .map_err(|_| {
            super::record_inbox_receive_error(
                &safe_name,
                "Timeout connecting to Tailscale daemon".to_string(),
                receive_id,
                landing_id,
            )
        })?
        .map_err(|e| {
            super::record_inbox_receive_error(
                &safe_name,
                format!("Failed to connect to Tailscale daemon: {}", e),
                receive_id,
                landing_id,
            )
        })?;

        let request = format!(
            "GET {} HTTP/1.0\r\nHost: {}\r\nConnection: close\r\n\r\n",
            api_path,
            super::LOCALAPI_HOST
        );
        tokio::time::timeout(
            super::LOCALAPI_REQUEST_TIMEOUT,
            stream.write_all(request.as_bytes()),
        )
        .await
        .map_err(|_| {
            super::record_inbox_receive_error(
                &safe_name,
                "Timeout writing GET request to Tailscale daemon".to_string(),
                receive_id,
                landing_id,
            )
        })?
        .map_err(|e| {
            super::record_inbox_receive_error(
                &safe_name,
                format!("Failed to write request: {}", e),
                receive_id,
                landing_id,
            )
        })?;

        let res = super::receive_http_stream_durable_async_with_landing(
            &dir_path,
            &safe_name,
            receive_id.map(str::to_string),
            landing_id.map(str::to_string),
            std::time::Duration::from_secs(30),
            std::time::Duration::from_secs(3600),
            &mut stream,
            move || async move { delete_request(&delete_path).await },
        )
        .await;
        let _ = stream.shutdown().await;
        res
    }
}

// ============================================================
// macOS implementation — CLI-based
// ============================================================

#[cfg(target_os = "macos")]
mod platform {
    use std::process::Command;

    fn find_tailscale() -> Option<&'static str> {
        let candidates = [
            "/Applications/Tailscale.app/Contents/MacOS/tailscale",
            "/usr/local/bin/tailscale",
            "/opt/homebrew/bin/tailscale",
        ];
        candidates
            .iter()
            .find(|&&path| std::path::Path::new(path).exists())
            .copied()
    }

    /// Run the tailscale CLI by exec'ing the binary with an argument vector —
    /// no shell involved. `Command::args` passes each argument verbatim, so
    /// paths and peer names with spaces, quotes, or shell metacharacters need
    /// no escaping (arguments containing NUL bytes are rejected by the OS as
    /// `InvalidInput`). This matches the Windows implementation and removes
    /// the shell-injection surface the previous `/bin/sh -c` wrapper carried.
    /// (The child inherits the same environment either way — the shell
    /// intermediary added no launchd/XPC-relevant state.)
    /// Single macOS command constructor (Holistic Finding #2): always sets
    /// `TAILSCALE_BE_CLI=1` so the bundled Tailscale.app binary runs in CLI
    /// mode even when TailDrop is launched from Finder or Login Items without
    /// terminal shell indicator variables.
    pub(super) fn macos_tailscale_cmd_with_binary(binary: &str, args: &[&str]) -> Command {
        let mut cmd = Command::new(binary);
        cmd.env("TAILSCALE_BE_CLI", "1");
        cmd.args(args);
        cmd
    }

    fn macos_tailscale_cmd(args: &[&str]) -> Command {
        macos_tailscale_cmd_with_binary(find_tailscale().unwrap_or("tailscale"), args)
    }

    fn tailscale_cmd_capped_cancellable(
        args: &[&str],
        cap: std::time::Duration,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<std::process::Output, String> {
        let binary = find_tailscale().unwrap_or("tailscale");
        log::debug!("macOS exec (capped {:?}): {} {:?}", cap, binary, args);
        let cmd = macos_tailscale_cmd_with_binary(binary, args);
        super::run_command_with_cap_cancellable(cmd, cap, cancel)
    }

    fn tailscale_cmd_capped(
        args: &[&str],
        cap: std::time::Duration,
    ) -> Result<std::process::Output, String> {
        tailscale_cmd_capped_cancellable(args, cap, None)
    }

    #[cfg(test)]
    pub(super) fn macos_send_file_with_binary(
        binary: &str,
        peer_name: &str,
        file_path: &str,
        cap: std::time::Duration,
    ) -> Result<String, String> {
        macos_send_file_with_binary_cancellable(binary, peer_name, file_path, cap, None)
    }

    /// Holistic Finding #3 & Audit Bug #13 + Phase 1 streaming upgrade:
    /// open the source file nonblocking (`O_NONBLOCK`), inspect the opened
    /// handle via `fstat` to reject non-regular files (FIFOs, sockets, devices,
    /// directories) without TOCTOU or blocking, then stream bytes in 128 KiB
    /// chunks into child stdin (`file cp --name=<basename> - <peer>:`) with a
    /// progress-based stall watchdog, real byte progress callbacks, cooperative
    /// cancellation, adaptive final-ACK timeout, and pre/post `(size, mtime)`
    /// torn-read detection.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn macos_send_file_with_binary_cancellable(
        binary: &str,
        peer_name: &str,
        file_path: &str,
        cap: std::time::Duration,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<String, String> {
        macos_send_file_with_binary_full(
            binary,
            peer_name,
            file_path,
            cap,
            super::SEND_STALL_TIMEOUT.min(cap),
            None,
            cancel,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn macos_send_file_with_binary_full(
        binary: &str,
        peer_name: &str,
        file_path: &str,
        cap: std::time::Duration,
        idle_cap: std::time::Duration,
        ack_cap_override: Option<std::time::Duration>,
        cancel: Option<&std::sync::atomic::AtomicBool>,
        on_progress: Option<super::SendProgressCallback>,
    ) -> Result<String, String> {
        use std::os::unix::fs::OpenOptionsExt;

        super::validate_cli_peer_name(peer_name)?;
        let path = std::path::Path::new(file_path);
        let basename = path
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| !n.is_empty())
            .ok_or_else(|| format!("Invalid source file path '{}'", file_path))?;
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
            .map_err(|e| format!("Failed to open '{}' for sending: {}", file_path, e))?;
        let meta = file
            .metadata()
            .map_err(|e| format!("Failed to inspect '{}' for sending: {}", file_path, e))?;
        if !meta.is_file() {
            return Err(format!(
                "Cannot send '{}': only regular files are supported (not directories, FIFOs, or special files)",
                file_path
            ));
        }
        let before_id = super::snapshot_file_identity(&meta);
        let ack_cap =
            ack_cap_override.unwrap_or_else(|| super::adaptive_final_ack_timeout(before_id.len));
        let name_flag = format!("--name={}", basename);
        let target = format!("{}:", peer_name);
        let cmd =
            macos_tailscale_cmd_with_binary(binary, &["file", "cp", &name_flag, "-", &target]);
        let output = super::run_command_stdin_from_file_with_stall_watchdog(
            cmd,
            &mut file,
            file_path,
            before_id,
            cap,
            idle_cap,
            ack_cap,
            cancel,
            on_progress,
        )?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!("tailscale file cp failed: {}", stderr));
        }
        Ok(format!("Sent file to {}", peer_name))
    }

    const SOCKET_PATH: &str = "/var/run/tailscale/tailscaled.sock";
    const ALT_SOCKET_PATH: &str = "/var/run/tailscaled.socket";

    fn discover_macos_socket_path() -> String {
        super::discover_socket_path_from(&[ALT_SOCKET_PATH, SOCKET_PATH])
    }

    /// Try an HTTP/1.0 GET via the Tailscale Unix socket.
    /// Works when the socket is accessible (Homebrew/open-source installs).
    /// Fails gracefully for App Store installs with restricted permissions.
    /// Uses HTTP/1.0 which guarantees non-chunked responses and connection close,
    /// so read_to_end will read the complete response body without needing to
    /// parse chunked Transfer-Encoding.
    pub(super) fn try_socket_get_at(
        socket_path: &str,
        path: &str,
    ) -> Result<Vec<u8>, super::SocketGetError> {
        use std::io::Write;
        use std::os::unix::net::UnixStream;

        let mut stream = UnixStream::connect(socket_path)
            .map_err(|e| super::SocketGetError::Connect(format!("connect: {}", e)))?;
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .map_err(|e| super::SocketGetError::Other(format!("timeout: {}", e)))?;

        // Use HTTP/1.0 to guarantee non-chunked response and connection close
        let req = format!(
            "GET {} HTTP/1.0\r\nHost: {}\r\n\r\n",
            path,
            super::LOCALAPI_HOST
        );
        stream
            .write_all(req.as_bytes())
            .map_err(|e| super::SocketGetError::Other(format!("write: {}", e)))?;

        let response = super::read_bounded_sync(
            &mut stream,
            super::MAX_LOCALAPI_BODY_BYTES,
            std::time::Instant::now() + super::LOCALAPI_REQUEST_TIMEOUT,
        )
        .map_err(super::SocketGetError::Other)?;

        let header_end = response
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .ok_or_else(|| super::SocketGetError::Other("Invalid HTTP response".to_string()))?;

        let headers = String::from_utf8_lossy(&response[..header_end]);
        let status_line = headers.lines().next().unwrap_or("");
        let status_code: u16 = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        if status_code != 200 {
            if status_code == 401 || status_code == 403 {
                return Err(super::SocketGetError::Connect(format!(
                    "HTTP error: {} (access denied — falling back to CLI; or run `sudo tailscale set --operator=$USER`)",
                    status_line
                )));
            }
            return Err(super::SocketGetError::Other(format!(
                "HTTP error: {}",
                status_line
            )));
        }

        Ok(response[header_end + 4..].to_vec())
    }

    fn try_socket_get(path: &str) -> Result<Vec<u8>, super::SocketGetError> {
        let sock = discover_macos_socket_path();
        try_socket_get_at(&sock, path)
    }

    /// Non-destructive CLI LocalAPI bridge for macOS when the Unix socket is
    /// unavailable (App Store / Macsys sandboxed Tailscale). Uses
    /// `tailscale debug localapi GET /localapi/v0/files/` and fails closed
    /// rather than invoking destructive `tailscale file get` (Audit Bug #1).
    fn try_cli_localapi_list_cancellable(
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<Vec<u8>, String> {
        super::cli_localapi_list_with(|args| {
            tailscale_cmd_capped_cancellable(args, std::time::Duration::from_secs(30), cancel)
        })
    }

    fn try_cli_localapi_delete(
        api_path: &str,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<(), String> {
        let output = tailscale_cmd_capped_cancellable(
            &["debug", "localapi", "DELETE", api_path],
            std::time::Duration::from_secs(20),
            cancel,
        )
        .map_err(|e| format!("Failed to run tailscale debug localapi DELETE: {}", e))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!(
                "tailscale debug localapi DELETE failed: {}",
                stderr.trim()
            ));
        }
        Ok(())
    }

    // SocketGetError is defined at crate root (super::SocketGetError).
    // It distinguishes Connect (socket unavailable → CLI fallback safe)
    // from Other (HTTP error → must propagate).

    /// Stream a GET response from the Tailscale Unix socket directly to disk.
    ///
    /// Uses HTTP/1.0 (non-chunked, connection close at end of body). The
    /// response headers are read first in small chunks until the `\r\n\r\n`
    /// boundary is found; any body bytes that arrived in the same read buffer
    /// are flushed to the file before continuing. The remaining body is then
    /// streamed to disk in 8 KB chunks, so files much larger than memory can
    /// be downloaded without OOM risk — mirroring the Linux
    /// [`stream_get_to_file`](super::stream_get_to_file) design.
    ///
    /// Returns [`SocketGetError::Connect`] only when `UnixStream::connect`
    /// fails (the App Store install case). All other failures — including
    /// HTTP 4xx/5xx responses — are returned as [`SocketGetError::Other`] so
    /// callers can propagate them instead of silently falling back to the CLI.
    ///
    /// `file` is the caller's exclusively-reserved destination (see the
    /// shared `reserve_unique_file`); on failure the caller removes the
    /// partial file — including the empty reservation when falling back to
    /// the CLI, so the CLI path gets a clean shot at the original name.
    fn try_socket_get_to_file_cancellable(
        socket_path: &str,
        path: &str,
        file: &mut std::fs::File,
        dest_dir: &std::path::Path,
        cancel: &std::sync::atomic::AtomicBool,
        active_stream: &std::sync::Mutex<Option<std::os::unix::net::UnixStream>>,
    ) -> Result<u64, super::SocketGetError> {
        use std::io::Write;
        use std::os::unix::net::UnixStream;
        use std::sync::atomic::Ordering;

        if cancel.load(Ordering::Acquire) {
            return Err(super::SocketGetError::Other(
                "accept_file timed out".to_string(),
            ));
        }

        let mut stream = UnixStream::connect(socket_path)
            .map_err(|e| super::SocketGetError::Connect(format!("connect: {}", e)))?;
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(30)))
            .map_err(|e| super::SocketGetError::Other(format!("timeout: {}", e)))?;
        if let Ok(cloned) = stream.try_clone() {
            let mut slot = active_stream.lock().unwrap_or_else(|p| p.into_inner());
            *slot = Some(cloned);
        }
        // Re-check after registering the stream in case timeout fired concurrently.
        if cancel.load(Ordering::Acquire) {
            let _ = stream.shutdown(std::net::Shutdown::Both);
            let mut slot = active_stream.lock().unwrap_or_else(|p| p.into_inner());
            *slot = None;
            return Err(super::SocketGetError::Other(
                "accept_file timed out".to_string(),
            ));
        }

        let req = format!(
            "GET {} HTTP/1.0\r\nHost: {}\r\nConnection: close\r\n\r\n",
            path,
            super::LOCALAPI_HOST
        );
        let result = stream
            .write_all(req.as_bytes())
            .map_err(|e| super::SocketGetError::Other(format!("write: {}", e)))
            .and_then(|()| {
                super::read_http_download_sync_cancellable_in_dir(
                    &mut stream,
                    file,
                    Some(cancel),
                    Some(dest_dir),
                )
                .map_err(|e| {
                    if super::is_http_auth_error(&e) {
                        super::SocketGetError::Connect(e)
                    } else {
                        super::SocketGetError::Other(e)
                    }
                })
            });

        {
            let mut slot = active_stream.lock().unwrap_or_else(|p| p.into_inner());
            *slot = None;
        }
        result
    }

    fn try_socket_delete_at(socket_path: &str, path: &str) -> Result<(), String> {
        use std::io::Write;
        use std::os::unix::net::UnixStream;

        let mut stream = UnixStream::connect(socket_path).map_err(|e| format!("connect: {}", e))?;
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .map_err(|e| format!("timeout: {}", e))?;

        let req = format!(
            "DELETE {} HTTP/1.0\r\nHost: {}\r\nConnection: close\r\n\r\n",
            path,
            super::LOCALAPI_HOST
        );
        stream
            .write_all(req.as_bytes())
            .map_err(|e| format!("write: {}", e))?;

        let response = super::read_bounded_sync(
            &mut stream,
            super::MAX_LOCALAPI_BODY_BYTES,
            std::time::Instant::now() + std::time::Duration::from_secs(10),
        )?;

        let header_end = response
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .ok_or_else(|| "Invalid HTTP response from DELETE".to_string())?;

        let headers = String::from_utf8_lossy(&response[..header_end]);
        let status_line = headers.lines().next().unwrap_or("");
        let status_code: u16 = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        if status_code != 200 && status_code != 204 && status_code != 404 {
            let body = String::from_utf8_lossy(&response[header_end + 4..]);
            return Err(format!(
                "Tailscale API error on DELETE ({}): {}",
                status_code, body
            ));
        }
        Ok(())
    }

    pub async fn delete_inbox_file(name: &str) -> Result<(), String> {
        let api_path = format!("/localapi/v0/files/{}", super::url_encode(name));
        let sock = discover_macos_socket_path();
        super::run_cancellable_blocking_with_deadline(
            super::LOCALAPI_REQUEST_TIMEOUT,
            move |cancel| {
                try_socket_delete_at(&sock, &api_path)
                    .or_else(|_| try_cli_localapi_delete(&api_path, Some(&cancel)))
            },
        )
        .await
    }

    pub async fn fetch_status_json() -> Result<Vec<u8>, String> {
        tokio::time::timeout(
            std::time::Duration::from_secs(120),
            tokio::task::spawn_blocking(|| {
                let binary_path = find_tailscale().unwrap_or("tailscale");
                log::debug!("macOS fetch_status_json: binary={}", binary_path);

                // TD-07: capped — a hung CLI is terminated and reaped, not
                // orphaned when the outer timeout drops this future.
                let output = tailscale_cmd_capped(
                    &["status", "--json"],
                    std::time::Duration::from_secs(110),
                )
                .map_err(|e| {
                    format!(
                        "Could not run tailscale CLI [tried: {}]: {}",
                        binary_path, e
                    )
                })?;

                let stdout = String::from_utf8_lossy(&output.stdout);
                let stderr = String::from_utf8_lossy(&output.stderr);

                log::debug!(
                    "macOS CLI result: exit={} stdout_len={} stderr_len={}",
                    output.status,
                    output.stdout.len(),
                    output.stderr.len()
                );

                if !output.status.success() {
                    return Err(format!(
                        "tailscale status failed [binary: {}] stderr: {} stdout: {}",
                        binary_path, stderr, stdout
                    ));
                }
                if output.stdout.is_empty() {
                    return Err(format!(
                        "tailscale returned empty output [binary: {}] stderr: {}",
                        binary_path, stderr
                    ));
                }
                Ok(output.stdout)
            }),
        )
        .await
        .map_err(|_| "fetch_status_json timed out".to_string())?
        .map_err(|e| format!("Task panicked: {}", e))?
    }

    fn should_fallback_macos_socket_send_error(err: &str, single_target_mode: bool) -> bool {
        if super::is_http_auth_error(err) || err.contains("Access denied to the Tailscale socket") {
            return true;
        }
        // When callers pass a single `peer_target` (which may be a MagicDNS
        // hostname instead of a StableNodeID), LocalAPI file-put returns 400;
        // falling back to CLI allows `tailscale file cp` to resolve hostnames.
        single_target_mode && (err.contains("(400)") || err.contains("HTTP 400"))
    }

    /// Send file to peer on macOS with real byte-progress reporting, 60s stall
    /// timeout, cooperative cancellation, adaptive ACK/overall caps (no 600s
    /// hard wall-clock kill), and pre/post `(size, mtime)` torn-read detection.
    ///
    /// Attempts direct LocalAPI Unix socket PUT `/localapi/v0/file-put/<peer>/<name>`
    /// first when the socket is reachable (Homebrew / open-source installs), and
    /// falls back cleanly to Rust-piped stdin streaming into
    /// `tailscale file cp --name=<basename> - <peer>:` (App Store / sandboxed).
    pub async fn send_file_with_progress(
        peer_id: &str,
        peer_name: &str,
        file_path: &str,
        cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
        on_progress: Option<super::SendProgressCallback>,
    ) -> Result<String, String> {
        use std::sync::atomic::Ordering;

        if cancel.as_deref().is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err("File transfer cancelled".to_string());
        }

        // 1. Direct LocalAPI Unix socket PUT when reachable.
        if !peer_id.is_empty() && super::validate_peer_id(peer_id).is_ok() {
            if let Some(filename) = std::path::Path::new(file_path)
                .file_name()
                .and_then(|n| n.to_str())
                .filter(|n| !n.is_empty() && *n != "." && *n != "..")
            {
                let sock = discover_macos_socket_path();
                match tokio::net::UnixStream::connect(&sock).await {
                    Ok(mut stream) => {
                        let api_path = format!(
                            "/localapi/v0/file-put/{}/{}",
                            super::url_encode(peer_id),
                            super::url_encode(filename)
                        );
                        match super::stream_file_to_stream_with_progress(
                            &mut stream,
                            &api_path,
                            file_path,
                            cancel.clone(),
                            on_progress.clone(),
                        )
                        .await
                        {
                            Ok(_) => {
                                log::debug!(
                                    "macOS: sent {} to {} via LocalAPI socket",
                                    filename,
                                    peer_id
                                );
                                return Ok(format!("Sent {} to {}", filename, peer_id));
                            }
                            Err(err)
                                if should_fallback_macos_socket_send_error(
                                    &err,
                                    peer_id == peer_name,
                                ) =>
                            {
                                log::debug!(
                                    "macOS: LocalAPI socket PUT rejected ({}), falling back to CLI stdin streaming",
                                    err
                                );
                            }
                            Err(err) => return Err(err),
                        }
                    }
                    Err(e) => {
                        log::debug!(
                            "macOS: LocalAPI socket unavailable for send ({}), using CLI stdin streaming",
                            e
                        );
                    }
                }
            }
        }

        // 2. CLI fallback with 128 KiB stdin streaming, 60s stall watchdog,
        //    non-600s adaptive cap, real progress, cancellation, and torn-read check.
        super::validate_cli_peer_name(peer_name)?;
        let peer_name = peer_name.to_string();
        let file_path = file_path.to_string();
        let file_size = tokio::fs::metadata(&file_path)
            .await
            .map(|m| m.len())
            .unwrap_or(0);
        let cap = super::adaptive_cli_send_cap(file_size);
        let outer_deadline = cap.saturating_add(std::time::Duration::from_secs(10));
        super::run_cancellable_blocking_with_deadline_and_cancel(
            outer_deadline,
            cancel,
            move |cancel| {
                let binary = find_tailscale().unwrap_or("tailscale");
                macos_send_file_with_binary_full(
                    binary,
                    &peer_name,
                    &file_path,
                    cap,
                    super::SEND_STALL_TIMEOUT,
                    None,
                    Some(&cancel),
                    on_progress,
                )
            },
        )
        .await
    }

    #[allow(dead_code)]
    pub async fn send_file(
        peer_id: &str,
        peer_name: &str,
        file_path: &str,
    ) -> Result<String, String> {
        send_file_with_progress(peer_id, peer_name, file_path, None, None).await
    }

    pub async fn get_incoming_files(save_dir: &str) -> Result<Vec<u8>, String> {
        static COALESCER: std::sync::LazyLock<super::IncomingCoalescer> =
            std::sync::LazyLock::new(super::IncomingCoalescer::new);

        COALESCER
            .run(save_dir, || async move {
                // Holistic #7 & Audit Bug #1: cancel and await blocking worker
                // settlement on timeout; when the Unix socket is unavailable, use the
                // non-destructive `tailscale debug localapi` bridge and fail closed if
                // unavailable (never fall back to destructive `tailscale file get`).
                super::run_cancellable_blocking_with_deadline(
                    std::time::Duration::from_secs(120),
                    move |cancel| match try_socket_get("/localapi/v0/files/") {
                        Ok(data) => {
                            log::debug!("macOS: socket file listing OK ({} bytes)", data.len());
                            Ok(data)
                        }
                        Err(super::SocketGetError::Connect(e)) => {
                            log::debug!(
                                "macOS: socket file listing failed (connect: {}), trying `tailscale debug localapi`",
                                e
                            );
                            try_cli_localapi_list_cancellable(Some(&cancel))
                        }
                        Err(super::SocketGetError::Other(e)) => {
                            log::debug!("macOS: socket file listing failed: {}", e);
                            Err(e)
                        }
                    },
                )
                .await
            })
            .await
    }

    /// Cancellable macOS accept worker with awaited settlement (Finding #12).
    #[cfg(test)]
    pub(super) async fn accept_file_with_socket_and_deadline(
        socket_path: &str,
        name: &str,
        save_dir: &str,
        receive_id: Option<&str>,
        deadline: std::time::Duration,
    ) -> Result<String, String> {
        accept_file_with_socket_and_deadline_and_landing(
            socket_path,
            name,
            save_dir,
            receive_id,
            None,
            deadline,
        )
        .await
    }

    pub(super) async fn accept_file_with_socket_and_deadline_and_landing(
        socket_path: &str,
        name: &str,
        save_dir: &str,
        receive_id: Option<&str>,
        landing_id: Option<&str>,
        deadline: std::time::Duration,
    ) -> Result<String, String> {
        use std::os::unix::fs::OpenOptionsExt;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex};

        let safe_lock_key = std::path::Path::new(name)
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| "Invalid filename".to_string())?
            .to_string();
        let accept_lock = super::ACCEPT_SERIALIZER.lock_for(&safe_lock_key);
        let _accept_guard = accept_lock.lock().await;

        let socket_path = socket_path.to_string();
        let name = name.to_string();
        let save_dir = save_dir.to_string();
        let receive_id = receive_id.map(str::to_string);
        let landing_id = landing_id.map(str::to_string);
        let cancel = Arc::new(AtomicBool::new(false));
        let active_stream: Arc<Mutex<Option<std::os::unix::net::UnixStream>>> =
            Arc::new(Mutex::new(None));

        let cancel_worker = Arc::clone(&cancel);
        let stream_worker = Arc::clone(&active_stream);
        let mut handle = tokio::task::spawn_blocking(move || {
            let safe_name = std::path::Path::new(&name)
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| "Invalid filename".to_string())?;
            let api_path = format!("/localapi/v0/files/{}", super::url_encode(&name));
            let arrival_for_failure = crate::receipts::ReceiptStore::resolve_arrival_id_for_failure(
                safe_name,
                landing_id.as_deref(),
            );
            // Audit Bug #10: if already durably saved locally and only daemon
            // DELETE failed previously, retry DELETE ONLY (via socket or CLI
            // debug localapi) without re-downloading or creating duplicates.
            if let Some(saved_path) = super::try_retry_pending_inbox_ack_sync(
                safe_name,
                landing_id.as_deref(),
                receive_id.as_deref(),
                || {
                    try_socket_delete_at(&socket_path, &api_path)
                        .or_else(|_| try_cli_localapi_delete(&api_path, Some(&cancel_worker)))
                },
            ) {
                return Ok(saved_path);
            }
            // Explicit CLI landing identities and receive retries refer to
            // saved bytes even if the local socket has become available again.
            if let Some(recorded) = super::acknowledge_already_received(
                &name,
                &save_dir,
                receive_id.as_deref(),
                landing_id.as_deref(),
            ) {
                return Ok(recorded);
            }
            let dir_path = std::path::Path::new(&save_dir);
            std::fs::create_dir_all(dir_path).map_err(|e| {
                super::record_inbox_receive_error(
                    safe_name,
                    format!(
                        "Cannot create save directory '{}': {}",
                        dir_path.display(),
                        e
                    ),
                    receive_id.as_deref(),
                    landing_id.as_deref(),
                )
            })?;
            let tmp_path = dir_path.join(format!(".taildrop-recv-{:016x}", super::timestamp_tag()));
            let mut tmp_file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp_path)
                .map_err(|e| {
                    super::record_inbox_receive_error(
                        safe_name,
                        format!(
                            "Failed to create temporary receive file '{}': {}",
                            tmp_path.display(),
                            e
                        ),
                        receive_id.as_deref(),
                        landing_id.as_deref(),
                    )
                })?;

            match try_socket_get_to_file_cancellable(
                &socket_path,
                &api_path,
                &mut tmp_file,
                dir_path,
                &cancel_worker,
                &stream_worker,
            ) {
                Ok(verified_bytes) => {
                    drop(tmp_file);
                    if cancel_worker.load(Ordering::Acquire) {
                        let _ = std::fs::remove_file(&tmp_path);
                        let msg = "accept_file timed out".to_string();
                        crate::receipts::ReceiptStore::record_failed_with_landing(
                            safe_name,
                            &msg,
                            crate::receipts::ReceiptStore::classify_recovery(&msg),
                            receive_id,
                            arrival_for_failure,
                        );
                        return Err(msg);
                    }
                    let (placeholder, save_path) =
                        match super::reserve_unique_file(dir_path, safe_name) {
                            Ok(pair) => pair,
                            Err(e) => {
                                let _ = std::fs::remove_file(&tmp_path);
                                crate::receipts::ReceiptStore::record_failed_with_landing(
                                    safe_name,
                                    &e,
                                    crate::receipts::ReceiptStore::classify_recovery(&e),
                                    receive_id,
                                    arrival_for_failure,
                                );
                                return Err(e);
                            }
                        };
                    drop(placeholder);
                    if cancel_worker.load(Ordering::Acquire) {
                        let _ = std::fs::remove_file(&tmp_path);
                        let _ = std::fs::remove_file(&save_path);
                        let msg = "accept_file timed out".to_string();
                        crate::receipts::ReceiptStore::record_failed_with_landing(
                            safe_name,
                            &msg,
                            crate::receipts::ReceiptStore::classify_recovery(&msg),
                            receive_id,
                            arrival_for_failure,
                        );
                        return Err(msg);
                    }
                    let mut publish_warning: Option<String> = None;
                    if let Err(e) =
                        super::publish_file_durable_sync(&tmp_path, &save_path, dir_path)
                    {
                        if e.is_post_rename() {
                            log::warn!(
                                "Published '{}' to '{}' but post-rename directory sync failed (proceeding to inbox DELETE): {}",
                                safe_name,
                                save_path.display(),
                                e
                            );
                            publish_warning = Some(format!(
                                "Saved locally, but post-rename directory sync failed: {}",
                                e
                            ));
                        } else {
                            let _ = std::fs::remove_file(&tmp_path);
                            let _ = std::fs::remove_file(&save_path);
                            let msg = format!(
                                "Failed to durably publish '{}' to '{}': {}",
                                tmp_path.display(),
                                save_path.display(),
                                e
                            );
                            crate::receipts::ReceiptStore::record_failed_with_landing(
                                safe_name,
                                &msg,
                                crate::receipts::ReceiptStore::classify_recovery(&msg),
                                receive_id,
                                arrival_for_failure,
                            );
                            return Err(msg);
                        }
                    }

                    let delete_res = try_socket_delete_at(&socket_path, &api_path);
                    Ok(super::finalize_durable_landing_with_delete_and_warning(
                        safe_name,
                        &save_path,
                        verified_bytes,
                        receive_id,
                        landing_id.as_deref(),
                        delete_res,
                        publish_warning,
                    ))
                }
                Err(super::SocketGetError::Connect(socket_err)) => {
                    drop(tmp_file);
                    let _ = std::fs::remove_file(&tmp_path);
                    if cancel_worker.load(Ordering::Acquire) {
                        let msg = "accept_file timed out".to_string();
                        crate::receipts::ReceiptStore::record_failed_with_landing(
                            safe_name,
                            &msg,
                            crate::receipts::ReceiptStore::classify_recovery(&msg),
                            receive_id,
                            arrival_for_failure,
                        );
                        return Err(msg);
                    }
                    log::debug!(
                        "macOS: socket unavailable ({}), using non-destructive `tailscale debug localapi` bridge",
                        socket_err
                    );
                    let get_cap = deadline
                        .saturating_sub(std::time::Duration::from_secs(5))
                        .max(std::time::Duration::from_secs(1));
                    super::cli_localapi_accept_durable_with(
                        &name,
                        &save_dir,
                        receive_id,
                        landing_id.as_deref(),
                        Some(&cancel_worker),
                        || try_cli_localapi_list_cancellable(Some(&cancel_worker)),
                        |path, out_file| {
                            let cmd = macos_tailscale_cmd(&["debug", "localapi", "GET", path]);
                            let idle_cap = Some(std::time::Duration::from_secs(60).min(get_cap));
                            let (written, status, stderr) =
                                super::run_command_stdout_to_file_capped_with_idle(
                                    cmd,
                                    out_file,
                                    get_cap,
                                    idle_cap,
                                    Some(&cancel_worker),
                                )?;
                            if !status.success() {
                                return Err(format!(
                                    "tailscale debug localapi GET failed: {}",
                                    stderr.trim()
                                ));
                            }
                            Ok(written)
                        },
                        |src, dst, dir| {
                            super::publish_file_durable_sync(src, dst, dir).map_err(|e| {
                                format!("Failed to durably publish '{}': {}", dst.display(), e)
                            })
                        },
                        |path| try_cli_localapi_delete(path, Some(&cancel_worker)),
                    )
                }
                Err(super::SocketGetError::Other(http_err)) => {
                    drop(tmp_file);
                    let _ = std::fs::remove_file(&tmp_path);
                    let err_msg = if cancel_worker.load(Ordering::Acquire) {
                        "accept_file timed out".to_string()
                    } else {
                        http_err
                    };
                    log::debug!(
                        "macOS: socket accept failed ({}), not falling back to CLI",
                        err_msg
                    );
                    crate::receipts::ReceiptStore::record_failed_with_landing(
                        safe_name,
                        &err_msg,
                        crate::receipts::ReceiptStore::classify_recovery(&err_msg),
                        receive_id,
                        arrival_for_failure,
                    );
                    Err(err_msg)
                }
            }
        });

        tokio::select! {
            res = &mut handle => {
                res.map_err(|e| format!("Task panicked: {}", e))?
            }
            _ = tokio::time::sleep(deadline) => {
                // Finding #12: signal cancellation, shut down the active socket
                // immediately, and AWAIT worker settlement before returning so
                // the worker cannot publish or DELETE after terminal timeout.
                cancel.store(true, Ordering::Release);
                if let Some(stream) = active_stream.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                }
                match handle.await {
                    Ok(worker_res) => worker_res,
                    Err(e) => Err(format!("Task panicked after timeout: {}", e)),
                }
            }
        }
    }

    pub async fn accept_file(
        name: &str,
        save_dir: &str,
        receive_id: Option<&str>,
        landing_id: Option<&str>,
    ) -> Result<String, String> {
        let sock = discover_macos_socket_path();
        accept_file_with_socket_and_deadline_and_landing(
            &sock,
            name,
            save_dir,
            receive_id,
            landing_id,
            std::time::Duration::from_secs(3600),
        )
        .await
    }
}

// ============================================================
// Windows implementation — CLI-based
// ============================================================

#[cfg(windows)]
mod platform {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    const CREATE_NO_WINDOW: u32 = 0x08000000;

    fn tailscale_cmd() -> Command {
        let candidates = [
            r"C:\Program Files\Tailscale\tailscale.exe",
            r"C:\Program Files (x86)\Tailscale\tailscale.exe",
        ];
        let binary = candidates
            .iter()
            .find(|&&path| std::path::Path::new(path).exists())
            .copied()
            .unwrap_or("tailscale");
        let mut cmd = Command::new(binary);
        cmd.creation_flags(CREATE_NO_WINDOW);
        cmd
    }

    fn tailscale_cmd_capped_cancellable(
        args: &[&str],
        cap: std::time::Duration,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<std::process::Output, String> {
        let mut cmd = tailscale_cmd();
        cmd.args(args);
        super::run_command_with_cap_cancellable(cmd, cap, cancel)
    }

    fn tailscale_cmd_capped(
        args: &[&str],
        cap: std::time::Duration,
    ) -> Result<std::process::Output, String> {
        tailscale_cmd_capped_cancellable(args, cap, None)
    }

    /// Non-destructive CLI LocalAPI bridge for Windows when the named pipe is
    /// unavailable (non-admin process). Never calls destructive `tailscale file get`.
    fn try_cli_localapi_list_cancellable(
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<Vec<u8>, String> {
        super::cli_localapi_list_with(|args| {
            tailscale_cmd_capped_cancellable(args, std::time::Duration::from_secs(30), cancel)
        })
    }

    fn try_cli_localapi_delete(
        api_path: &str,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<(), String> {
        let output = tailscale_cmd_capped_cancellable(
            &["debug", "localapi", "DELETE", api_path],
            std::time::Duration::from_secs(20),
            cancel,
        )
        .map_err(|e| format!("Failed to run tailscale debug localapi DELETE: {}", e))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!(
                "tailscale debug localapi DELETE failed: {}",
                stderr.trim()
            ));
        }
        Ok(())
    }

    pub async fn fetch_status_json() -> Result<Vec<u8>, String> {
        tokio::time::timeout(
            std::time::Duration::from_secs(120),
            tokio::task::spawn_blocking(|| {
                // TD-07: capped — hung CLI is terminated and reaped.
                let output =
                    tailscale_cmd_capped(&["status", "--json"], std::time::Duration::from_secs(110))
                        .map_err(|e| {
                            format!(
                                "Could not run tailscale CLI. Make sure Tailscale is installed and in your PATH: {}",
                                e
                            )
                        })?;
                log::debug!(
                    "Windows CLI result: exit={} stdout_len={} stderr_len={}",
                    output.status,
                    output.stdout.len(),
                    output.stderr.len()
                );
                if !output.status.success() {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    return Err(format!("tailscale status failed: {}", stderr));
                }
                Ok(output.stdout)
            }),
        )
        .await
        .map_err(|_| "fetch_status_json timed out".to_string())?
        .map_err(|e| format!("Task panicked: {}", e))?
    }

    /// Send file to peer using tailscale CLI with pre/post `(size, mtime)`
    /// torn-read detection, cooperative cancellation, sleep-jump-guarded
    /// watchdog, and non-600s adaptive cap (`max(3600s, size / 256 KiB/s)`).
    /// Validates regular files, strips `\\?\` verbatim prefixes when short,
    /// and separates positional args with `--`.
    pub async fn send_file_with_progress(
        _peer_id: &str,
        peer_name: &str,
        file_path: &str,
        cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
        on_progress: Option<super::SendProgressCallback>,
    ) -> Result<String, String> {
        use std::sync::atomic::Ordering;

        if cancel.as_deref().is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err("File transfer cancelled".to_string());
        }
        super::validate_cli_peer_name(peer_name)?;
        let meta_before = tokio::fs::metadata(file_path)
            .await
            .map_err(|e| format!("Failed to stat file '{}': {}", file_path, e))?;
        if !meta_before.is_file() {
            return Err(format!(
                "Cannot send '{}': only regular files are supported",
                file_path
            ));
        }
        let before_id = super::snapshot_file_identity(&meta_before);
        let file_size = before_id.len;
        let canonical = tokio::fs::canonicalize(file_path)
            .await
            .map(crate::simplify_canonical_path)
            .unwrap_or_else(|_| std::path::PathBuf::from(file_path));
        let send_path = canonical.to_string_lossy().to_string();
        let args = super::windows_send_file_args(&send_path, peer_name)?;
        let peer_name = peer_name.to_string();
        let filename = canonical
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("file")
            .to_string();

        if let Some(ref cb) = on_progress {
            cb(0, file_size);
        }

        // Adaptive non-600s cap: max(3600s, file_size / 256 KiB/s) so healthy
        // multi-GB transfers are never killed at 10 minutes.
        let cap = super::adaptive_cli_send_cap(file_size);
        let outer_deadline = cap.saturating_add(std::time::Duration::from_secs(10));
        super::run_cancellable_blocking_with_deadline_and_cancel(
            outer_deadline,
            cancel,
            move |cancel| {
                let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
                let output = tailscale_cmd_capped_cancellable(&arg_refs, cap, Some(&cancel))
                    .map_err(|e| format!("Failed to run tailscale file cp: {}", e))?;
                if !output.status.success() {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    return Err(format!("tailscale file cp failed: {}", stderr));
                }
                let meta_after = std::fs::metadata(&send_path)
                    .map_err(|e| format!("Failed to re-stat '{}' after send: {}", send_path, e))?;
                super::verify_file_unchanged(
                    &send_path,
                    before_id,
                    super::snapshot_file_identity(&meta_after),
                )?;
                if let Some(ref cb) = on_progress {
                    cb(file_size, file_size);
                }
                log::debug!("Sent {} to {}", filename, peer_name);
                Ok(format!("Sent file to {}", peer_name))
            },
        )
        .await
    }

    #[allow(dead_code)]
    pub async fn send_file(
        peer_id: &str,
        peer_name: &str,
        file_path: &str,
    ) -> Result<String, String> {
        send_file_with_progress(peer_id, peer_name, file_path, None, None).await
    }

    /// Named pipe path for the Tailscale daemon's local API on Windows.
    const PIPE_PATH: &str = r"\\.\pipe\ProtectedPrefix\Administrators\Tailscale\tailscaled";

    /// Cancellable async HTTP/1.0 GET via the Tailscale named pipe (Finding #11).
    /// Uses Tokio's overlapped named-pipe client so dropping the timed future
    /// cancels/closes the underlying pipe immediately with zero leaked blocking
    /// threads, and caps the response body size.
    async fn try_pipe_get_async(path: &str) -> Result<Vec<u8>, super::SocketGetError> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::windows::named_pipe::ClientOptions;

        const ERROR_PIPE_BUSY: i32 = 231;

        let io = async {
            let mut pipe = loop {
                match ClientOptions::new().open(PIPE_PATH) {
                    Ok(client) => break client,
                    Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    }
                    Err(e) => {
                        return Err(super::SocketGetError::Connect(format!("open pipe: {}", e)));
                    }
                }
            };

            let req = format!(
                "GET {} HTTP/1.0\r\nHost: {}\r\n\r\n",
                path,
                super::LOCALAPI_HOST
            );
            pipe.write_all(req.as_bytes())
                .await
                .map_err(|e| super::SocketGetError::Other(format!("write: {}", e)))?;

            let mut response = Vec::new();
            let mut buf = [0u8; 8192];
            loop {
                let n = pipe
                    .read(&mut buf)
                    .await
                    .map_err(|e| super::SocketGetError::Other(format!("read: {}", e)))?;
                if n == 0 {
                    break;
                }
                if response.len().saturating_add(n) > super::MAX_LOCALAPI_BODY_BYTES {
                    return Err(super::SocketGetError::Other(format!(
                        "Response body exceeded maximum allowed size ({} bytes)",
                        super::MAX_LOCALAPI_BODY_BYTES
                    )));
                }
                response.extend_from_slice(&buf[..n]);
            }

            let header_end = response
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
                .ok_or_else(|| super::SocketGetError::Other("Invalid HTTP response".to_string()))?;

            let headers = String::from_utf8_lossy(&response[..header_end]);
            let status_line = headers.lines().next().unwrap_or("");
            let status_code: u16 = status_line
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            if status_code != 200 {
                // 401/403 means the pipe connected but the daemon rejected our
                // request due to permissions (non-admin process). The CLI bypasses
                // this because tailscale.exe has its own auth, so treat these as
                // Connect errors to trigger the CLI fallback.
                let err_type = if status_code == 401 || status_code == 403 {
                    super::SocketGetError::Connect
                } else {
                    super::SocketGetError::Other
                };
                return Err(err_type(format!("HTTP error: {}", status_line)));
            }

            Ok(response[header_end + 4..].to_vec())
        };

        tokio::time::timeout(super::LOCALAPI_REQUEST_TIMEOUT, io)
            .await
            .map_err(|_| super::SocketGetError::Other("pipe GET timed out".to_string()))?
    }

    async fn try_pipe_delete_async(path: &str) -> Result<(), String> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::windows::named_pipe::ClientOptions;

        const ERROR_PIPE_BUSY: i32 = 231;

        let io = async {
            let mut pipe = loop {
                match ClientOptions::new().open(PIPE_PATH) {
                    Ok(client) => break client,
                    Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    }
                    Err(e) => return Err(format!("open pipe for DELETE: {}", e)),
                }
            };
            let req = format!(
                "DELETE {} HTTP/1.0\r\nHost: {}\r\nConnection: close\r\n\r\n",
                path,
                super::LOCALAPI_HOST
            );
            pipe.write_all(req.as_bytes())
                .await
                .map_err(|e| format!("write DELETE: {}", e))?;
            let mut response = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let n = pipe
                    .read(&mut buf)
                    .await
                    .map_err(|e| format!("read DELETE response: {}", e))?;
                if n == 0 {
                    break;
                }
                if response.len().saturating_add(n) > super::MAX_LOCALAPI_BODY_BYTES {
                    return Err("DELETE response body exceeded maximum size".to_string());
                }
                response.extend_from_slice(&buf[..n]);
            }
            let header_end = response
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
                .ok_or_else(|| "Invalid HTTP response from DELETE".to_string())?;
            let headers = String::from_utf8_lossy(&response[..header_end]);
            let status_line = headers.lines().next().unwrap_or("");
            let status_code: u16 = status_line
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            if status_code != 200 && status_code != 204 && status_code != 404 {
                let body = String::from_utf8_lossy(&response[header_end + 4..]);
                return Err(format!(
                    "Tailscale API error on DELETE ({}): {}",
                    status_code, body
                ));
            }
            Ok(())
        };

        tokio::time::timeout(super::LOCALAPI_REQUEST_TIMEOUT, io)
            .await
            .map_err(|_| "pipe DELETE timed out".to_string())?
    }

    pub async fn delete_inbox_file(name: &str) -> Result<(), String> {
        let api_path = format!("/localapi/v0/files/{}", super::url_encode(name));
        match try_pipe_delete_async(&api_path).await {
            Ok(()) => Ok(()),
            Err(_) => {
                super::run_cancellable_blocking_with_deadline(
                    super::LOCALAPI_REQUEST_TIMEOUT,
                    move |cancel| try_cli_localapi_delete(&api_path, Some(&cancel)),
                )
                .await
            }
        }
    }

    pub async fn get_incoming_files(save_dir: &str) -> Result<Vec<u8>, String> {
        static COALESCER: std::sync::LazyLock<super::IncomingCoalescer> =
            std::sync::LazyLock::new(super::IncomingCoalescer::new);

        COALESCER
            .run(save_dir, || async move {
                match try_pipe_get_async("/localapi/v0/files/").await {
                    Ok(data) => {
                        log::debug!("Windows: pipe file listing OK ({} bytes)", data.len());
                        Ok(data)
                    }
                    Err(super::SocketGetError::Connect(e)) => {
                        log::debug!(
                            "Windows: pipe file listing failed (connect: {}), trying `tailscale debug localapi`",
                            e
                        );
                        super::run_cancellable_blocking_with_deadline(
                            std::time::Duration::from_secs(120),
                            move |cancel| try_cli_localapi_list_cancellable(Some(&cancel)),
                        )
                        .await
                    }
                    Err(super::SocketGetError::Other(e)) => {
                        log::debug!("Windows: pipe file listing failed: {}", e);
                        Err(e)
                    }
                }
            })
            .await
    }

    /// Accept an incoming file on Windows (Audit Bugs #1, #10, #23):
    /// 1. Retries `DELETE`-only if a prior durable publish is awaiting ack.
    /// 2. Tries direct LocalAPI named pipe (`GET` -> temp -> sync ->
    ///    `MoveFileExW(MOVEFILE_WRITE_THROUGH)` + published file flush -> `DELETE`).
    /// 3. If the named pipe cannot be opened (non-admin process), uses the
    ///    non-destructive `tailscale debug localapi` CLI bridge; fails closed
    ///    if unavailable (never invokes destructive `tailscale file get`).
    pub async fn accept_file(
        name: &str,
        save_dir: &str,
        receive_id: Option<&str>,
        landing_id: Option<&str>,
    ) -> Result<String, String> {
        use tokio::io::AsyncWriteExt;
        use tokio::net::windows::named_pipe::ClientOptions;

        const ERROR_PIPE_BUSY: i32 = 231;

        let safe_name = std::path::Path::new(name)
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| "Invalid filename".to_string())?
            .to_string();
        let accept_lock = super::ACCEPT_SERIALIZER.lock_for(&safe_name);
        let _accept_guard = accept_lock.lock().await;
        let api_path = format!("/localapi/v0/files/{}", super::url_encode(name));

        if let Some(saved_path) =
            super::try_retry_pending_inbox_ack_async(&safe_name, landing_id, receive_id, || async {
                match try_pipe_delete_async(&api_path).await {
                    Ok(()) => Ok(()),
                    Err(_) => {
                        let p = api_path.clone();
                        tokio::task::spawn_blocking(move || try_cli_localapi_delete(&p, None))
                            .await
                            .map_err(|e| format!("Task panicked: {}", e))?
                    }
                }
            })
            .await
        {
            return Ok(saved_path);
        }

        if let Some(recorded) =
            super::acknowledge_already_received(name, save_dir, receive_id, landing_id)
        {
            return Ok(recorded);
        }

        let dir_path = std::path::PathBuf::from(save_dir);
        tokio::fs::create_dir_all(&dir_path).await.map_err(|e| {
            super::record_inbox_receive_error(
                &safe_name,
                format!(
                    "Cannot create save directory '{}': {}",
                    dir_path.display(),
                    e
                ),
                receive_id,
                landing_id,
            )
        })?;

        // Attempt direct LocalAPI named pipe first.
        let pipe_open: Result<tokio::net::windows::named_pipe::NamedPipeClient, String> =
            tokio::time::timeout(super::LOCALAPI_REQUEST_TIMEOUT, async {
                loop {
                    match ClientOptions::new().open(PIPE_PATH) {
                        Ok(client) => return Ok(client),
                        Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                        }
                        Err(e) => return Err(format!("open pipe: {}", e)),
                    }
                }
            })
            .await
            .map_err(|_| "Timeout opening Tailscale named pipe".to_string())
            .and_then(|r| r);

        if let Ok(mut pipe) = pipe_open {
            let req = format!(
                "GET {} HTTP/1.0\r\nHost: {}\r\nConnection: close\r\n\r\n",
                api_path,
                super::LOCALAPI_HOST
            );
            let write_ok = tokio::time::timeout(
                super::LOCALAPI_REQUEST_TIMEOUT,
                pipe.write_all(req.as_bytes()),
            )
            .await;
            match write_ok {
                Ok(Ok(())) => {
                    let delete_path = api_path.clone();
                    // Suppress recording a spurious `"failed"` receipt on HTTP
                    // 401/403 since non-admin processes intentionally fall
                    // through to the CLI bridge below.
                    let res = super::receive_http_stream_durable_async_inner(
                        &dir_path,
                        &safe_name,
                        receive_id.map(str::to_string),
                        landing_id.map(str::to_string),
                        std::time::Duration::from_secs(30),
                        std::time::Duration::from_secs(3600),
                        &mut pipe,
                        move || async move { try_pipe_delete_async(&delete_path).await },
                        true,
                    )
                    .await;
                    let _ = pipe.shutdown().await;
                    // Only fall through to CLI bridge if the pipe itself
                    // rejected our non-admin permissions (HTTP 401/403).
                    match res {
                        Err(ref msg) if super::is_http_auth_error(msg) => {
                            log::debug!(
                                "Windows: pipe accept denied ({}), trying `tailscale debug localapi` bridge",
                                msg
                            );
                        }
                        other => return other,
                    }
                }
                Ok(Err(e)) => {
                    let _ = pipe.shutdown().await;
                    let msg = format!("Failed to write request to Tailscale named pipe: {}", e);
                    return Err(super::record_inbox_receive_error(
                        &safe_name, msg, receive_id, landing_id,
                    ));
                }
                Err(_) => {
                    let _ = pipe.shutdown().await;
                    let msg = "Timeout writing GET request to Tailscale named pipe".to_string();
                    return Err(super::record_inbox_receive_error(
                        &safe_name, msg, receive_id, landing_id,
                    ));
                }
            }
        }

        // Fallback to non-destructive `tailscale debug localapi` CLI bridge.
        let name = name.to_string();
        let save_dir = save_dir.to_string();
        let receive_id = receive_id.map(str::to_string);
        let landing_id = landing_id.map(str::to_string);
        let deadline = std::time::Duration::from_secs(3600);
        super::run_cancellable_blocking_with_deadline(deadline, move |cancel| {
            let get_cap = deadline
                .saturating_sub(std::time::Duration::from_secs(10))
                .max(std::time::Duration::from_secs(1));
            super::cli_localapi_accept_durable_with(
                &name,
                &save_dir,
                receive_id,
                landing_id.as_deref(),
                Some(&cancel),
                || try_cli_localapi_list_cancellable(Some(&cancel)),
                |path, out_file| {
                    let mut cmd = tailscale_cmd();
                    cmd.args(["debug", "localapi", "GET", path]);
                    let idle_cap = Some(std::time::Duration::from_secs(60).min(get_cap));
                    let (written, status, stderr) =
                        super::run_command_stdout_to_file_capped_with_idle(
                            cmd,
                            out_file,
                            get_cap,
                            idle_cap,
                            Some(&cancel),
                        )?;
                    if !status.success() {
                        return Err(format!(
                            "tailscale debug localapi GET failed: {}",
                            stderr.trim()
                        ));
                    }
                    Ok(written)
                },
                |src, dst, dir| {
                    super::publish_file_durable_sync(src, dst, dir).map_err(|e| {
                        format!("Failed to durably publish '{}': {}", dst.display(), e)
                    })
                },
                |path| try_cli_localapi_delete(path, Some(&cancel)),
            )
        })
        .await
    }
}

// ============================================================
// Public API (platform-agnostic)
// ============================================================

/// Extract the machine name from a Tailscale DNS name and prettify it.
/// e.g. "my-laptop.tail1234.ts.net." -> "My Laptop"
///      "pixel-10-pro-xl.tail1234.ts.net." -> "Pixel 10 Pro XL"
/// Raw machine name from DNS (e.g. "pixel-10-pro-xl.tail1234.ts.net." -> "pixel-10-pro-xl").
/// This is what the CLI expects for `tailscale file cp`.
fn raw_machine_name(dns_name: &str) -> Option<String> {
    let name = dns_name.split('.').next().filter(|s| !s.is_empty())?;
    Some(name.to_string())
}

/// Prettified display name from DNS (e.g. "pixel-10-pro-xl" -> "Pixel 10 Pro XL").
fn display_name_from_dns(dns_name: &str) -> Option<String> {
    let name = dns_name.split('.').next().filter(|s| !s.is_empty())?;
    Some(prettify_name(name))
}

fn prettify_name(name: &str) -> String {
    name.split(['-', '_'])
        .map(|word| {
            if word.chars().all(|c| c.is_ascii_digit()) {
                return word.to_string();
            }
            // Common abbreviations that should be uppercase
            let upper = word.to_uppercase();
            match upper.as_str() {
                "XL" | "XS" | "SE" | "TV" | "PC" | "NAS" | "VM" | "VPN" | "USB" | "NUC" | "AI"
                | "IO" | "UK" | "US" | "EU" => upper,
                _ => {
                    let mut chars = word.chars();
                    match chars.next() {
                        Some(c) => c.to_uppercase().to_string() + &chars.as_str().to_lowercase(),
                        None => String::new(),
                    }
                }
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) fn parse_status_peers(body: &[u8]) -> Result<Vec<Peer>, String> {
    let status: TailscaleStatus = serde_json::from_slice(body).map_err(|e| {
        log::error!("fetch_status: PARSE ERROR: {}", e);
        let preview = String::from_utf8_lossy(&body[..body.len().min(200)]);
        log::debug!("JSON preview: {}", preview);
        format!("Failed to parse status: {}", e)
    })?;

    // Holistic Finding #9: validate BackendState before publishing discovery
    // results so stopped/logged-out/unapproved daemons never report success.
    validate_backend_state(
        status.backend_state.as_deref(),
        status.auth_url.as_deref(),
        status.health.as_deref(),
    )?;

    let mut peers = Vec::new();

    if let Some(self_node) = status.self_node {
        let dns = self_node.dns_name.unwrap_or_default();
        let host = self_node.host_name.unwrap_or_default();
        let machine = raw_machine_name(&dns).unwrap_or_else(|| host.clone());
        let display = display_name_from_dns(&dns).unwrap_or_else(|| host.clone());
        peers.push(Peer {
            id: self_node.id.unwrap_or_default(),
            public_key: self_node.public_key.unwrap_or_default(),
            hostname: host,
            dns_name: dns,
            display_name: display,
            machine_name: machine,
            os: self_node.os.unwrap_or_default(),
            ips: self_node.tailscale_ips.unwrap_or_default(),
            online: self_node.online.unwrap_or(true),
            is_self: true,
            is_exit_node: self_node.exit_node_option.unwrap_or(false),
        });
    }

    if let Some(peer_map) = status.peer {
        for (_key, p) in peer_map {
            let dns = p.dns_name.unwrap_or_default();
            let host = p.host_name.unwrap_or_default();
            let machine = raw_machine_name(&dns).unwrap_or_else(|| host.clone());
            let display = display_name_from_dns(&dns).unwrap_or_else(|| host.clone());
            peers.push(Peer {
                id: p.id.unwrap_or_default(),
                public_key: p.public_key.unwrap_or_default(),
                hostname: host,
                dns_name: dns,
                display_name: display,
                machine_name: machine,
                os: p.os.unwrap_or_default(),
                ips: p.tailscale_ips.unwrap_or_default(),
                online: p.online.unwrap_or(false),
                is_self: false,
                is_exit_node: p.exit_node_option.unwrap_or(false),
            });
        }
    }

    peers.sort_by(|a, b| {
        a.display_name
            .to_lowercase()
            .cmp(&b.display_name.to_lowercase())
    });

    Ok(peers)
}

pub async fn fetch_status() -> Result<Vec<Peer>, String> {
    let body = platform::fetch_status_json().await?;
    log::debug!("fetch_status: got {} bytes of JSON", body.len());
    parse_status_peers(&body)
}

/// Additive (browser M1): expose the raw `tailscale status --json` payload so
/// the browser can read fields the Taildrop `Peer` struct intentionally drops
/// — notably the SSH capability hints (`CapMap` `cap/ssh`, `sshHostKeys`).
/// This does NOT modify `fetch_status` or the existing Taildrop flow; it is a
/// read-only passthrough to the same platform call.
pub async fn fetch_status_json_raw() -> Result<Vec<u8>, String> {
    platform::fetch_status_json().await
}

pub async fn send_file_to_peer(
    peer_id: &str,
    peer_name: &str,
    file_path: &str,
) -> Result<String, String> {
    send_file_to_peer_with_progress(peer_id, peer_name, file_path, None, None).await
}

/// Progress- and cancellation-aware variant of [`send_file_to_peer`] exposing
/// both `peer_id` (for LocalAPI PUT) and `peer_name` (for CLI fallback) for
/// Wave 2 control-plane callers.
#[allow(dead_code)] // Wired by Wave 2 control-plane
pub async fn send_file_to_peer_with_progress(
    peer_id: &str,
    peer_name: &str,
    file_path: &str,
    cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    on_progress: Option<SendProgressCallback>,
) -> Result<String, String> {
    platform::send_file_with_progress(peer_id, peer_name, file_path, cancel, on_progress).await
}

/// Send `file_path` to `peer_target` with real byte-progress reporting,
/// progress-based stall watchdog, cooperative cancellation, and pre/post
/// `(size, mtime)` torn-read detection.
#[allow(dead_code)] // Wired by Wave 2 control-plane
pub async fn send_file_with_progress(
    file_path: &str,
    peer_target: &str,
    cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    on_progress: Option<std::sync::Arc<dyn Fn(u64, u64) + Send + Sync>>,
) -> Result<(), String> {
    send_file_to_peer_with_progress(peer_target, peer_target, file_path, cancel, on_progress)
        .await
        .map(|_| ())
}

/// Parse raw incoming-file JSON from daemon LocalAPI or CLI fallback and
/// assign stable per-arrival `landing_id`s to live daemon entries (Oracle R2 P1).
pub(crate) fn parse_and_correlate_incoming_files(body: &[u8]) -> Result<Vec<IncomingFile>, String> {
    // The Tailscale daemon returns `null` (not `[]`) when no files are pending.
    // Handle that gracefully instead of failing the parse.
    let body_str = String::from_utf8_lossy(body);
    let mut files: Vec<IncomingFile> = if body_str.trim() == "null" || body_str.trim().is_empty() {
        Vec::new()
    } else {
        serde_json::from_slice(body).map_err(|e| format!("Failed to parse files: {}", e))?
    };
    crate::receipts::ReceiptStore::reconcile_inbox_arrivals(&mut files);
    Ok(files)
}

pub async fn fetch_incoming_files(save_dir: &str) -> Result<Vec<IncomingFile>, String> {
    let body = platform::get_incoming_files(save_dir).await?;
    parse_and_correlate_incoming_files(&body)
}

#[allow(dead_code)] // kept for legacy callers/tests
pub async fn accept_incoming_file(name: &str, save_dir: &str) -> Result<String, String> {
    accept_incoming_file_with_id(name, save_dir, None).await
}

pub async fn accept_incoming_file_with_id(
    name: &str,
    save_dir: &str,
    receive_id: Option<&str>,
) -> Result<String, String> {
    accept_incoming_file_with_ids(name, save_dir, receive_id, None).await
}

pub async fn accept_incoming_file_with_ids(
    name: &str,
    save_dir: &str,
    receive_id: Option<&str>,
    landing_id: Option<&str>,
) -> Result<String, String> {
    platform::accept_file(name, save_dir, receive_id, landing_id).await
}

/// Retry daemon inbox `DELETE`-only cleanup for any previously durably saved
/// landings whose initial `DELETE` failed and which still appear in
/// `inbox_files`. Returns the `(filename, arrival_id)` pairs that were
/// successfully cleaned up so callers can filter them out immediately.
pub async fn retry_pending_inbox_acks(
    inbox_files: &[IncomingFile],
) -> Vec<(String, Option<String>)> {
    retry_pending_inbox_acks_with(inbox_files, |name| async move {
        platform::delete_inbox_file(&name).await
    })
    .await
}

pub(crate) async fn retry_pending_inbox_acks_with<F, Fut>(
    inbox_files: &[IncomingFile],
    mut do_delete: F,
) -> Vec<(String, Option<String>)>
where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    let pending_list = crate::receipts::ReceiptStore::snapshot_pending_inbox_acks();
    let mut cleared = Vec::new();
    for pending in pending_list {
        let matches_inbox = inbox_files.iter().any(|item| {
            item.name == pending.filename
                && item.size == pending.size
                && (pending.arrival_id.is_none() || item.landing_id == pending.arrival_id)
        });
        if !matches_inbox {
            continue;
        }
        let lock = ACCEPT_SERIALIZER.lock_for(&pending.filename);
        let _guard = lock.lock().await;
        // Re-verify under lock that this pending ack is still outstanding.
        if crate::receipts::ReceiptStore::find_pending_inbox_ack(
            &pending.filename,
            pending.arrival_id.as_deref(),
        )
        .is_none()
        {
            continue;
        }
        match do_delete(pending.filename.clone()).await {
            Ok(()) => {
                crate::receipts::ReceiptStore::clear_pending_inbox_ack(
                    &pending.filename,
                    &pending.saved_path,
                    pending.arrival_id.as_deref(),
                );
                crate::receipts::ReceiptStore::resolve_saved_pending_ack(
                    &pending.filename,
                    &pending.saved_path,
                    None,
                    pending.arrival_id.as_deref(),
                );
                cleared.push((pending.filename, pending.arrival_id));
            }
            Err(e) => {
                log::debug!(
                    "Background pending inbox DELETE retry for '{}' failed (will retry): {}",
                    pending.filename,
                    e
                );
            }
        }
    }
    cleared
}

// ============================================================
// Tests — crate-root, runs on all platforms
// ============================================================

#[cfg(test)]
mod tests {
    #[cfg(target_os = "macos")]
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn oracle_receive_setup_failure_records_original_landing() {
        let _g = crate::receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        crate::receipts::ReceiptStore::reset_for_tests();
        let dir = temp_test_dir("oracle-receive-setup");
        let blocked = dir.join("not-a-directory");
        std::fs::write(&blocked, b"keep").unwrap();
        let result = platform::accept_file_with_socket_and_deadline_and_landing(
            "/nonexistent/oracle.sock",
            "report.txt",
            blocked.to_str().unwrap(),
            Some("receive-setup"),
            Some("original-arrival"),
            std::time::Duration::from_secs(2),
        )
        .await;
        assert!(result.is_err());
        let receipts = crate::receipts::ReceiptStore::snapshot_for_tests();
        let failed = receipts
            .iter()
            .find(|r| r.status == "failed")
            .expect("setup failure needs a receipt");
        assert_eq!(failed.landing_id.as_deref(), Some("original-arrival"));
        assert_eq!(failed.receive_id.as_deref(), Some("receive-setup"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn oracle_cli_download_stalled_stdout_honors_deadline() {
        let dir = temp_test_dir("oracle_cli_deadline");
        let mut out = std::fs::File::create(dir.join("partial")).unwrap();
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "exec sleep 2"]);
        let start = std::time::Instant::now();
        let result = run_command_stdout_to_file_capped(
            cmd,
            &mut out,
            std::time::Duration::from_millis(100),
            None,
        );
        let elapsed = start.elapsed();
        let _ = std::fs::remove_dir_all(dir);
        assert!(result.is_err(), "stalled command must time out: {result:?}");
        assert!(
            elapsed < std::time::Duration::from_millis(1500),
            "deadline did not stop stdout read: {elapsed:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn oracle_cli_download_closed_stdout_honors_deadline() {
        let dir = temp_test_dir("oracle_cli_closed_stdout");
        let mut out = std::fs::File::create(dir.join("partial")).unwrap();
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "exec 1>&-; exec sleep 2"]);
        let start = std::time::Instant::now();
        let result = run_command_stdout_to_file_capped(
            cmd,
            &mut out,
            std::time::Duration::from_millis(100),
            None,
        );
        let elapsed = start.elapsed();
        let _ = std::fs::remove_dir_all(dir);
        assert!(
            result.is_err(),
            "live child with closed stdout must time out: {result:?}"
        );
        assert!(
            elapsed < std::time::Duration::from_millis(1500),
            "deadline did not stop wait: {elapsed:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn oracle_cli_download_stalled_stdout_honors_cancellation() {
        let dir = temp_test_dir("oracle_cli_cancel");
        let mut out = std::fs::File::create(dir.join("partial")).unwrap();
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "exec sleep 2"]);
        let start = std::time::Instant::now();
        let result = std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(std::time::Duration::from_millis(100));
                cancel.store(true, std::sync::atomic::Ordering::Release);
            });
            run_command_stdout_to_file_capped(
                cmd,
                &mut out,
                std::time::Duration::from_secs(10),
                Some(&cancel),
            )
        });
        let elapsed = start.elapsed();
        let _ = std::fs::remove_dir_all(dir);
        assert!(
            result.is_err(),
            "stalled command must be cancelled: {result:?}"
        );
        assert!(
            elapsed < std::time::Duration::from_millis(1500),
            "cancel did not stop stdout read: {elapsed:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn oracle_cli_download_preserves_output_and_exit_status() {
        let dir = temp_test_dir("oracle_cli_output");
        let path = dir.join("download");
        let mut out = std::fs::File::create(&path).unwrap();
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "printf payload; printf warning >&2; exit 7"]);
        let (written, status, stderr) = run_command_stdout_to_file_capped(
            cmd,
            &mut out,
            std::time::Duration::from_secs(5),
            None,
        )
        .unwrap();
        assert_eq!(written, 7);
        assert_eq!(std::fs::read(path).unwrap(), b"payload");
        assert_eq!(status.code(), Some(7));
        assert_eq!(stderr, "warning");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn oracle_lost_delete_response_does_not_discard_next_arrival() {
        use std::io::Write;
        let _g = crate::receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        crate::receipts::ReceiptStore::reset_for_tests();
        let dir = temp_test_dir("oracle_next_arrival");
        let listing = br#"[{"Name":"report.txt","Size":5}]"#;
        let first = parse_and_correlate_incoming_files(listing).unwrap();
        let first_id = first[0].landing_id.as_deref().unwrap();
        let old_path = cli_localapi_accept_durable_with(
            "report.txt",
            dir.to_str().unwrap(),
            None,
            Some(first_id),
            None,
            || Ok(listing.to_vec()),
            |_, out| {
                out.write_all(b"first").unwrap();
                Ok(5)
            },
            |src, dst, dir| publish_file_durable_sync(src, dst, dir).map_err(|e| e.to_string()),
            |_| Err("DELETE succeeded but its response was lost".into()),
        )
        .unwrap();
        parse_and_correlate_incoming_files(b"[]").unwrap();
        let next = parse_and_correlate_incoming_files(listing).unwrap();
        let mut downloaded = false;
        let new_path = cli_localapi_accept_durable_with(
            "report.txt",
            dir.to_str().unwrap(),
            None,
            next[0].landing_id.as_deref(),
            None,
            || Ok(listing.to_vec()),
            |_, out| {
                downloaded = true;
                out.write_all(b"other").unwrap();
                Ok(5)
            },
            |src, dst, dir| publish_file_durable_sync(src, dst, dir).map_err(|e| e.to_string()),
            |_| Ok(()),
        )
        .unwrap();
        assert!(downloaded, "a replacement arrival must GET before DELETE");
        assert_ne!(new_path, old_path);
        assert_eq!(std::fs::read(old_path).unwrap(), b"first");
        assert_eq!(std::fs::read(new_path).unwrap(), b"other");
        let _ = std::fs::remove_dir_all(dir);
    }

    use super::*;

    // --- TD-07: run_command_with_cap ---

    #[test]
    fn capped_command_returns_output_on_success() {
        let mut cmd = std::process::Command::new("echo");
        cmd.arg("hello-td07");
        let out = run_command_with_cap(cmd, std::time::Duration::from_secs(10)).unwrap();
        assert!(out.status.success());
        assert!(String::from_utf8_lossy(&out.stdout).contains("hello-td07"));
    }

    /// Reopen-finding regression: output larger than the OS pipe capacity
    /// (64 KiB) must complete successfully, not deadlock-until-killed. The
    /// old runner read only after exit, so a full pipe blocked the child
    /// forever and it was killed as "timed out".
    #[test]
    fn capped_command_survives_pipe_capacity_output() {
        // ~1 MiB on stdout alone — 16x the macOS pipe capacity.
        let mut cmd = std::process::Command::new("sh");
        cmd.args([
            "-c",
            "dd if=/dev/zero bs=1024 count=1024 2>/dev/null | tr '\\0' 'x'",
        ]);
        let start = std::time::Instant::now();
        let out = run_command_with_cap(cmd, std::time::Duration::from_secs(30)).unwrap();
        assert!(out.status.success(), "healthy command must not be killed");
        assert!(
            out.stdout.len() >= 1024 * 1024,
            "all output must be captured: got {}",
            out.stdout.len()
        );
        assert!(
            start.elapsed() < std::time::Duration::from_secs(10),
            "must not stall on a full pipe (took {:?})",
            start.elapsed()
        );
    }

    /// Same for stderr.
    #[test]
    fn capped_command_survives_pipe_capacity_stderr() {
        let mut cmd = std::process::Command::new("sh");
        // 1 MiB of 'y' written to stderr only.
        cmd.args([
            "-c",
            "{ dd if=/dev/zero bs=1024 count=1024 2>/dev/null; } | tr '\\0' 'y' 1>&2",
        ]);
        let out = run_command_with_cap(cmd, std::time::Duration::from_secs(30)).unwrap();
        assert!(out.status.success());
        assert!(
            out.stderr.len() >= 1024 * 1024,
            "stderr must drain concurrently: got {}",
            out.stderr.len()
        );
    }

    #[test]
    fn capped_command_terminates_and_errors_past_deadline() {
        // `sleep 30` would hold a thread for 30s if orphaned. The cap must
        // terminate the child AND return a timeout error promptly.
        let mut cmd = std::process::Command::new("sleep");
        cmd.arg("30");
        let start = std::time::Instant::now();
        let result = run_command_with_cap(cmd, std::time::Duration::from_millis(300));
        let elapsed = start.elapsed();
        assert!(result.is_err(), "cap expiry must be an error");
        let msg = result.unwrap_err();
        assert!(
            msg.contains("timed out"),
            "error must name the timeout: {}",
            msg
        );
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "must return promptly after the cap (took {:?})",
            elapsed
        );
    }

    #[test]
    fn capped_command_captures_nonzero_exit() {
        let cmd = std::process::Command::new("false");
        let out = run_command_with_cap(cmd, std::time::Duration::from_secs(10)).unwrap();
        assert!(!out.status.success(), "nonzero exit must be visible");
    }

    // --- url_encode ---

    #[test]
    fn url_encode_plain() {
        assert_eq!(url_encode("hello"), "hello");
    }

    #[test]
    fn url_encode_spaces() {
        assert_eq!(url_encode("hello world"), "hello%20world");
    }

    #[test]
    fn url_encode_slashes() {
        assert_eq!(url_encode("path/to/file"), "path%2Fto%2Ffile");
    }

    #[test]
    fn url_encode_unreserved() {
        assert_eq!(url_encode("-_.~"), "-_.~");
    }

    #[test]
    fn url_encode_unicode() {
        assert_eq!(url_encode("é"), "%C3%A9");
    }

    // --- prettify_name ---

    #[test]
    fn prettify_basic() {
        assert_eq!(prettify_name("my-laptop"), "My Laptop");
    }

    #[test]
    fn prettify_abbreviations() {
        assert_eq!(prettify_name("pixel-10-pro-xl"), "Pixel 10 Pro XL");
        assert_eq!(prettify_name("home-nas"), "Home NAS");
    }

    #[test]
    fn prettify_more_abbreviations() {
        assert_eq!(prettify_name("macbook-pro-se"), "Macbook Pro SE");
        assert_eq!(prettify_name("server-tv"), "Server TV");
        assert_eq!(prettify_name("office-pc"), "Office PC");
        assert_eq!(prettify_name("dev-vm"), "Dev VM");
        assert_eq!(prettify_name("work-vpn"), "Work VPN");
        assert_eq!(prettify_name("mini-nuc"), "Mini NUC");
    }

    #[test]
    fn prettify_underscores() {
        assert_eq!(prettify_name("my_device"), "My Device");
    }

    #[test]
    fn prettify_digit_only_word() {
        assert_eq!(prettify_name("node-100"), "Node 100");
    }

    #[test]
    fn prettify_empty() {
        assert_eq!(prettify_name(""), "");
    }

    // --- raw_machine_name ---

    #[test]
    fn raw_machine_name_basic() {
        assert_eq!(
            raw_machine_name("pixel.tail1234.ts.net."),
            Some("pixel".to_string())
        );
    }

    #[test]
    fn raw_machine_name_no_dot() {
        assert_eq!(raw_machine_name("hostname"), Some("hostname".to_string()));
    }

    #[test]
    fn raw_machine_name_empty() {
        assert_eq!(raw_machine_name(""), None);
    }

    #[test]
    fn raw_machine_name_trailing_dot_only() {
        assert_eq!(raw_machine_name("."), None);
    }

    // --- display_name_from_dns ---

    #[test]
    fn display_name_from_dns_basic() {
        assert_eq!(
            display_name_from_dns("my-laptop.tail9999.ts.net."),
            Some("My Laptop".to_string())
        );
    }

    #[test]
    fn display_name_from_dns_none() {
        assert_eq!(display_name_from_dns(""), None);
    }

    // --- unique_save_path ---

    #[test]
    fn unique_save_path_no_conflict() {
        let dir = std::env::temp_dir().join("taildrop_test_no_conflict");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = unique_save_path(&dir, "test.txt");
        assert_eq!(path, dir.join("test.txt"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unique_save_path_with_conflict() {
        let dir = std::env::temp_dir().join("taildrop_test_conflict");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("test.txt"), "first").unwrap();
        std::fs::write(dir.join("test (1).txt"), "second").unwrap();
        let path = unique_save_path(&dir, "test.txt");
        assert_eq!(path, dir.join("test (2).txt"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- timestamp_tag ---

    #[test]
    fn timestamp_tag_is_monotonic() {
        let a = timestamp_tag();
        let b = timestamp_tag();
        assert!(
            b >= a,
            "timestamp_tag should be monotonically non-decreasing"
        );
    }

    #[test]
    fn timestamp_tag_counter_increments() {
        let _g = crate::receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        // Rapid calls should produce different tags (counter increments).
        let a = timestamp_tag();
        let b = timestamp_tag();
        assert_ne!(a, b, "consecutive calls must produce different tags");
    }

    // --- accept_file_with_getter path traversal ---

    #[test]
    fn accept_file_rejects_path_traversal_dotdot() {
        let _iso = super::staging_guard::StagingRootGuard::new("traversal_dotdot");
        let _g = crate::receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        // The function sanitizes name via Path::file_name(), so "../etc/passwd"
        // becomes just "passwd". We test that the function does NOT create a
        // file outside save_dir by checking it doesn't error on a safe name
        // but would error on a purely traversal-only name like "../".
        let dir = std::env::temp_dir().join("taildrop_test_traversal");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // "../" has no file_name component → should error "Invalid filename"
        let result = accept_file_with_getter("../", dir.to_str().unwrap(), |_| Ok(()));
        assert!(result.is_err(), "path traversal should be rejected");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn accept_file_accepts_normal_filename() {
        let _iso = super::staging_guard::StagingRootGuard::new("normal_name");
        let _g = crate::receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let dir = std::env::temp_dir().join("taildrop_test_normal_name");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // A normal filename with a no-op getter should find no file and error,
        // but the name itself should pass sanitization (not "Invalid filename").
        let result = accept_file_with_getter("photo.jpg", dir.to_str().unwrap(), |_| Ok(()));
        assert!(result.is_err(), "should fail because file doesn't appear");
        assert!(
            !result.unwrap_err().contains("Invalid filename"),
            "normal filename should pass sanitization"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- accept_file_with_getter P0 regression tests ---

    /// Helper: build a `run_get` fake that simulates `tailscale file get`
    /// delivering files into the (staging) directory it is handed.
    fn fake_cli_delivering(
        files: Vec<(&'static str, &'static str)>,
    ) -> impl FnOnce(&std::path::Path) -> Result<(), String> {
        move |staging: &std::path::Path| {
            for (name, content) in files {
                std::fs::write(staging.join(name), content).map_err(|e| e.to_string())?;
            }
            Ok(())
        }
    }

    fn temp_test_dir(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("taildrop_test_{}", label));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn accept_returns_path_content_actually_landed_in() {
        let _iso = super::staging_guard::StagingRootGuard::new("actual_path");
        let _g = crate::receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let dir = temp_test_dir("actual_path");
        // A same-named file already exists — the move must not clobber it and
        // must return the path the NEW content landed in.
        std::fs::write(dir.join("report.pdf"), "old").unwrap();

        let result = accept_file_with_getter(
            "report.pdf",
            dir.to_str().unwrap(),
            fake_cli_delivering(vec![("report.pdf", "new")]),
        )
        .unwrap();

        let returned = std::path::PathBuf::from(&result);
        assert_eq!(
            returned,
            dir.join("report (1).pdf"),
            "new content must land in a distinct file"
        );
        assert_eq!(
            std::fs::read_to_string(returned).unwrap(),
            "new",
            "returned path must contain the new content"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("report.pdf")).unwrap(),
            "old",
            "pre-existing file must never be overwritten"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn accept_concurrent_double_accept_yields_two_distinct_files() {
        let _iso = super::staging_guard::StagingRootGuard::new("double_accept");
        let _g = crate::receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let dir = temp_test_dir("double_accept");
        let dir_str = dir.to_str().unwrap().to_string();

        let (first, second) = std::thread::scope(|s| {
            let h1 = s.spawn(|| {
                accept_file_with_getter(
                    "report.pdf",
                    &dir_str,
                    fake_cli_delivering(vec![("report.pdf", "first")]),
                )
            });
            let h2 = s.spawn(|| {
                accept_file_with_getter(
                    "report.pdf",
                    &dir_str,
                    fake_cli_delivering(vec![("report.pdf", "second")]),
                )
            });
            (h1.join().unwrap(), h2.join().unwrap())
        });

        let p1 = std::path::PathBuf::from(first.expect("first accept should succeed"));
        let p2 = std::path::PathBuf::from(second.expect("second accept should succeed"));
        assert_ne!(p1, p2, "double accept must yield two distinct files");
        assert_eq!(std::fs::read_to_string(&p1).unwrap(), "first");
        assert_eq!(std::fs::read_to_string(&p2).unwrap(), "second");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn accept_moves_collateral_files_without_losing_them() {
        let _iso = super::staging_guard::StagingRootGuard::new("collateral");
        let _g = crate::receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let dir = temp_test_dir("collateral");
        // The CLI drains the whole inbox: two pending files arrive even though
        // only one was accepted. Both must end up in the save dir (the old
        // single-new-entry heuristic lost track with 2+ pending files).
        let result = accept_file_with_getter(
            "wanted.txt",
            dir.to_str().unwrap(),
            fake_cli_delivering(vec![("wanted.txt", "wanted"), ("other.txt", "other")]),
        )
        .unwrap();

        assert_eq!(
            std::path::PathBuf::from(&result),
            dir.join("wanted.txt"),
            "must return the path of the requested file"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("other.txt")).unwrap(),
            "other"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn accept_rejects_uncorrelated_empty_drain_even_if_file_exists() {
        let _iso = super::staging_guard::StagingRootGuard::new("already_received");
        let _g = crate::receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        crate::receipts::ReceiptStore::reset_for_tests();
        let dir = temp_test_dir("already_received");
        // An unrelated preexisting file in save_dir MUST NOT turn an empty
        // uncorrelated CLI drain into a false success (Oracle P1).
        std::fs::write(dir.join("note.txt"), "unrelated preexisting").unwrap();
        let err =
            accept_file_with_getter("note.txt", dir.to_str().unwrap(), |_| Ok(())).unwrap_err();
        assert!(
            err.contains("note.txt"),
            "empty uncorrelated drain must fail naming the missing file: {err}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("note.txt")).unwrap(),
            "unrelated preexisting"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Oracle R1 & R2 P1 regression:
    /// 1. Pre-existing unrelated `B.txt` + batch `A+B1`: accepting `A` lands
    ///    `B1` as `B (1).txt` with `B1`'s discovery `arrival_id`; queued accept
    ///    of `B1` resolves `B (1).txt` (not preexisting `B.txt`), binds
    ///    `receive_id` for idempotent retry, and rejects uncorrelated empty drains.
    /// 2. Successive collateral batches (`A+B1` left unacknowledged -> empty
    ///    listing -> `C+B2` with same name `B.txt`, including same byte size):
    ///    accepting `C` lands `B2` with `B2`'s fresh `arrival_id`, and queued
    ///    accept of `B2` resolves `B2` (NEVER stale `B1`), while uncorrelated
    ///    empty drains fail closed.
    #[test]
    fn oracle_p1_collateral_collision_resolves_new_landing_and_rejects_uncorrelated_empty_drain() {
        let _iso = super::staging_guard::StagingRootGuard::new("oracle_p1_collateral");
        let _g = crate::receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        crate::receipts::ReceiptStore::reset_for_tests();
        let dir = temp_test_dir("oracle_p1_collateral");
        let dir_str = dir.to_str().unwrap();

        // Pre-existing unrelated B.txt already sits in save_dir.
        std::fs::write(dir.join("B.txt"), "preexisting unrelated B").unwrap();

        // 1. Discovery lists A.txt + B.txt and assigns stable arrival IDs.
        let batch1 = parse_and_correlate_incoming_files(
            br#"[{"Name":"A.txt","Size":5},{"Name":"B.txt","Size":5}]"#,
        )
        .unwrap();
        let id_a = batch1[0].landing_id.clone().expect("A arrival id");
        let id_b = batch1[1].landing_id.clone().expect("B arrival id");
        // Repeated poll of the unchanged inbox keeps the exact same IDs.
        let batch1_again = parse_and_correlate_incoming_files(
            br#"[{"Name":"A.txt","Size":5},{"Name":"B.txt","Size":5}]"#,
        )
        .unwrap();
        assert_eq!(batch1_again[0].landing_id.as_deref(), Some(id_a.as_str()));
        assert_eq!(batch1_again[1].landing_id.as_deref(), Some(id_b.as_str()));

        // Accepting A.txt drains both A.txt and new B.txt; new B collides with
        // preexisting B.txt and lands as `B (1).txt` correlated to `id_b`.
        let landed_a = accept_file_inner_cancellable_with_landing(
            "A.txt",
            dir_str,
            fake_cli_delivering(vec![("A.txt", "new A"), ("B.txt", "new B")]),
            false,
            Some("rid-a"),
            Some(&id_a),
            None,
        )
        .unwrap();
        assert_eq!(std::path::PathBuf::from(&landed_a), dir.join("A.txt"));
        assert_eq!(
            std::fs::read_to_string(dir.join("B (1).txt")).unwrap(),
            "new B"
        );

        // 2. Queued accept for B.txt carrying `id_b` resolves `B (1).txt` ("new B")
        //    — NOT preexisting `B.txt` — and binds `rid-b`.
        let landed_b = acknowledge_already_received("B.txt", dir_str, Some("rid-b"), Some(&id_b))
            .expect("queued accept carrying B's arrival id must resolve collision-renamed landing");
        assert_eq!(std::path::PathBuf::from(&landed_b), dir.join("B (1).txt"));
        assert_eq!(std::fs::read_to_string(&landed_b).unwrap(), "new B");

        // 3. Idempotent retry with the same receive_id resolves `B (1).txt`
        //    immediately without draining.
        assert_eq!(
            acknowledge_already_received("B.txt", dir_str, Some("rid-b"), None).as_deref(),
            Some(landed_b.as_str())
        );

        // 4. Subsequent uncorrelated empty drain MUST be rejected even though
        //    preexisting `B.txt` and `B (1).txt` exist in save_dir.
        let err = accept_file_inner_cancellable_with_landing(
            "B.txt",
            dir_str,
            |_| Ok(()),
            false,
            Some("rid-c"),
            None,
            None,
        )
        .expect_err("empty uncorrelated drain must not manufacture success from preexisting B.txt");
        assert!(err.message.contains("B.txt"), "{err:?}");

        // 5. Oracle R2 successive collateral batches:
        //    Batch A1+B1 (same 6-byte size as later B2) leaves B1 unacknowledged;
        //    empty listing clears active inbox; Batch C+B2 lands fresh B2; queued
        //    accept for B2 MUST return fresh B2 and NEVER stale B1.
        let dir2 = temp_test_dir("oracle_r2_successive_collateral");
        let dir2_str = dir2.to_str().unwrap();
        let poll_1 = parse_and_correlate_incoming_files(
            br#"[{"Name":"A.txt","Size":5},{"Name":"B.txt","Size":6}]"#,
        )
        .unwrap();
        let id_a1 = poll_1[0].landing_id.clone().unwrap();
        let id_b1 = poll_1[1].landing_id.clone().unwrap();
        let _ = accept_file_inner_cancellable_with_landing(
            "A.txt",
            dir2_str,
            fake_cli_delivering(vec![("A.txt", "new A"), ("B.txt", "old B1")]),
            false,
            Some("rid-a1"),
            Some(&id_a1),
            None,
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir2.join("B.txt")).unwrap(),
            "old B1"
        );

        // Empty inbox listing clears old arrival identity.
        assert!(parse_and_correlate_incoming_files(b"null")
            .unwrap()
            .is_empty());

        // New batch C + B2 (identical filename `B.txt` and identical 6-byte size!).
        let poll_2 = parse_and_correlate_incoming_files(
            br#"[{"Name":"C.txt","Size":5},{"Name":"B.txt","Size":6}]"#,
        )
        .unwrap();
        let id_c = poll_2[0].landing_id.clone().unwrap();
        let id_b2 = poll_2[1].landing_id.clone().unwrap();
        assert_ne!(
            id_b1, id_b2,
            "fresh arrival after empty listing must get a new id"
        );

        // Before C drains B2, an empty drain for B2 fails closed (never claims old B1!).
        let premature = accept_file_inner_cancellable_with_landing(
            "B.txt",
            dir2_str,
            |_| Ok(()),
            false,
            Some("rid-b2-premature"),
            Some(&id_b2),
            None,
        )
        .expect_err("unlanded B2 must fail closed rather than claiming unacknowledged old B1");
        assert!(premature.message.contains("B.txt"), "{premature:?}");

        // Accept C drains C + B2 while a concurrent empty poll fires mid-drain;
        // pre-drain snapshot still binds B2 to `id_b2` (never stale `id_b1`).
        let _ = accept_file_inner_cancellable_with_landing(
            "C.txt",
            dir2_str,
            |staging| {
                std::fs::write(staging.join("C.txt"), "new C").unwrap();
                std::fs::write(staging.join("B.txt"), "new B2").unwrap();
                // Simulate concurrent poll seeing the now-empty daemon inbox mid-drain!
                assert!(parse_and_correlate_incoming_files(b"[]")
                    .unwrap()
                    .is_empty());
                Ok(())
            },
            false,
            Some("rid-c"),
            Some(&id_c),
            None,
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir2.join("B (1).txt")).unwrap(),
            "new B2"
        );

        // Queued accept of B2 resolves `B (1).txt` ("new B2") — NEVER `B.txt` ("old B1")!
        let resolved_b2 =
            match acknowledge_already_received("B.txt", dir2_str, Some("rid-b2"), Some(&id_b2)) {
                Some(path) => path,
                None => accept_file_inner_cancellable_with_landing(
                    "B.txt",
                    dir2_str,
                    |_| Ok(()),
                    false,
                    Some("rid-b2"),
                    Some(&id_b2),
                    None,
                )
                .unwrap(),
            };
        assert_eq!(
            std::path::PathBuf::from(&resolved_b2),
            dir2.join("B (1).txt")
        );
        assert_eq!(
            std::fs::read_to_string(&resolved_b2).unwrap(),
            "new B2",
            "queued B2 must resolve current collateral bytes, never old B1"
        );

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[test]
    fn oracle_r3_collateral_drain_does_not_claim_arrival_discovered_mid_drain() {
        let _iso = super::staging_guard::StagingRootGuard::new("oracle_r3_collateral");
        let _g = crate::receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        crate::receipts::ReceiptStore::reset_for_tests();
        let dir = temp_test_dir("oracle_r3_collateral");
        let dir_str = dir.to_str().unwrap();
        let batch = parse_and_correlate_incoming_files(
            br#"[{"Name":"A.txt","Size":5},{"Name":"B.txt","Size":6}]"#,
        )
        .unwrap();
        let id_a = batch[0].landing_id.as_deref().unwrap();
        let id_b1 = batch[1].landing_id.as_deref().unwrap();
        let mut id_b2 = String::new();
        accept_file_inner_cancellable_with_landing(
            "A.txt",
            dir_str,
            |staging| {
                std::fs::write(staging.join("A.txt"), "new A").unwrap();
                std::fs::write(staging.join("B.txt"), "old B1").unwrap();
                // The first batch has left the daemon, but moving its bytes
                // to save_dir is still in flight when a fresh B2 arrives.
                assert!(parse_and_correlate_incoming_files(b"[]")
                    .unwrap()
                    .is_empty());
                let next =
                    parse_and_correlate_incoming_files(br#"[{"Name":"B.txt","Size":6}]"#).unwrap();
                id_b2 = next[0].landing_id.clone().unwrap();
                Ok(())
            },
            false,
            Some("rid-r3-a"),
            Some(id_a),
            None,
        )
        .unwrap();
        assert_ne!(id_b1, id_b2);
        assert_eq!(
            acknowledge_already_received("B.txt", dir_str, Some("rid-r3-b2"), Some(&id_b2)),
            None,
            "B2 has not been drained and must never acknowledge B1's bytes"
        );
        let old = acknowledge_already_received("B.txt", dir_str, Some("rid-r3-b1"), Some(id_b1))
            .expect("the pre-drain B1 identity must resolve B1's saved bytes");
        assert_eq!(std::fs::read_to_string(old).unwrap(), "old B1");
        assert!(
            crate::receipts::ReceiptStore::snapshot_active_inbox_arrivals()
                .iter()
                .any(|a| a.arrival_id == id_b2)
        );
        let fresh = accept_file_inner_cancellable_with_landing(
            "B.txt",
            dir_str,
            fake_cli_delivering(vec![("B.txt", "new B2")]),
            false,
            Some("rid-r3-b2"),
            Some(&id_b2),
            None,
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(fresh).unwrap(), "new B2");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn accept_reports_failure_when_file_never_appears() {
        let _iso = super::staging_guard::StagingRootGuard::new("never_appeared");
        let _g = crate::receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let dir = temp_test_dir("never_appeared");
        let err =
            accept_file_with_getter("ghost.txt", dir.to_str().unwrap(), |_| Ok(())).unwrap_err();
        assert!(
            err.contains("ghost.txt"),
            "error should name the missing file: {}",
            err
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn accept_creates_missing_save_dir() {
        let _iso = super::staging_guard::StagingRootGuard::new("create_save_dir");
        let _g = crate::receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let root = temp_test_dir("create_save_dir");
        let save = root.join("nested/save");
        let result = accept_file_with_getter(
            "file.txt",
            save.to_str().unwrap(),
            fake_cli_delivering(vec![("file.txt", "hi")]),
        );
        assert!(
            result.is_ok(),
            "missing save dir should be created: {:?}",
            result
        );
        assert_eq!(
            std::fs::read_to_string(save.join("file.txt")).unwrap(),
            "hi"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    // --- move_file_into_dir / reserve_unique_file ---

    #[test]
    fn move_file_into_dir_never_overwrites() {
        let dir = temp_test_dir("move_no_overwrite");
        std::fs::write(dir.join("a.txt"), "original").unwrap();
        let src = dir.join("src.txt");
        std::fs::write(&src, "incoming").unwrap();

        let dest = move_file_into_dir(&src, &dir, "a.txt").unwrap();
        assert_eq!(dest, dir.join("a (1).txt"));
        assert_eq!(
            std::fs::read_to_string(dir.join("a.txt")).unwrap(),
            "original"
        );
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "incoming");
        assert!(!src.exists(), "source must be consumed by the move");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reserve_unique_file_does_not_truncate() {
        let _g = crate::receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let dir = temp_test_dir("reserve_no_truncate");
        std::fs::write(dir.join("data.bin"), "payload").unwrap();
        let (file, path) = reserve_unique_file(&dir, "data.bin").unwrap();
        assert_eq!(path, dir.join("data (1).bin"), "must take the next suffix");
        drop(file);
        assert_eq!(
            std::fs::read_to_string(dir.join("data.bin")).unwrap(),
            "payload",
            "existing file must be untouched"
        );
        assert!(path.exists(), "reserved file must exist");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- cli_receive_files (P0: no --conflict=overwrite) ---

    /// A successful exit status, built cross-platform via the OS-specific
    /// `ExitStatusExt` (there is no portable constructor).
    fn success_status() -> std::process::ExitStatus {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            std::process::ExitStatus::from_raw(0)
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::ExitStatusExt;
            std::process::ExitStatus::from_raw(0)
        }
    }

    /// Fake CLI output: stdout is what `tailscale file get --verbose` prints.
    fn fake_cli_output(moved_line: &str) -> std::process::Output {
        std::process::Output {
            status: success_status(),
            stdout: format!("{}\n", moved_line).into_bytes(),
            stderr: Vec::new(),
        }
    }

    #[test]
    fn cli_receive_files_uses_rename_conflict_policy() {
        let _iso = super::staging_guard::StagingRootGuard::new("cli_rename_policy");
        let _g = crate::receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let dir = temp_test_dir("cli_rename_policy");
        let captured_args: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
        let result = cli_receive_files(dir.to_str().unwrap(), "test", |args| {
            *captured_args.lock().unwrap() = args.iter().map(|a| a.to_string()).collect();
            Ok(fake_cli_output("moved 0/0 files"))
        })
        .unwrap();
        assert_eq!(result, b"[]");

        let args = captured_args.into_inner().unwrap();
        assert!(
            !args.contains(&"--conflict=overwrite".to_string()),
            "poll must never overwrite: args = {:?}",
            args
        );
        assert!(
            args.contains(&"--conflict=rename".to_string()),
            "rename policy must be explicit: args = {:?}",
            args
        );
        // TD-05: the drain targets a private staging dir (identity is exact —
        // never the mtime heuristic over save_dir), under the temp dir.
        let last = args.last().expect("drain target must be the last arg");
        assert!(
            last.starts_with(staging_root().to_string_lossy().trim_end_matches('/'))
                && last.contains("taildrop-accept-"),
            "drain must target a private staging dir, got: {}",
            last
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cli_receive_files_propagates_save_dir_error() {
        let _iso = super::staging_guard::StagingRootGuard::new("cli_save_dir_error");
        let _g = crate::receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        // Make save_dir creation impossible: a regular file exists where the
        // directory should be created under it.
        let root = temp_test_dir("cli_save_dir_error");
        let blocker = root.join("blocker");
        std::fs::write(&blocker, "not a dir").unwrap();
        let bad_dir = blocker.join("sub");

        let result = cli_receive_files(bad_dir.to_str().unwrap(), "test", |_| {
            Ok(fake_cli_output("moved 0/0 files"))
        });
        assert!(
            result.is_err(),
            "unusable save dir must surface an error, not an empty list"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cli_receive_files_reports_received_files() {
        let _iso = super::staging_guard::StagingRootGuard::new("cli_reports_files");
        let _g = crate::receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        crate::receipts::ReceiptStore::reset_for_tests();
        let dir = temp_test_dir("cli_reports_files");
        let result = cli_receive_files(dir.to_str().unwrap(), "test", |args| {
            // The CLI drains into the staging dir (last arg); write the file
            // it "received" there — exact identity, not save_dir mtime.
            let staging = std::path::Path::new(args.last().unwrap());
            std::fs::write(staging.join("got.txt"), "x").unwrap();
            Ok(fake_cli_output("moved 1/1 files"))
        })
        .unwrap();
        // The landed list reports the file, which now verifiably sits in the
        // save dir under its original name.
        let text = String::from_utf8(result).unwrap();
        assert!(
            text.contains("got.txt"),
            "should list received file: {}",
            text
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("got.txt")).unwrap(),
            "x",
            "file must have landed in the save dir"
        );
        // TD-05: a durable receipt with the actual landing path exists.
        let receipts: Vec<_> = crate::receipts::ReceiptStore::snapshot_for_tests()
            .into_iter()
            .filter(|r| r.saved_path.starts_with(dir.to_str().unwrap()))
            .collect();
        assert_eq!(receipts.len(), 1, "one receipt per landed file");
        assert_eq!(receipts[0].filename, "got.txt");
        assert_eq!(receipts[0].status, "saved");
        assert!(receipts[0].saved_path.ends_with("got.txt"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TD-05 (repo-audititor acceptance): an unrelated NEWER file in the save
    /// dir must never be reported or receipted as a received file. The old
    /// mtime heuristic picked the N newest — this is its regression test.
    #[test]
    fn cli_receive_files_ignores_unrelated_newer_files() {
        let _iso = super::staging_guard::StagingRootGuard::new("cli_newer_unrelated");
        let _g = crate::receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        crate::receipts::ReceiptStore::reset_for_tests();
        let dir = temp_test_dir("cli_newer_unrelated");
        // A pre-existing unrelated file, modified NOW (newer than anything
        // the CLI delivers in this test).
        std::fs::write(dir.join("browser-download.txt"), "unrelated").unwrap();
        let result = cli_receive_files(dir.to_str().unwrap(), "test", |args| {
            let staging = std::path::Path::new(args.last().unwrap());
            std::fs::write(staging.join("actual-receive.txt"), "received").unwrap();
            Ok(fake_cli_output("moved 1/1 files"))
        })
        .unwrap();
        let text = String::from_utf8(result).unwrap();
        assert!(
            !text.contains("browser-download.txt"),
            "unrelated file must not be reported as received: {}",
            text
        );
        assert!(text.contains("actual-receive.txt"));
        let receipts: Vec<_> = crate::receipts::ReceiptStore::snapshot_for_tests()
            .into_iter()
            .filter(|r| r.saved_path.starts_with(dir.to_str().unwrap()))
            .collect();
        assert_eq!(receipts.len(), 1);
        assert_eq!(receipts[0].filename, "actual-receive.txt");
        assert_eq!(
            std::fs::read_to_string(dir.join("browser-download.txt")).unwrap(),
            "unrelated",
            "unrelated file untouched"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TD-05: a collision-renamed landing gets a receipt pointing at the
    /// ACTUAL destination ("got (1).txt"), never the requested name.
    #[test]
    fn cli_receive_files_receipts_collision_resolved_path() {
        let _iso = super::staging_guard::StagingRootGuard::new("cli_collision_receipt");
        let _g = crate::receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        crate::receipts::ReceiptStore::reset_for_tests();
        let dir = temp_test_dir("cli_collision_receipt");
        std::fs::write(dir.join("got.txt"), "original").unwrap();
        cli_receive_files(dir.to_str().unwrap(), "test", |args| {
            let staging = std::path::Path::new(args.last().unwrap());
            std::fs::write(staging.join("got.txt"), "new").unwrap();
            Ok(fake_cli_output("moved 1/1 files"))
        })
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("got.txt")).unwrap(),
            "original",
            "existing file must never be overwritten"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("got (1).txt")).unwrap(),
            "new",
            "new content lands collision-resolved"
        );
        let receipts: Vec<_> = crate::receipts::ReceiptStore::snapshot_for_tests()
            .into_iter()
            .filter(|r| r.saved_path.starts_with(dir.to_str().unwrap()))
            .collect();
        assert_eq!(receipts.len(), 1);
        assert!(
            receipts[0].saved_path.ends_with("got (1).txt"),
            "receipt must point at the actual landing path: {}",
            receipts[0].saved_path
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TD-05 (repo-audititor acceptance): a partially-failed batch preserves
    /// successfully landed receipts while surfacing the failure; staged
    /// leftovers are NOT marked saved (unverified).
    #[test]
    fn cli_receive_files_partial_failure_preserves_landed_receipts() {
        let _iso = super::staging_guard::StagingRootGuard::new("cli_partial_failure");
        let _g = crate::receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        crate::receipts::ReceiptStore::reset_for_tests();
        let dir = temp_test_dir("cli_partial_failure");
        let staging_seen = std::sync::Mutex::new(None::<std::path::PathBuf>);
        let result = cli_receive_files(dir.to_str().unwrap(), "test", |args| {
            // First file completes into staging; then the CLI dies non-zero
            // before the second finishes.
            let staging = std::path::Path::new(args.last().unwrap());
            *staging_seen.lock().unwrap() = Some(staging.to_path_buf());
            std::fs::write(staging.join("done.txt"), "complete").unwrap();
            std::fs::write(staging.join("partial.bin"), "half").unwrap();
            Ok(std::process::Output {
                status: failure_status(),
                stdout: b"moved 1/2 files\n".to_vec(),
                stderr: b"second file failed\n".to_vec(),
            })
        });
        assert!(result.is_err(), "batch failure must surface");
        // Nothing verifiably completed (both files are unverified in staging
        // after a non-zero exit) — no saved receipts, but bytes preserved.
        let receipts: Vec<_> = crate::receipts::ReceiptStore::snapshot_for_tests()
            .into_iter()
            .filter(|r| r.saved_path.starts_with(dir.to_str().unwrap()))
            .collect();
        assert!(
            receipts.is_empty(),
            "unverified staged files must not be receipted as saved: {:?}",
            receipts
        );
        assert!(
            !dir.join("done.txt").exists(),
            "unverified files must not land in the save dir"
        );
        // Both staged files survive in THIS call's staging dir (identified
        // from the closure, not by scanning the shared temp dir — leftovers
        // from other runs' crashed tests live there too).
        let staging = staging_seen
            .into_inner()
            .unwrap()
            .expect("closure must have run");
        let names: Vec<String> = std::fs::read_dir(&staging)
            .map(|rd| {
                rd.filter_map(|f| f.ok())
                    .map(|f| f.file_name().to_string_lossy().to_string())
                    .collect()
            })
            .unwrap_or_default();
        assert!(
            names.contains(&"done.txt".to_string()),
            "names: {:?}",
            names
        );
        assert!(
            names.contains(&"partial.bin".to_string()),
            "names: {:?}",
            names
        );
        let _ = std::fs::remove_dir_all(&staging);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- TD-01: staged files must survive CLI/move failures ---
    //
    // Each staging test now uses a `StagingRootGuard` (RA-01) that creates an
    // isolated per-test staging directory, so concurrent tests no longer
    // interfere.  The lock is retained as a safety net for any future tests
    // that might still scan shared state.
    static STAGING_TESTS_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn accept_preserves_staged_files_when_cli_fails_partway() {
        let _iso = super::staging_guard::StagingRootGuard::new("td01_cli_fail");
        let _g = crate::receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let _guard = STAGING_TESTS_LOCK.lock().unwrap();
        let dir = temp_test_dir("td01_cli_fail");
        // The CLI drains a file out of the daemon inbox into staging, then
        // exits non-zero (e.g. a second file in the batch failed).
        let staging_seen = std::sync::Mutex::new(None::<std::path::PathBuf>);
        let err = accept_file_with_getter("photo.jpg", dir.to_str().unwrap(), |staging| {
            *staging_seen.lock().unwrap() = Some(staging.to_path_buf());
            std::fs::write(staging.join("photo.jpg"), "precious bytes").unwrap();
            Err("exit status 1: partial batch failure".to_string())
        })
        .unwrap_err();

        assert!(
            err.contains("preserved for recovery"),
            "error must point at the recovery location: {}",
            err
        );
        // The staged file must still exist — assert against the captured
        // staging path, not by scanning the shared temp dir (RA-01).
        let staging = staging_seen
            .into_inner()
            .unwrap()
            .expect("closure must have captured staging path");
        let staged_file = staging.join("photo.jpg");
        assert!(
            staged_file.exists(),
            "the drained file must survive in staging at '{}'",
            staged_file.display()
        );
        assert_eq!(
            std::fs::read(&staged_file).unwrap(),
            b"precious bytes",
            "staged content must be intact"
        );
        // Nothing may have leaked into the save dir under the requested name.
        assert!(!dir.join("photo.jpg").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn accept_removes_staging_when_cli_fails_cleanly() {
        let _iso = super::staging_guard::StagingRootGuard::new("td01_cli_fail_clean");
        let _g = crate::receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        // The CLI fails without draining anything — no recovery value, so the
        // staging directory must not survive the call. Assert on the exact
        // staging path (captured from the closure) rather than scanning the
        // shared temp dir, which races with other tests' in-flight staging.
        let dir = temp_test_dir("td01_cli_fail_clean");
        let staging_path = std::cell::RefCell::new(None::<std::path::PathBuf>);
        accept_file_with_getter("photo.jpg", dir.to_str().unwrap(), |staging| {
            staging_path.borrow_mut().replace(staging.to_path_buf());
            Err("tailscale not found".to_string())
        })
        .unwrap_err();

        let staging = staging_path.into_inner().expect("closure must have run");
        assert!(
            !staging.exists(),
            "empty staging dir '{}' must be cleaned up",
            staging.display()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// RA-01 regression verification: confirm that test fixtures left in an
    /// isolated staging root are invisible to `scan_staging_dirs()` (which
    /// scans the production temp dir) and that a fresh test run succeeds
    /// despite earlier residue on disk.
    #[test]
    fn ra01_isolated_fixtures_invisible_to_recovery_scan() {
        // --- (a) Simulate an interrupted test leaving fixtures behind ---
        let isolated_root = std::env::temp_dir().join(format!(
            "taildrop_test_staging_ra01_verify_{:016x}",
            timestamp_tag()
        ));
        std::fs::create_dir_all(&isolated_root).unwrap();
        let stale_staging = isolated_root.join("taildrop-accept-stale123");
        std::fs::create_dir_all(&stale_staging).unwrap();
        std::fs::write(stale_staging.join("done.txt"), "complete").unwrap();
        std::fs::write(stale_staging.join("partial.bin"), "half").unwrap();

        // With no override active, `scan_staging_dirs()` scans
        // `std::env::temp_dir()`.  The isolated root is NOT under it,
        // so the stale fixtures must be invisible.
        let dirs = crate::receipts::scan_staging_dirs();
        assert!(
            !dirs
                .iter()
                .any(|d| d.path.starts_with(isolated_root.to_string_lossy().as_ref())),
            "stale fixtures in isolated root must NOT appear in recovery scan: {:?}",
            dirs
        );

        // --- (b) A fresh staging-root guard succeeds despite the residue ---
        {
            let _iso = super::staging_guard::StagingRootGuard::new("ra01_after_residue");
            // The successful accept RECORDS a receipt into the shared store:
            // hold TEST_STORE_LOCK like every other receipt-recording test,
            // or this write races the receipt-count assertions elsewhere
            // (acknowledge_returns_recorded_path_without_draining
            // intermittently saw 2 receipts for photo.jpg).
            let _g = crate::receipts::TEST_STORE_LOCK
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let dir = temp_test_dir("ra01_after_residue");
            let result = accept_file_with_getter(
                "photo.jpg",
                dir.to_str().unwrap(),
                fake_cli_delivering(vec![("photo.jpg", "fresh bytes")]),
            );
            assert!(
                result.is_ok(),
                "fresh test must succeed despite stale residue on disk: {:?}",
                result
            );
            assert_eq!(
                std::fs::read_to_string(dir.join("photo.jpg")).unwrap(),
                "fresh bytes"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }

        // Clean up the synthetic residue.
        let _ = std::fs::remove_dir_all(&isolated_root);
    }

    // --- TD-02: Content-Length enforcement ---

    #[test]
    fn parse_content_length_reads_header_case_insensitively() {
        let headers =
            "HTTP/1.0 200 OK\r\nContent-Type: application/octet-stream\r\nCONTENT-LENGTH: 42\r\n";
        assert_eq!(parse_content_length(headers).unwrap(), 42);
    }

    #[test]
    fn parse_content_length_missing_is_error() {
        let headers = "HTTP/1.0 200 OK\r\nContent-Type: application/octet-stream\r\n";
        assert!(parse_content_length(headers).is_err());
    }

    #[test]
    fn parse_content_length_rejects_garbage() {
        let headers = "HTTP/1.0 200 OK\r\nContent-Length: abc\r\n";
        assert!(parse_content_length(headers).is_err());
    }

    /// Exercise the async download framing (the code the Linux socket path
    /// streams through) against a synthetic short-body HTTP/1.0 response:
    /// advertise 16 bytes, deliver 8, close cleanly.
    #[cfg(unix)]
    #[tokio::test]
    async fn download_framing_async_rejects_short_body() {
        use tokio::io::AsyncWriteExt;
        let response = b"HTTP/1.0 200 OK\r\nContent-Length: 16\r\n\r\n01234567".to_vec();
        let (mut server, client) = tokio::io::duplex(64);
        server.write_all(&response).await.unwrap();
        drop(server); // clean EOF after a short body

        let mut client = client;
        let mut writer = Vec::new();
        let err = read_http_download_async(&mut client, &mut writer)
            .await
            .expect_err("short body must be rejected");
        assert!(
            err.contains("Truncated download"),
            "unexpected error: {}",
            err
        );
        assert_eq!(writer.len(), 8, "only the delivered bytes reach the file");
    }

    /// The async framing accepts an exact-length body.
    #[cfg(unix)]
    #[tokio::test]
    async fn download_framing_async_accepts_exact_length() {
        use tokio::io::AsyncWriteExt;
        let mut response = b"HTTP/1.0 200 OK\r\nContent-Length: 16\r\n\r\n".to_vec();
        response.extend_from_slice(b"0123456789abcdef");
        let (mut server, client) = tokio::io::duplex(64);
        server.write_all(&response).await.unwrap();
        drop(server);

        let mut client = client;
        let mut writer = Vec::new();
        read_http_download_async(&mut client, &mut writer)
            .await
            .expect("exact length must pass");
        assert_eq!(writer, b"0123456789abcdef".to_vec());
    }

    /// Exercise the shared sync framing (the macOS socket path) against the
    /// same synthetic responses.
    #[cfg(unix)]
    #[test]
    fn download_framing_sync_rejects_short_body() {
        let response = b"HTTP/1.0 200 OK\r\nContent-Length: 16\r\n\r\n01234567";
        let mut cursor = std::io::Cursor::new(response.to_vec());
        let mut tmp = tempfile_for_tests("td02_short");
        let err = read_http_download_sync(&mut cursor, &mut tmp.file)
            .expect_err("short body must be rejected");
        assert!(
            err.contains("Truncated download"),
            "unexpected error: {}",
            err
        );
        assert_eq!(tmp.file.metadata().unwrap().len(), 8);
        tmp.cleanup();
    }

    /// A complete body passes validation; over-long bodies are rejected too.
    #[cfg(unix)]
    #[test]
    fn download_framing_sync_accepts_exact_length() {
        let body = b"0123456789abcdef";
        let mut response = b"HTTP/1.0 200 OK\r\nContent-Length: 16\r\n\r\n".to_vec();
        response.extend_from_slice(body);
        let mut cursor = std::io::Cursor::new(response);
        let mut tmp = tempfile_for_tests("td02_exact");
        read_http_download_sync(&mut cursor, &mut tmp.file).expect("exact length must pass");
        assert_eq!(tmp.file.metadata().unwrap().len(), 16);
        tmp.cleanup();
    }

    #[cfg(unix)]
    #[test]
    fn download_framing_sync_rejects_overlong_body() {
        let body = b"0123456789abcdefEXTRA";
        let mut response = b"HTTP/1.0 200 OK\r\nContent-Length: 16\r\n\r\n".to_vec();
        response.extend_from_slice(body);
        let mut cursor = std::io::Cursor::new(response);
        let mut tmp = tempfile_for_tests("td02_overlong");
        let err = read_http_download_sync(&mut cursor, &mut tmp.file)
            .expect_err("over-long body must be rejected");
        assert!(
            err.contains("Truncated download"),
            "unexpected error: {}",
            err
        );
        tmp.cleanup();
    }

    #[cfg(unix)]
    #[test]
    fn download_framing_sync_rejects_missing_content_length() {
        let mut response =
            b"HTTP/1.0 200 OK\r\nContent-Type: application/octet-stream\r\n\r\nbody".to_vec();
        let mut cursor = std::io::Cursor::new(std::mem::take(&mut response));
        let mut tmp = tempfile_for_tests("td02_missing_cl");
        let err = read_http_download_sync(&mut cursor, &mut tmp.file)
            .expect_err("missing Content-Length must be rejected");
        assert!(
            err.contains("missing Content-Length"),
            "unexpected error: {}",
            err
        );
        tmp.cleanup();
    }

    #[cfg(unix)]
    #[test]
    fn download_framing_sync_surfaces_http_error_status() {
        let response = b"HTTP/1.0 500 Internal Server Error\r\n\r\nboom";
        let mut cursor = std::io::Cursor::new(response.to_vec());
        let mut tmp = tempfile_for_tests("td02_http_500");
        let err = read_http_download_sync(&mut cursor, &mut tmp.file)
            .expect_err("HTTP 500 must be rejected");
        assert!(
            err.contains("500") && err.contains("boom"),
            "error should carry status and body: {}",
            err
        );
        tmp.cleanup();
    }

    /// Minimal temp-file helper for the framing tests.
    // Used only by the #[cfg(unix)] framing tests.
    #[cfg_attr(not(unix), allow(dead_code))]
    struct TempFileForTest {
        path: std::path::PathBuf,
        file: std::fs::File,
    }

    impl TempFileForTest {
        #[cfg_attr(not(unix), allow(dead_code))] // Unix-only framing tests
        fn cleanup(self) {
            drop(self.file);
            let _ = std::fs::remove_file(&self.path);
        }
    }

    #[cfg_attr(not(unix), allow(dead_code))] // Unix-only framing tests
    fn tempfile_for_tests(label: &str) -> TempFileForTest {
        let path =
            std::env::temp_dir().join(format!("taildrop_test_{}_{}", label, timestamp_tag()));
        let file = std::fs::File::create(&path).unwrap();
        TempFileForTest { path, file }
    }

    // --- TD05-A: idempotent acknowledgement and windowed suppression ---

    #[test]
    fn acknowledgement_correlates_collision_resolved_landing() {
        let _iso = super::staging_guard::StagingRootGuard::new("oracle-ack-collision");
        let _g = crate::receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        crate::receipts::ReceiptStore::reset_for_tests();
        let dir = temp_test_dir("oracle-ack-collision");
        let original = dir.join("report.pdf");
        let latest = dir.join("report (1).pdf");
        std::fs::write(&original, b"old receive").unwrap();
        std::fs::write(&latest, b"new receive").unwrap();
        let old_receipt = crate::receipts::ReceiptStore::record_saved(
            "report.pdf",
            &original.to_string_lossy(),
            11,
            None,
        );
        let new_receipt = crate::receipts::ReceiptStore::record_saved_with_landing(
            "report.pdf",
            &latest.to_string_lossy(),
            11,
            None,
            None,
            Some("land-latest".into()),
        );
        let acknowledged = acknowledge_already_received(
            "report.pdf",
            dir.to_str().unwrap(),
            Some("new-attempt"),
            Some("land-latest"),
        );
        let acknowledged_again = acknowledge_already_received(
            "report.pdf",
            dir.to_str().unwrap(),
            Some("new-attempt"),
            Some("land-latest"),
        );
        let receipts = crate::receipts::ReceiptStore::snapshot_for_tests();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(acknowledged, Some(latest.to_string_lossy().into_owned()));
        assert_eq!(acknowledged_again, acknowledged);
        assert_eq!(
            receipts
                .iter()
                .find(|r| r.id == old_receipt.id)
                .unwrap()
                .receive_id,
            None
        );
        assert_eq!(
            receipts
                .iter()
                .find(|r| r.id == new_receipt.id)
                .unwrap()
                .receive_id
                .as_deref(),
            Some("new-attempt")
        );
    }

    /// Acknowledging an already-recorded landing must not invoke the CLI at
    /// all (no inbox re-drain) — the fast path returns the recorded path.
    #[test]
    fn acknowledge_returns_recorded_path_without_draining() {
        let _iso = super::staging_guard::StagingRootGuard::new("td05a_ack_no_drain");
        let _g = crate::receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        crate::receipts::ReceiptStore::reset_for_tests();
        let dir = temp_test_dir("td05a_ack_no_drain");
        std::fs::write(dir.join("photo.jpg"), "recorded").unwrap();
        crate::receipts::ReceiptStore::record_saved_with_landing(
            "photo.jpg",
            &dir.join("photo.jpg").to_string_lossy(),
            8,
            None,
            None,
            Some("land-photo".into()),
        );

        // The fast path alone finds it when the matching landing_id is given:
        let acked = acknowledge_already_received(
            "photo.jpg",
            dir.to_str().unwrap(),
            None,
            Some("land-photo"),
        )
        .expect("recorded landing must be acknowledged");
        assert_eq!(acked, dir.join("photo.jpg").to_string_lossy());

        // And via the production sequence (what the macOS/Windows callers
        // run): fast path first, accept_file_inner only on a miss. run_get
        // must NOT be invoked.
        let drained = std::sync::atomic::AtomicBool::new(false);
        let result = match acknowledge_already_received(
            "photo.jpg",
            dir.to_str().unwrap(),
            None,
            Some("land-photo"),
        ) {
            Some(recorded) => recorded,
            None => accept_file_inner(
                "photo.jpg",
                dir.to_str().unwrap(),
                |staging| {
                    drained.store(true, std::sync::atomic::Ordering::SeqCst);
                    let _ = staging;
                    Ok(())
                },
                false,
            )
            .expect("accept must succeed"),
        };
        assert_eq!(result, dir.join("photo.jpg").to_string_lossy());
        assert!(
            !drained.load(std::sync::atomic::Ordering::SeqCst),
            "acknowledging a recorded landing must not drain the inbox"
        );
        // Still exactly one receipt for this file.
        let receipts: Vec<_> = crate::receipts::ReceiptStore::snapshot_for_tests()
            .into_iter()
            .filter(|r| r.filename == "photo.jpg")
            .collect();
        assert_eq!(receipts.len(), 1, "no duplicate receipt on ack");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TD05-A boundary 1 (repo-auditor): a NEW transfer inside any window
    /// records its own receipt. Receive → delete → receive-again (same name,
    /// seconds apart) = two receipts, because they are two transfers.
    #[test]
    fn new_transfer_inside_window_records_new_receipt() {
        let _iso = super::staging_guard::StagingRootGuard::new("td05a_inside_window");
        let _g = crate::receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        crate::receipts::ReceiptStore::reset_for_tests();
        let dir = temp_test_dir("td05a_inside_window");
        let path = dir.join("report.pdf").to_string_lossy().to_string();

        // First transfer: drains and lands.
        accept_file_with_getter("report.pdf", dir.to_str().unwrap(), |staging| {
            std::fs::write(staging.join("report.pdf"), "first").unwrap();
            Ok(())
        })
        .unwrap();

        // User deletes the file, then a second transfer arrives with the
        // same name — immediately (inside any conceivable window).
        std::fs::remove_file(&path).unwrap();
        accept_file_with_getter("report.pdf", dir.to_str().unwrap(), |staging| {
            std::fs::write(staging.join("report.pdf"), "second").unwrap();
            Ok(())
        })
        .unwrap();

        let receipts: Vec<_> = crate::receipts::ReceiptStore::snapshot_for_tests()
            .into_iter()
            .filter(|r| r.filename == "report.pdf")
            .collect();
        assert_eq!(
            receipts.len(),
            2,
            "receive-delete-receive inside the window must yield TWO receipts: {:?}",
            receipts
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "second");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TD05-A boundary 2 (repo-auditor): a DELAYED acknowledgement still
    /// resolves without draining, no matter how old the receipt is.
    #[test]
    fn delayed_acknowledgement_outside_any_window_still_skips_drain() {
        let _iso = super::staging_guard::StagingRootGuard::new("td05a_delayed_ack");
        let _g = crate::receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        crate::receipts::ReceiptStore::reset_for_tests();
        let dir = temp_test_dir("td05a_delayed_ack");
        let path = dir.join("notes.txt");
        std::fs::write(&path, "old landing").unwrap();
        // Record the landing with a timestamp far in the past and an explicit landing_id.
        crate::receipts::ReceiptStore::record_saved_at_with_landing(
            "notes.txt",
            &path.to_string_lossy(),
            now_ms_testhelper().saturating_sub(3_600_000),
            Some("land-delayed".into()),
        );

        let drained = std::sync::atomic::AtomicBool::new(false);
        let result = match acknowledge_already_received(
            "notes.txt",
            dir.to_str().unwrap(),
            None,
            Some("land-delayed"),
        ) {
            Some(recorded) => recorded,
            None => accept_file_inner(
                "notes.txt",
                dir.to_str().unwrap(),
                |staging| {
                    let _ = staging;
                    drained.store(true, std::sync::atomic::Ordering::SeqCst);
                    Ok(())
                },
                false,
            )
            .unwrap(),
        };
        assert_eq!(result, path.to_string_lossy().to_string());
        assert!(
            !drained.load(std::sync::atomic::Ordering::SeqCst),
            "a delayed ack must still resolve from the recorded receipt, not re-drain"
        );
        // And no duplicate receipt was created by the fallback.
        let receipts: Vec<_> = crate::receipts::ReceiptStore::snapshot_for_tests()
            .into_iter()
            .filter(|r| r.filename == "notes.txt" && r.status == "saved")
            .collect();
        assert_eq!(receipts.len(), 1, "delayed ack must not duplicate receipts");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Test helper: current wall-clock ms (kept next to the tests that need
    /// to synthesize old timestamps).
    fn now_ms_testhelper() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64
    }

    // --- TD-04: receive failures must surface, not look like "no files" ---

    #[test]
    fn cli_receive_files_propagates_nonzero_exit() {
        let _iso = super::staging_guard::StagingRootGuard::new("td04_nonzero_exit");
        let _g = crate::receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let dir = temp_test_dir("td04_nonzero_exit");
        let result = cli_receive_files(dir.to_str().unwrap(), "test", |_| {
            Ok(std::process::Output {
                status: failure_status(),
                stdout: b"moved 1/2 files\n".to_vec(),
                stderr: b"failed to receive second file\n".to_vec(),
            })
        });
        assert!(
            result.is_err(),
            "non-zero CLI exit must surface an error, not an empty list"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cli_receive_files_propagates_unreadable_save_dir() {
        let _iso = super::staging_guard::StagingRootGuard::new("td04_unreadable");
        let _g = crate::receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let dir = temp_test_dir("td04_unreadable");
        let blocker = dir.join("blocker");
        std::fs::write(&blocker, "not a dir").unwrap();
        let bad_dir = blocker.join("sub");
        // Create bad_dir as a real dir (so creation succeeds), then remove
        // read permission? Portable approach: make the *listing* fail by
        // replacing it with a file after creation is checked.
        // Simpler portable trigger: point save_dir at a path whose parent
        // is a file — creation fails, which is already covered above. For
        // the read_dir-failure branch, use a file where a dir is expected.
        let result = cli_receive_files(bad_dir.to_str().unwrap(), "test", |_| {
            Ok(fake_cli_output("moved 0/0 files"))
        });
        // bad_dir can't even be created → creation error path (still Err).
        assert!(result.is_err(), "unusable save dir must surface an error");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A failed exit status, built cross-platform.
    fn failure_status() -> std::process::ExitStatus {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            std::process::ExitStatus::from_raw(256)
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::ExitStatusExt;
            std::process::ExitStatus::from_raw(1)
        }
    }

    // ============================================================
    // A1 (TAILDROP-FIXES-20261104): fail-safe staging cleanup
    // ============================================================
    //
    // Automatic cleanup of receive/recovery staging must NEVER treat an
    // unreadable or incomplete enumeration as emptiness, must use an
    // intrinsically non-recursive removal primitive (so a file appearing in
    // the check/delete race survives), and must preserve non-regular
    // entries / unknown contents instead of destroying them. The first three
    // tests are the discriminating regressions: at baseline the remove_dir_all
    // cleanup gates recursively deleted nested entries that the CLI/accept
    // path had never moved.

    /// A1 regression (auto-receive success path): after a clean drain, staging
    /// may still hold a non-regular entry (a subdirectory) — the recursive
    /// cleanup must not destroy it or anything inside it, while regular
    /// files still land in the save dir.
    #[test]
    fn a1_cli_receive_preserves_nested_entries_on_success() {
        let _iso = super::staging_guard::StagingRootGuard::new("a1_cli_nested");
        let _g = crate::receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        crate::receipts::ReceiptStore::reset_for_tests();
        let dir = temp_test_dir("a1_cli_nested");
        let staging_seen = std::sync::Mutex::new(None::<std::path::PathBuf>);
        let result = cli_receive_files(dir.to_str().unwrap(), "test", |args| {
            let staging = std::path::Path::new(args.last().unwrap());
            *staging_seen.lock().unwrap() = Some(staging.to_path_buf());
            // The CLI delivers a regular file AND leaves a nested entry
            // behind (conflict-rename artifacts / unusual inbox content).
            std::fs::create_dir_all(staging.join("sub")).unwrap();
            std::fs::write(staging.join("sub/nested.bin"), b"nested bytes").unwrap();
            std::fs::write(staging.join("top.txt"), b"top").unwrap();
            Ok(fake_cli_output("moved 1/2 files"))
        });
        assert!(
            result.is_ok(),
            "clean drain must succeed: {:?}",
            result.err()
        );
        let text = String::from_utf8(result.unwrap()).unwrap();
        assert!(
            text.contains("top.txt"),
            "regular file must be reported as landed: {}",
            text
        );
        // The regular file landed; the nested bytes must NEVER be deleted.
        assert_eq!(std::fs::read_to_string(dir.join("top.txt")).unwrap(), "top");
        let staging = staging_seen
            .into_inner()
            .unwrap()
            .expect("closure must have captured staging");
        assert!(
            staging.join("sub/nested.bin").exists(),
            "nested bytes inside the preserved staging dir must survive cleanup: '{}'",
            staging.join("sub/nested.bin").display()
        );
        assert_eq!(
            std::fs::read(staging.join("sub/nested.bin")).unwrap(),
            b"nested bytes",
            "nested content must be intact"
        );
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&staging);
    }

    /// A1 regression (manual accept success path): same property through
    /// `accept_file_with_getter` — a success that leaves a nested entry in
    /// staging must preserve it.
    #[test]
    fn a1_accept_preserves_nested_entries_on_success() {
        let _iso = super::staging_guard::StagingRootGuard::new("a1_accept_nested");
        let _g = crate::receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        crate::receipts::ReceiptStore::reset_for_tests();
        let dir = temp_test_dir("a1_accept_nested");
        let staging_seen = std::sync::Mutex::new(None::<std::path::PathBuf>);
        let result = accept_file_with_getter("report.pdf", dir.to_str().unwrap(), |staging| {
            *staging_seen.lock().unwrap() = Some(staging.to_path_buf());
            std::fs::create_dir_all(staging.join("sub")).unwrap();
            std::fs::write(staging.join("sub/nested.bin"), b"nested bytes").unwrap();
            std::fs::write(staging.join("report.pdf"), b"report").unwrap();
            Ok(())
        });
        let landed = result.expect("accept should succeed");
        assert_eq!(std::path::PathBuf::from(&landed), dir.join("report.pdf"));
        let staging = staging_seen
            .into_inner()
            .unwrap()
            .expect("closure must have captured staging");
        assert!(
            staging.join("sub/nested.bin").exists(),
            "nested bytes must survive the success-path cleanup: '{}'",
            staging.join("sub/nested.bin").display()
        );
        assert_eq!(
            std::fs::read(staging.join("sub/nested.bin")).unwrap(),
            b"nested bytes"
        );
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&staging);
    }

    /// A1 regression (accept failure path): a failed CLI run whose only
    /// staging content is a nested entry must NOT be treated as empty and
    /// recursively deleted — the bytes inside may be the only copy.
    #[test]
    fn a1_accept_preserves_nested_entries_when_cli_fails() {
        let _iso = super::staging_guard::StagingRootGuard::new("a1_accept_nested_fail");
        let _g = crate::receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let dir = temp_test_dir("a1_accept_nested_fail");
        let staging_seen = std::sync::Mutex::new(None::<std::path::PathBuf>);
        accept_file_with_getter("photo.jpg", dir.to_str().unwrap(), |staging| {
            *staging_seen.lock().unwrap() = Some(staging.to_path_buf());
            std::fs::create_dir_all(staging.join("sub")).unwrap();
            std::fs::write(staging.join("sub/nested.bin"), b"only copy").unwrap();
            Err("exit status 1: partial batch failure".to_string())
        })
        .expect_err("CLI failure must surface");
        let staging = staging_seen
            .into_inner()
            .unwrap()
            .expect("closure must have captured staging");
        assert!(
            staging.join("sub/nested.bin").exists(),
            "nested-only leftovers are not 'empty' — they must survive: '{}'",
            staging.join("sub/nested.bin").display()
        );
        assert_eq!(
            std::fs::read(staging.join("sub/nested.bin")).unwrap(),
            b"only copy",
            "the only copy of the bytes must be intact"
        );
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&staging);
    }

    /// A1 regression: a post-drain LISTING failure must not establish
    /// emptiness, must not attempt deletion, and the returned error must
    /// point at the preserved recovery location (actionable recovery info
    /// alongside the preserved bytes). Unix-only: makes read_dir fail via
    /// file permissions.
    #[cfg(unix)]
    #[test]
    fn a1_cli_receive_error_names_preservation_when_listing_fails() {
        use std::os::unix::fs::PermissionsExt;
        let _iso = super::staging_guard::StagingRootGuard::new("a1_listing_fail");
        let _g = crate::receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let dir = temp_test_dir("a1_listing_fail");
        let staging_seen = std::sync::Mutex::new(None::<std::path::PathBuf>);
        let result = cli_receive_files(dir.to_str().unwrap(), "test", |args| {
            let staging = std::path::Path::new(args.last().unwrap());
            *staging_seen.lock().unwrap() = Some(staging.to_path_buf());
            // The CLI drained a file into staging successfully...
            std::fs::write(staging.join("precious.bin"), b"precious bytes").unwrap();
            // ...then the directory becomes unreadable before the move phase
            // enumerates it (transient FS error / permission revocation).
            std::fs::set_permissions(staging, std::fs::Permissions::from_mode(0o000)).unwrap();
            Ok(fake_cli_output("moved 1/1 files"))
        });
        let err = result.expect_err("unreadable staging must surface as an error");
        let staging = staging_seen
            .into_inner()
            .unwrap()
            .expect("closure must have captured staging");
        // Restore permissions so the bytes can be verified and cleaned up.
        let _ = std::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o755));
        assert!(
            err.contains("preserved for recovery in"),
            "the error must name the recovery location, got: {}",
            err
        );
        assert!(
            staging.join("precious.bin").exists(),
            "staged bytes must survive the enumeration failure: '{}'",
            staging.join("precious.bin").display()
        );
        assert_eq!(
            std::fs::read(staging.join("precious.bin")).unwrap(),
            b"precious bytes",
            "staged content must be intact"
        );
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&staging);
    }

    /// A1 (failed moves): a file whose move into the save dir fails stays in
    /// staging, preserved, and the error names the recovery location. The
    /// save dir is made incapable of accepting files by pointing it at a
    /// regular file — portable on every target.
    #[test]
    fn a1_cli_receive_preserves_staged_file_when_move_fails() {
        let _iso = super::staging_guard::StagingRootGuard::new("a1_move_fail");
        let _g = crate::receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let root = temp_test_dir("a1_move_fail");
        let save_file = root.join("save");
        std::fs::write(&save_file, b"i am a file, not a directory").unwrap();
        let staging_seen = std::sync::Mutex::new(None::<std::path::PathBuf>);
        let result = cli_receive_files(save_file.to_str().unwrap(), "test", |args| {
            let staging = std::path::Path::new(args.last().unwrap());
            *staging_seen.lock().unwrap() = Some(staging.to_path_buf());
            std::fs::write(staging.join("precious.bin"), b"bytes").unwrap();
            Ok(fake_cli_output("moved 1/1 files"))
        });
        let err = result.expect_err("failed move must surface");
        assert!(
            err.contains("preserved for recovery in"),
            "failed moves must expose the recovery location: {}",
            err
        );
        let staging = staging_seen
            .into_inner()
            .unwrap()
            .expect("closure must have captured staging");
        assert!(
            staging.join("precious.bin").exists(),
            "staged bytes must survive the failed move"
        );
        assert_eq!(
            std::fs::read(staging.join("precious.bin")).unwrap(),
            b"bytes"
        );
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&staging);
    }

    /// A1 (genuinely empty cleanup): a staging dir that is REALLY empty after
    /// a clean drain is removed — automatic cleanup still works when the
    /// provable-emptiness bar is met.
    #[test]
    fn a1_cli_receive_removes_genuinely_empty_staging() {
        let _iso = super::staging_guard::StagingRootGuard::new("a1_genuinely_empty");
        let _g = crate::receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let dir = temp_test_dir("a1_genuinely_empty");
        let staging_seen = std::sync::Mutex::new(None::<std::path::PathBuf>);
        let result = cli_receive_files(dir.to_str().unwrap(), "test", |args| {
            let staging = std::path::Path::new(args.last().unwrap());
            *staging_seen.lock().unwrap() = Some(staging.to_path_buf());
            Ok(fake_cli_output("moved 0/0 files"))
        });
        assert!(
            result.is_ok(),
            "empty drain must succeed: {:?}",
            result.err()
        );
        let staging = staging_seen
            .into_inner()
            .unwrap()
            .expect("closure must have captured staging");
        assert!(
            !staging.exists(),
            "provably-empty staging must be cleaned up: '{}'",
            staging.display()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ------------------------------------------------------------------
    // U1 planned integration tests (#1, #11, #12, #13, #14, #15)
    // ------------------------------------------------------------------

    /// Findings #1 & #13: `read_http_download_async` must await and propagate
    /// `flush()` errors, and `receive_http_stream_durable_async` must publish
    /// durably before invoking DELETE and remove its temp file + record a
    /// failed receipt on timeout without calling DELETE.
    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn u1_f1_f13_durable_async_receive_flush_publish_and_timeout_cleanup() {
        use std::pin::Pin;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        use std::task::{Context, Poll};

        struct FailOnFlushWriter {
            buf: Vec<u8>,
        }
        impl tokio::io::AsyncWrite for FailOnFlushWriter {
            fn poll_write(
                mut self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                data: &[u8],
            ) -> Poll<std::io::Result<usize>> {
                self.buf.extend_from_slice(data);
                Poll::Ready(Ok(data.len()))
            }
            fn poll_flush(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Poll::Ready(Err(std::io::Error::other(
                    "simulated delayed EFBIG on flush",
                )))
            }
            fn poll_shutdown(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Poll::Ready(Ok(()))
            }
        }

        // Part A (#1): flush failure must fail `read_http_download_async`.
        let raw = b"HTTP/1.0 200 OK\r\nContent-Length: 6\r\n\r\nABCDEF";
        let mut cursor = std::io::Cursor::new(&raw[..]);
        let mut bad_writer = FailOnFlushWriter { buf: Vec::new() };
        let err = read_http_download_async(&mut cursor, &mut bad_writer)
            .await
            .expect_err("delayed flush failure must not report Ok");
        assert!(
            err.contains("flush") || err.contains("EFBIG"),
            "unexpected error: {err}"
        );

        let _g = crate::receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        crate::receipts::ReceiptStore::reset_for_tests();
        let dir = temp_test_dir("u1_f1_f13_durable");

        // Part B (#1): durable publish happens BEFORE on_published (DELETE).
        let deleted_saw_published = Arc::new(AtomicBool::new(false));
        let deleted_saw_published_c = Arc::clone(&deleted_saw_published);
        let expected_final = dir.join("durable.bin");
        let expected_final_c = expected_final.clone();
        let landed = receive_http_stream_durable_async(
            &dir,
            "durable.bin",
            Some("recv-u1-ok".into()),
            std::time::Duration::from_secs(5),
            std::time::Duration::from_secs(10),
            std::io::Cursor::new(&raw[..]),
            move || async move {
                if let Ok(bytes) = std::fs::read(&expected_final_c) {
                    if bytes == b"ABCDEF" {
                        deleted_saw_published_c.store(true, Ordering::SeqCst);
                    }
                }
            },
        )
        .await
        .expect("durable receive must succeed");
        assert_eq!(std::path::PathBuf::from(&landed), expected_final);
        assert!(
            deleted_saw_published.load(Ordering::SeqCst),
            "file must already be durably published before DELETE runs"
        );
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".taildrop-recv-")
            })
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp file must not linger after publish"
        );

        // Part C (#13): stalled body timeout cleans up temp file, skips DELETE,
        // and records a failed receipt.
        let (mut server_side, client_side) = tokio::io::duplex(256);
        tokio::io::AsyncWriteExt::write_all(
            &mut server_side,
            b"HTTP/1.0 200 OK\r\nContent-Length: 100\r\n\r\npart",
        )
        .await
        .unwrap();
        let delete_called = Arc::new(AtomicBool::new(false));
        let delete_called_c = Arc::clone(&delete_called);
        let timeout_err = receive_http_stream_durable_async(
            &dir,
            "stalled.bin",
            Some("recv-u1-timeout".into()),
            std::time::Duration::from_millis(60),
            std::time::Duration::from_secs(2),
            client_side,
            move || async move {
                delete_called_c.store(true, Ordering::SeqCst);
            },
        )
        .await
        .expect_err("stalled stream must time out");
        drop(server_side);
        assert!(
            timeout_err.contains("Timeout") || timeout_err.contains("timed out"),
            "{timeout_err}"
        );
        assert!(
            !delete_called.load(Ordering::SeqCst),
            "DELETE must never run on timeout"
        );
        assert!(
            !dir.join("stalled.bin").exists(),
            "partial file must never be published on timeout"
        );
        let temp_leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".taildrop-recv-")
            })
            .collect();
        assert!(
            temp_leftovers.is_empty(),
            "temporary receive file must be cleaned up on timeout"
        );
        let receipts = crate::receipts::ReceiptStore::snapshot_for_tests();
        assert!(
            receipts.iter().any(|r| {
                r.filename == "stalled.bin"
                    && r.status == "failed"
                    && r.receive_id.as_deref() == Some("recv-u1-timeout")
            }),
            "timeout must record a failed receipt: {receipts:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Finding #11: concurrent inbox listings on the same save_dir share a
    /// single in-flight execution instead of piling up parallel requests.
    #[tokio::test]
    async fn u1_f11_incoming_coalescer_shares_single_inflight_call() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let coalescer = Arc::new(IncomingCoalescer::new());
        let executions = Arc::new(AtomicUsize::new(0));
        let mut tasks = Vec::new();
        for _ in 0..4 {
            let c = Arc::clone(&coalescer);
            let count = Arc::clone(&executions);
            tasks.push(tokio::spawn(async move {
                c.run("/tmp/inbox", move || async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(std::time::Duration::from_millis(60)).await;
                    Ok(b"[]".to_vec())
                })
                .await
            }));
        }
        for t in tasks {
            assert_eq!(t.await.unwrap().unwrap(), b"[]".to_vec());
        }
        assert_eq!(
            executions.load(Ordering::SeqCst),
            1,
            "concurrent callers must coalesce onto one in-flight call"
        );
    }

    /// Finding #12: macOS socket accept deadline shuts down the owned socket
    /// and awaits worker settlement before returning so the worker cannot
    /// publish a file or issue DELETE after terminal timeout.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn u1_f12_macos_socket_accept_timeout_shuts_down_and_awaits_worker() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixListener;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let _g = crate::receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        crate::receipts::ReceiptStore::reset_for_tests();
        let dir = temp_test_dir("u1_f12_macos_timeout");
        let sock_path = std::path::PathBuf::from(format!(
            "/tmp/td-f12-{}-{:x}.sock",
            std::process::id(),
            timestamp_tag()
        ));
        let _ = std::fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).unwrap();

        let saw_delete = Arc::new(AtomicBool::new(false));
        let saw_delete_c = Arc::clone(&saw_delete);
        let server_done = Arc::new(AtomicBool::new(false));
        let server_done_c = Arc::clone(&server_done);
        let server_thread = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut req_buf = [0u8; 512];
                let n = stream.read(&mut req_buf).unwrap_or(0);
                if String::from_utf8_lossy(&req_buf[..n]).starts_with("DELETE ") {
                    saw_delete_c.store(true, Ordering::SeqCst);
                }
                let _ = stream.write_all(b"HTTP/1.0 200 OK\r\nContent-Length: 1000\r\n\r\npart");
                let _ = stream.flush();
                // Trickle slowly past the test deadline until client shuts down.
                for _ in 0..40 {
                    std::thread::sleep(std::time::Duration::from_millis(30));
                    if stream.write_all(b"x").is_err() {
                        break;
                    }
                }
            }
            server_done_c.store(true, Ordering::SeqCst);
        });

        let err = platform::accept_file_with_socket_and_deadline(
            sock_path.to_str().unwrap(),
            "slow.bin",
            dir.to_str().unwrap(),
            Some("recv-u1-f12"),
            std::time::Duration::from_millis(120),
        )
        .await
        .expect_err("trickling transfer past deadline must time out");
        assert!(err.contains("timed out"), "unexpected error: {err}");
        assert!(
            !dir.join("slow.bin").exists(),
            "timed-out accept must never publish the destination file"
        );
        let temp_leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".taildrop-recv-")
            })
            .collect();
        assert!(
            temp_leftovers.is_empty(),
            "temp file must be removed on timeout"
        );
        assert!(
            !saw_delete.load(Ordering::SeqCst),
            "DELETE must never run after timeout"
        );
        let receipts = crate::receipts::ReceiptStore::snapshot_for_tests();
        assert!(
            receipts.iter().any(|r| {
                r.filename == "slow.bin"
                    && r.status == "failed"
                    && r.receive_id.as_deref() == Some("recv-u1-f12")
            }),
            "macOS timeout must record a failed receipt: {receipts:?}"
        );
        let _ = server_thread.join();
        let _ = std::fs::remove_file(&sock_path);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Finding #14: bounded response collection enforces max byte cap and deadline.
    #[cfg(unix)]
    #[test]
    fn u1_f14_read_bounded_sync_enforces_size_and_deadline() {
        let payload = vec![b'A'; 1024];
        let mut cursor = std::io::Cursor::new(&payload[..]);
        let size_err = read_bounded_sync(
            &mut cursor,
            256,
            std::time::Instant::now() + std::time::Duration::from_secs(5),
        )
        .expect_err("body exceeding max_bytes must fail");
        assert!(size_err.contains("exceeded maximum"), "{size_err}");

        let mut cursor2 = std::io::Cursor::new(&payload[..]);
        let deadline_err = read_bounded_sync(
            &mut cursor2,
            4096,
            std::time::Instant::now() - std::time::Duration::from_millis(1),
        )
        .expect_err("expired deadline must fail");
        assert!(deadline_err.contains("Timeout"), "{deadline_err}");
    }

    /// Finding #15: dangling symlinks count as occupied in `unique_save_path`
    /// and monotonic suffix reservation in both sync and async helpers.
    #[cfg(unix)]
    #[tokio::test]
    async fn u1_f15_dangling_symlink_skipped_by_unique_and_reserve() {
        let dir = temp_test_dir("u1_f15_dangling");
        std::os::unix::fs::symlink("/nonexistent/target/a", dir.join("report.txt")).unwrap();
        std::os::unix::fs::symlink("/nonexistent/target/b", dir.join("report (1).txt")).unwrap();

        let unique = unique_save_path(&dir, "report.txt");
        assert_eq!(unique, dir.join("report (2).txt"));

        let (_f1, reserved_sync) = reserve_unique_file(&dir, "report.txt")
            .expect("sync reserve must skip dangling symlinks");
        assert_eq!(reserved_sync, dir.join("report (2).txt"));

        let (_f2, reserved_async) = reserve_unique_file_async(&dir, "report.txt")
            .await
            .expect("async reserve must advance monotonically past occupied slots");
        assert_eq!(reserved_async, dir.join("report (3).txt"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Holistic U1 (#2 & #3): real macOS child stub verifies TAILSCALE_BE_CLI=1
    /// is set in the child environment AND macOS send streams file bytes over
    /// stdin with `file cp --name=<basename> - <peer>:`.
    #[cfg(target_os = "macos")]
    #[test]
    fn holistic_u1_f2_f3_macos_cli_sets_be_cli_and_streams_send_stdin() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_test_dir("holistic_u1_f2_f3");
        let src = dir.join("quarterly report.bin");
        let payload = b"taildrop-macos-stdin-payload-0123456789";
        std::fs::write(&src, payload).unwrap();

        let env_out = dir.join("env.txt");
        let args_out = dir.join("args.txt");
        let stdin_out = dir.join("stdin.bin");
        let stub = dir.join("fake-tailscale.sh");
        let script = format!(
            "#!/bin/sh\nprintf '%s' \"$TAILSCALE_BE_CLI\" > \"{}\"\nprintf '%s\\n' \"$@\" > \"{}\"\ncat > \"{}\"\n",
            env_out.display(),
            args_out.display(),
            stdin_out.display(),
        );
        std::fs::write(&stub, script).unwrap();
        let mut perms = std::fs::metadata(&stub).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&stub, perms).unwrap();

        let res = platform::macos_send_file_with_binary(
            stub.to_str().unwrap(),
            "studio-mac",
            src.to_str().unwrap(),
            std::time::Duration::from_secs(10),
        );
        assert!(res.is_ok(), "send failed: {res:?}");
        assert_eq!(
            std::fs::read_to_string(&env_out).unwrap(),
            "1",
            "TAILSCALE_BE_CLI must be set to 1 in child env"
        );
        let args: Vec<String> = std::fs::read_to_string(&args_out)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(
            args,
            vec![
                "file",
                "cp",
                "--name=quarterly report.bin",
                "-",
                "studio-mac:"
            ]
        );
        assert_eq!(std::fs::read(&stdin_out).unwrap(), payload);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn macos_landing_ack_precedes_recovered_socket_access() {
        use std::os::unix::net::UnixListener;
        let _g = crate::receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        crate::receipts::ReceiptStore::reset_for_tests();
        let dir = temp_test_dir("macos-landing-recovered-socket");
        let saved = dir.join("report.txt");
        std::fs::write(&saved, b"already landed").unwrap();
        crate::receipts::ReceiptStore::record_saved_with_landing(
            "report.txt",
            &saved.to_string_lossy(),
            14,
            None,
            None,
            Some("land-recovered".into()),
        );
        let socket = std::path::PathBuf::from(format!("/tmp/td-ack-{:x}.sock", timestamp_tag()));
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let result = platform::accept_file_with_socket_and_deadline_and_landing(
            socket.to_str().unwrap(),
            "report.txt",
            dir.to_str().unwrap(),
            Some("ack-recovered"),
            Some("land-recovered"),
            std::time::Duration::from_millis(60),
        )
        .await;
        let socket_was_contacted = listener.accept().is_ok();
        drop(listener);
        let _ = std::fs::remove_file(&socket);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(result, Ok(saved.to_string_lossy().into_owned()));
        assert!(
            !socket_was_contacted,
            "an explicit landing must not fetch a new inbox item"
        );
    }

    /// Holistic U1 (#9): validate BackendState before publishing peers, preserve
    /// actionable login/approval/health details, and derive Self.online honestly.
    #[test]
    fn holistic_u1_f9_backend_state_validation_and_self_online() {
        let logged_out = br#"{
            "BackendState": "NeedsLogin",
            "AuthURL": "https://login.tailscale.com/a/abc123",
            "Health": ["Tailscale is logged out"],
            "Self": { "ID": "1", "DNSName": "mac.ts.net.", "Online": false }
        }"#;
        let err = parse_status_peers(logged_out).expect_err("NeedsLogin must fail discovery");
        assert!(err.contains("NeedsLogin"), "{err}");
        assert!(
            err.contains("https://login.tailscale.com/a/abc123"),
            "{err}"
        );
        assert!(err.contains("Tailscale is logged out"), "{err}");

        let stopped = br#"{ "BackendState": "Stopped", "Self": { "ID": "1", "Online": false } }"#;
        let err_stopped = parse_status_peers(stopped).expect_err("Stopped must fail discovery");
        assert!(err_stopped.contains("stopped"), "{err_stopped}");

        let running_offline_self = br#"{
            "BackendState": "Running",
            "Self": { "ID": "1", "HostName": "mac", "DNSName": "mac.ts.net.", "Online": false }
        }"#;
        let peers = parse_status_peers(running_offline_self).expect("Running state must succeed");
        assert_eq!(peers.len(), 1);
        assert!(
            !peers[0].online,
            "Self.online must reflect daemon Online=false rather than unconditional true"
        );
    }

    /// Holistic U1 (#7): run_cancellable_blocking_with_deadline sets cancel on
    /// deadline expiry and awaits worker exit before returning (and dropping
    /// any caller-held update-drain permit).
    #[tokio::test]
    async fn holistic_u1_f7_blocking_worker_deadline_cancels_and_awaits_exit() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let worker_exited = Arc::new(AtomicBool::new(false));
        let exited_clone = Arc::clone(&worker_exited);
        let res: Result<(), String> = run_cancellable_blocking_with_deadline(
            std::time::Duration::from_millis(40),
            move |cancel| {
                while !cancel.load(Ordering::Acquire) {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                // Simulate finishing cleanup before exiting.
                std::thread::sleep(std::time::Duration::from_millis(30));
                exited_clone.store(true, Ordering::SeqCst);
                Err("accept_file timed out".to_string())
            },
        )
        .await;

        assert!(res.is_err());
        assert!(
            worker_exited.load(Ordering::SeqCst),
            "caller must not return before cancelled blocking worker actually exits"
        );
    }

    /// Holistic U1 (#10): structured AcceptError carries the full staging path
    /// even when an ancestor directory contains an apostrophe (e.g. O'Brien).
    #[test]
    fn holistic_u1_f10_structured_recovery_preserves_obrien_apostrophe() {
        let _g = crate::receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        crate::receipts::ReceiptStore::reset_for_tests();
        let base = temp_test_dir("holistic_u1_f10_O'Brien");
        let _iso = super::staging_guard::StagingRootGuard::new("holistic_u1_f10_O'Brien");
        let save_as_file = base.join("not-a-dir");
        // First create a valid save dir, stage a file, then replace save_dir with a file?
        // Easier: stage a file and make save_dir read-only or return an error from run_get after writing a file.
        let save_dir = base.join("save");
        std::fs::create_dir_all(&save_dir).unwrap();
        let _ = save_as_file;

        let err = accept_file_inner_cancellable_structured(
            "report.txt",
            save_dir.to_str().unwrap(),
            |staging| {
                std::fs::write(staging.join("report.txt"), b"partial").unwrap();
                Err("simulated CLI failure".to_string())
            },
            false,
            Some("recv-obrien"),
            None,
        )
        .expect_err("failed run_get with staged file must error");

        match err.recovery() {
            crate::receipts::Recovery::Staging { staging_path } => {
                assert!(
                    staging_path.contains("O'Brien"),
                    "structured recovery path must keep full apostrophe path, got: {staging_path}"
                );
                assert!(
                    std::path::Path::new(&staging_path).is_dir(),
                    "structured staging path must point to the real preserved dir: {staging_path}"
                );
            }
            other => panic!("expected Recovery::Staging, got {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    /// Audit Bug #1 + Plan Review R1 Blocker 2 & Note 3:
    /// - CLI LocalAPI bridge fails closed when `tailscale debug localapi` fails
    ///   (never invokes destructive `tailscale file get`).
    /// - Truncated stdout from `tailscale debug localapi GET` (exiting 0 with
    ///   fewer bytes than the independent `/localapi/v0/files/` size) is
    ///   rejected BEFORE publish and BEFORE `DELETE`, recording a failed
    ///   receipt carrying `landing_id`.
    /// - Any publication durability failure aborts BEFORE `DELETE`.
    /// - Happy path writes, verifies, publishes durably, and calls `DELETE`
    ///   only after publish succeeds.
    #[test]
    fn u1_audit_bug1_cli_localapi_bridge_verifies_size_durability_and_fails_closed() {
        use std::io::Write;
        use std::sync::atomic::{AtomicBool, Ordering};

        let _g = crate::receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        crate::receipts::ReceiptStore::reset_for_tests();
        let dir = temp_test_dir("u1_bug1_cli_localapi");
        let dir_str = dir.to_str().unwrap();

        // Part A: unavailable `tailscale debug localapi` fails closed.
        let list_err = cli_localapi_list_with(|_| Err("unknown subcommand: localapi".to_string()))
            .expect_err("unavailable debug localapi must fail closed");
        assert!(list_err.contains("localapi"), "{list_err}");

        let listing_json = br#"[{"Name":"doc.bin","Size":10}]"#.to_vec();

        // Part B: silent truncation (exit 0 with only 4 of 10 bytes) rejected before publish & DELETE.
        let del_called_trunc = AtomicBool::new(false);
        let pub_called_trunc = AtomicBool::new(false);
        let trunc_err = cli_localapi_accept_durable_with(
            "doc.bin",
            dir_str,
            Some("recv-trunc".into()),
            Some("inbox-trunc-1"),
            None,
            || Ok(listing_json.clone()),
            |_, f| {
                f.write_all(b"1234").unwrap();
                Ok(4)
            },
            |_, _, _| {
                pub_called_trunc.store(true, Ordering::SeqCst);
                Ok(())
            },
            |_| {
                del_called_trunc.store(true, Ordering::SeqCst);
                Ok(())
            },
        )
        .expect_err("truncated CLI LocalAPI stream must fail");
        assert!(trunc_err.contains("Truncated"), "{trunc_err}");
        assert!(
            !pub_called_trunc.load(Ordering::SeqCst),
            "must not publish truncated bytes"
        );
        assert!(
            !del_called_trunc.load(Ordering::SeqCst),
            "must not DELETE on truncation"
        );
        let failed = crate::receipts::ReceiptStore::snapshot_for_tests();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].status, "failed");
        assert_eq!(failed[0].landing_id.as_deref(), Some("inbox-trunc-1"));

        // Part C: publication durability failure aborts BEFORE DELETE.
        let del_called_dur = AtomicBool::new(false);
        let dur_err = cli_localapi_accept_durable_with(
            "doc.bin",
            dir_str,
            Some("recv-dur".into()),
            Some("inbox-dur-2"),
            None,
            || Ok(listing_json.clone()),
            |_, f| {
                f.write_all(b"0123456789").unwrap();
                Ok(10)
            },
            |_, _, _| Err("simulated FlushFileBuffers / dir-sync failure".to_string()),
            |_| {
                del_called_dur.store(true, Ordering::SeqCst);
                Ok(())
            },
        )
        .expect_err("durability failure must fail accept");
        assert!(dur_err.contains("FlushFileBuffers"), "{dur_err}");
        assert!(
            !del_called_dur.load(Ordering::SeqCst),
            "DELETE must NEVER run after failed durability"
        );
        assert!(
            !dir.join("doc.bin").exists(),
            "failed publish must clean up destination reservation"
        );

        // Part D: full durable publish succeeds BEFORE DELETE runs.
        let published_before_delete = AtomicBool::new(false);
        let expected_dst = dir.join("doc.bin");
        let saved = cli_localapi_accept_durable_with(
            "doc.bin",
            dir_str,
            Some("recv-ok".into()),
            Some("inbox-ok-3"),
            None,
            || Ok(listing_json),
            |_, f| {
                f.write_all(b"0123456789").unwrap();
                Ok(10)
            },
            |src, dst, d| publish_file_durable_sync(src, dst, d).map_err(|e| e.to_string()),
            |_| {
                published_before_delete.store(expected_dst.is_file(), Ordering::SeqCst);
                Ok(())
            },
        )
        .expect("durable CLI LocalAPI accept must succeed");
        assert!(
            published_before_delete.load(Ordering::SeqCst),
            "destination file must already be published before DELETE executes"
        );
        assert_eq!(std::fs::read(&saved).unwrap(), b"0123456789");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Audit Bug #10 & #23 backend: when durable local publication succeeds
    /// but daemon `DELETE` fails, the file is recorded as saved with a
    /// non-fatal cleanup warning while `PendingInboxAck` retains the arrival
    /// identity; a subsequent accept retries `DELETE` ONLY without
    /// re-downloading or publishing a collision `(1)` duplicate.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn u1_audit_bug10_failed_delete_retains_pending_ack_and_retries_delete_only() {
        use std::io::Write;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let _g = crate::receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        crate::receipts::ReceiptStore::reset_for_tests();
        let dir = temp_test_dir("u1_bug10_pending_ack");
        let dir_str = dir.to_str().unwrap();

        let listing_json = br#"[{"Name":"report.txt","Size":5}]"#.to_vec();
        let mut items = parse_and_correlate_incoming_files(&listing_json).unwrap();
        let arrival_id = items[0].landing_id.clone().expect("arrival id assigned");

        // Attempt 1: GET + publish succeed, DELETE returns HTTP 500.
        let get_calls = AtomicUsize::new(0);
        let del_calls = AtomicUsize::new(0);
        let saved1 = cli_localapi_accept_durable_with(
            "report.txt",
            dir_str,
            Some("recv-1".into()),
            Some(&arrival_id),
            None,
            || Ok(listing_json.clone()),
            |_, f| {
                get_calls.fetch_add(1, Ordering::SeqCst);
                f.write_all(b"hello").unwrap();
                Ok(5)
            },
            |src, dst, d| publish_file_durable_sync(src, dst, d).map_err(|e| e.to_string()),
            |_| {
                del_calls.fetch_add(1, Ordering::SeqCst);
                Err("HTTP 500 inbox busy".to_string())
            },
        )
        .expect("durable save should return Ok even when DELETE fails");
        assert_eq!(get_calls.load(Ordering::SeqCst), 1);
        assert_eq!(del_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            crate::receipts::ReceiptStore::pending_inbox_acks_for_tests().len(),
            1,
            "failed DELETE must retain PendingInboxAck"
        );
        let receipts1 = crate::receipts::ReceiptStore::snapshot_for_tests();
        assert_eq!(receipts1.len(), 1);
        assert_eq!(receipts1[0].status, "saved");
        assert!(
            receipts1[0]
                .error
                .as_deref()
                .is_some_and(|w| w.contains("inbox cleanup failed")),
            "saved receipt must surface non-fatal cleanup warning: {:?}",
            receipts1[0].error
        );

        // Next poll sees the same un-deleted inbox item and keeps the SAME arrival_id.
        items = parse_and_correlate_incoming_files(&listing_json).unwrap();
        assert_eq!(items[0].landing_id.as_deref(), Some(arrival_id.as_str()));

        // Attempt 2: retries DELETE ONLY (0 new downloads, 0 collision duplicates).
        let saved2 = cli_localapi_accept_durable_with(
            "report.txt",
            dir_str,
            Some("recv-2".into()),
            Some(&arrival_id),
            None,
            || Ok(listing_json.clone()),
            |_, _| {
                get_calls.fetch_add(1, Ordering::SeqCst);
                panic!("must NOT re-download while PendingInboxAck is active");
            },
            |_, _, _| panic!("must NOT re-publish while PendingInboxAck is active"),
            |_| {
                del_calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        )
        .expect("DELETE-only retry must succeed");
        assert_eq!(saved2, saved1);
        assert_eq!(get_calls.load(Ordering::SeqCst), 1, "zero extra downloads");
        assert_eq!(del_calls.load(Ordering::SeqCst), 2, "DELETE retried once");
        assert!(
            crate::receipts::ReceiptStore::pending_inbox_acks_for_tests().is_empty(),
            "successful DELETE retry must clear PendingInboxAck"
        );
        assert!(
            !dir.join("report (1).txt").exists(),
            "must NOT create duplicate collision copy"
        );

        // Also verify async durable pipeline propagates DELETE failure into PendingInboxAck
        // and preserves landing_id on timeout/failure receipts (#23 backend).
        let async_dir = dir.join("async_path");
        std::fs::create_dir_all(&async_dir).unwrap();
        let resp = b"HTTP/1.0 200 OK\r\nContent-Length: 4\r\n\r\ndata";
        let _saved_async = receive_http_stream_durable_async_with_landing(
            &async_dir,
            "async.bin",
            Some("recv-async-1".into()),
            Some("inbox-async-1".into()),
            std::time::Duration::from_secs(5),
            std::time::Duration::from_secs(10),
            &resp[..],
            || async { Err("HTTP 500 async delete failed".to_string()) },
        )
        .await
        .expect("async durable save succeeds with pending ack");
        assert_eq!(
            crate::receipts::ReceiptStore::pending_inbox_acks_for_tests().len(),
            1
        );
        let bad_resp = b"HTTP/1.0 500 Internal Error\r\n\r\nboom";
        let _err = receive_http_stream_durable_async_with_landing(
            &async_dir,
            "fail.bin",
            Some("recv-fail-1".into()),
            Some("inbox-fail-1".into()),
            std::time::Duration::from_secs(5),
            std::time::Duration::from_secs(10),
            &bad_resp[..],
            || async { Ok(()) },
        )
        .await
        .expect_err("HTTP 500 must fail");
        let last_fail = crate::receipts::ReceiptStore::snapshot_for_tests()
            .into_iter()
            .rev()
            .find(|r| r.filename == "fail.bin" && r.status == "failed")
            .expect("failed receipt must exist");
        assert_eq!(
            last_fail.landing_id.as_deref(),
            Some("inbox-fail-1"),
            "failed async receipt must preserve landing_id"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Audit Bug #7: a single shared CLI inbox-drain lock serializes
    /// concurrent accepts of different filenames (A and B) so Accept B waits
    /// until Accept A finishes staging + receipt publication and resolves via
    /// exact landing acknowledgement instead of failing "did not appear".
    #[test]
    fn u1_audit_bug7_shared_cli_drain_lock_serializes_concurrent_accepts() {
        use std::sync::{Arc, Barrier};

        let _g = crate::receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        crate::receipts::ReceiptStore::reset_for_tests();
        let dir = temp_test_dir("u1_bug7_shared_lock");
        let _iso = super::staging_guard::StagingRootGuard::new("u1_bug7_shared_lock");
        let dir_str = dir.to_str().unwrap().to_string();

        // Register both pre-drain inbox arrivals.
        let mut items = vec![
            IncomingFile {
                name: "alpha.txt".into(),
                size: 5,
                peer_name: None,
                landing_id: None,
            },
            IncomingFile {
                name: "beta.txt".into(),
                size: 4,
                peer_name: None,
                landing_id: None,
            },
        ];
        crate::receipts::ReceiptStore::reconcile_inbox_arrivals(&mut items);
        let lid_a = items[0].landing_id.clone().unwrap();
        let lid_b = items[1].landing_id.clone().unwrap();

        let drain_started = Arc::new(Barrier::new(2));
        let drain_started_a = Arc::clone(&drain_started);
        let dir_a = dir_str.clone();
        let lid_a_c = lid_a.clone();
        let t_a = std::thread::spawn(move || {
            accept_file_inner_cancellable_with_landing(
                "alpha.txt",
                &dir_a,
                |staging| {
                    std::fs::write(staging.join("alpha.txt"), b"hello").unwrap();
                    std::fs::write(staging.join("beta.txt"), b"beta").unwrap();
                    drain_started_a.wait();
                    // Hold the drain lock briefly so thread B queues behind A.
                    std::thread::sleep(std::time::Duration::from_millis(80));
                    Ok(())
                },
                false,
                Some("recv-a"),
                Some(&lid_a_c),
                None,
            )
        });

        drain_started.wait();
        let res_b = accept_file_inner_cancellable_with_landing(
            "beta.txt",
            &dir_str,
            |_staging| Ok(()), // empty inbox if it had raced
            false,
            Some("recv-b"),
            Some(&lid_b),
            None,
        )
        .expect("Accept B must serialize behind Accept A and resolve its collateral landing");
        let res_a = t_a.join().unwrap().expect("Accept A must succeed");
        assert!(std::path::Path::new(&res_a).is_file());
        assert!(std::path::Path::new(&res_b).is_file());
        assert_eq!(std::fs::read(&res_b).unwrap(), b"beta");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Audit Bug #11: collision suffix candidates and timestamp fallbacks
    /// stay within 255 UTF-8 bytes so a colliding 255-byte filename succeeds
    /// instead of failing with ENAMETOOLONG.
    #[test]
    fn u1_audit_bug11_collision_candidates_stay_within_255_bytes() {
        let dir = temp_test_dir("u1_bug11_long_name");
        let long_stem = "a".repeat(251);
        let name = format!("{long_stem}.txt");
        assert_eq!(name.len(), 255);
        std::fs::write(dir.join(&name), b"existing").unwrap();

        let (file, reserved) = reserve_unique_file(&dir, &name)
            .expect("colliding 255-byte name must reserve a bounded suffix without ENAMETOOLONG");
        drop(file);
        let reserved_name = reserved.file_name().unwrap().to_str().unwrap();
        assert!(
            reserved_name.len() <= 255,
            "reserved name exceeded 255 bytes: {}",
            reserved_name.len()
        );
        assert!(
            reserved_name.ends_with(".txt"),
            "extension must be preserved: {reserved_name}"
        );
        assert_ne!(reserved_name, name);

        let fallback = candidate_save_path(&dir, &name, 1000);
        let fb_name = fallback.file_name().unwrap().to_str().unwrap();
        assert!(
            fb_name.len() <= 255,
            "timestamp fallback exceeded 255 bytes: {}",
            fb_name.len()
        );
        assert!(fb_name.ends_with(".txt"), "{fb_name}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Audit Bug #12: a collateral staging-move failure must NOT cause
    /// `accept_file_inner_cancellable_with_landing` to return Err when the
    /// requested file itself landed successfully; instead the collateral
    /// failure is recorded independently under its own filename with its
    /// preserved staging path.
    #[cfg(unix)]
    #[test]
    fn u1_audit_bug12_collateral_move_failure_does_not_fail_landed_requested_file() {
        use std::os::unix::fs::PermissionsExt;

        let _g = crate::receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        crate::receipts::ReceiptStore::reset_for_tests();
        let dir = temp_test_dir("u1_bug12_collateral");
        let _iso = super::staging_guard::StagingRootGuard::new("u1_bug12_collateral");
        let dir_str = dir.to_str().unwrap();

        let col_path_holder = std::sync::Mutex::new(None::<std::path::PathBuf>);
        let landed = accept_file_inner_cancellable_with_landing(
            "requested.txt",
            dir_str,
            |staging| {
                std::fs::write(staging.join("requested.txt"), b"good-data").unwrap();
                let col = staging.join("unreadable-collateral.txt");
                std::fs::write(&col, b"col-data").unwrap();
                // Make collateral unreadable so sync_file_path fails EACCES while requested.txt succeeds.
                std::fs::set_permissions(&col, std::fs::Permissions::from_mode(0o000)).unwrap();
                *col_path_holder.lock().unwrap() = Some(col);
                Ok(())
            },
            false,
            Some("recv-req"),
            None,
            None,
        )
        .expect("requested.txt landed and must return Ok despite collateral failure");
        assert_eq!(std::fs::read(&landed).unwrap(), b"good-data");

        let receipts = crate::receipts::ReceiptStore::snapshot_for_tests();
        assert!(
            receipts
                .iter()
                .any(|r| r.filename == "requested.txt" && r.status == "saved"),
            "requested.txt must have a saved receipt: {receipts:?}"
        );
        let col_receipt = receipts
            .iter()
            .find(|r| r.filename == "unreadable-collateral.txt" && r.status == "failed")
            .expect("collateral failure must be published under its own filename");
        assert!(
            matches!(
                col_receipt.recovery,
                Some(crate::receipts::Recovery::Staging { .. })
            ),
            "collateral failure must carry Recovery::Staging: {:?}",
            col_receipt.recovery
        );

        // Restore permissions so cleanup succeeds.
        if let Some(col) = col_path_holder.lock().unwrap().take() {
            let _ = std::fs::set_permissions(&col, std::fs::Permissions::from_mode(0o600));
            if let Some(parent) = col.parent() {
                let _ = std::fs::remove_dir_all(parent);
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Audit Bug #13: `macos_send_file_with_binary` opens Unix sources
    /// nonblocking and rejects non-regular files (such as a FIFO with no
    /// writer) immediately without blocking past the cap.
    #[cfg(target_os = "macos")]
    #[test]
    fn u1_audit_bug13_macos_send_rejects_fifo_without_blocking() {
        let dir = temp_test_dir("u1_bug13_fifo");
        let fifo = dir.join("blocked.fifo");
        let c_fifo = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        let rc = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed");

        let t0 = std::time::Instant::now();
        let err = platform::macos_send_file_with_binary(
            "/usr/bin/true",
            "peer-a",
            fifo.to_str().unwrap(),
            std::time::Duration::from_millis(50),
        )
        .expect_err("FIFO must be rejected before launching tailscale file cp");
        let elapsed = t0.elapsed();
        assert!(
            err.contains("only regular files are supported"),
            "expected non-regular file rejection, got: {err}"
        );
        assert!(
            elapsed < std::time::Duration::from_millis(250),
            "FIFO rejection must not block (took {:?})",
            elapsed
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Bug #3 (P0): when `rename(src, dest)` succeeds and only post-rename
    /// parent directory `fsync` fails (simulated via a `0300` write+exec-only
    /// destination dir where `open(dir, O_RDONLY)` fails with `EACCES`),
    /// `move_file_into_dir_cancellable` MUST NOT unlink `dest` (which now holds
    /// the sole copy of the recovered staging file).
    #[cfg(unix)]
    #[test]
    fn audit_bug3_post_rename_sync_failure_preserves_sole_copy() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_test_dir("audit_bug3_post_rename");
        let src_dir = dir.join("staging");
        let dst_dir = dir.join("dest");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::create_dir_all(&dst_dir).unwrap();
        let src = src_dir.join("precious.bin");
        std::fs::write(&src, b"irreplaceable-user-bytes").unwrap();

        // 0o300 allows creating files and renaming into `dst_dir`, while
        // `File::open(&dst_dir)` in `sync_parent_dir` fails with EACCES.
        std::fs::set_permissions(&dst_dir, std::fs::Permissions::from_mode(0o300)).unwrap();

        let res = move_file_into_dir_cancellable(&src, &dst_dir, "precious.bin", None);
        std::fs::set_permissions(&dst_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        assert!(
            res.is_err(),
            "post-rename EACCES sync error must still be reported"
        );
        assert!(
            !src.exists(),
            "source was moved by rename before sync_parent_dir ran"
        );
        assert_eq!(
            std::fs::read(dst_dir.join("precious.bin")).expect(
                "BUG #3: destination holding the sole copy MUST NOT be deleted after rename"
            ),
            b"irreplaceable-user-bytes"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Bug #3 (P0): `is_unsupported_dir_sync_error` treats `EINVAL`/`EOPNOTSUPP`/
    /// `ENOTSUP`/`Unsupported` as non-fatal filesystem capabilities while
    /// preserving genuine I/O errors (`EIO`, `EACCES`).
    #[cfg(unix)]
    #[test]
    fn audit_bug3_unsupported_dir_sync_errors_classified_accurately() {
        assert!(is_unsupported_dir_sync_error(
            &std::io::Error::from_raw_os_error(libc::EINVAL)
        ));
        assert!(is_unsupported_dir_sync_error(
            &std::io::Error::from_raw_os_error(libc::EOPNOTSUPP)
        ));
        assert!(is_unsupported_dir_sync_error(
            &std::io::Error::from_raw_os_error(libc::ENOTSUP)
        ));
        assert!(is_unsupported_dir_sync_error(&std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "fsync dir unsupported"
        )));
        assert!(!is_unsupported_dir_sync_error(
            &std::io::Error::from_raw_os_error(libc::EIO)
        ));
        assert!(!is_unsupported_dir_sync_error(
            &std::io::Error::from_raw_os_error(libc::EACCES)
        ));
    }

    /// Bug #7 (P1): when `suppress_auth_failure_receipt` is true (Windows
    /// named-pipe path before CLI fallback), HTTP 401/403 must clean up the
    /// temp file and return `Err` WITHOUT recording a spurious `"failed"`
    /// receipt.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn audit_bug7_auth_denial_suppresses_spurious_failed_receipt_on_fallback() {
        let _g = crate::receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        crate::receipts::ReceiptStore::reset_for_tests();
        let dir = temp_test_dir("audit_bug7_auth_suppress");

        let resp_403 = b"HTTP/1.0 403 Forbidden\r\n\r\naccess denied";
        let err = receive_http_stream_durable_async_inner(
            &dir,
            "secret.pdf",
            Some("recv-win-1".into()),
            Some("inbox-win-1".into()),
            std::time::Duration::from_secs(5),
            std::time::Duration::from_secs(10),
            &resp_403[..],
            || async { Ok(()) },
            true,
        )
        .await
        .expect_err("HTTP 403 must return Err for CLI fallback");
        assert!(is_http_auth_error(&err));
        assert!(
            crate::receipts::ReceiptStore::snapshot_for_tests().is_empty(),
            "retryable 403 before CLI fallback must NOT record a spurious failed receipt"
        );
        assert!(
            std::fs::read_dir(&dir).unwrap().next().is_none(),
            "temp file must be cleaned up on 403"
        );

        // When suppression is false (e.g. Linux), HTTP 403 still records a failed receipt.
        let _ = receive_http_stream_durable_async_inner(
            &dir,
            "secret.pdf",
            Some("recv-lin-1".into()),
            Some("inbox-lin-1".into()),
            std::time::Duration::from_secs(5),
            std::time::Duration::from_secs(10),
            &resp_403[..],
            || async { Ok(()) },
            false,
        )
        .await
        .expect_err("HTTP 403 must fail");
        let snap = crate::receipts::ReceiptStore::snapshot_for_tests();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].status, "failed");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Bug #8 (P1): `validate_peer_id` rejects empty, `.`, `..`, slashes, and
    /// URL delimiters; `stream_file_to_stream` streams exact `fstat` bytes and
    /// caps responses via `read_bounded_async`.
    #[test]
    fn audit_bug8_validate_peer_id_blocks_path_traversal() {
        assert!(validate_peer_id("").is_err());
        assert!(validate_peer_id(".").is_err());
        assert!(validate_peer_id("..").is_err());
        assert!(validate_peer_id("../files").is_err());
        assert!(validate_peer_id("a/b").is_err());
        assert!(validate_peer_id("a\\b").is_err());
        assert!(validate_peer_id("peer?x=1").is_err());
        assert!(validate_peer_id("peer#frag").is_err());
        assert!(validate_peer_id("peer id").is_err());
        assert!(validate_peer_id("n123456CNTRL").is_ok());
        assert!(validate_peer_id("1234567890").is_ok());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn audit_bug8_stream_file_to_stream_exact_content_length_and_bounded_response() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = temp_test_dir("audit_bug8_stream");
        let file = dir.join("payload.bin");
        std::fs::write(&file, b"hello world").unwrap();

        // 1. Normal upload writes exact Content-Length and parses 200 response.
        let (mut client, mut server) = tokio::io::duplex(4096);
        let server_task = tokio::spawn(async move {
            let mut req = vec![0u8; 1024];
            let mut total = Vec::new();
            loop {
                let n = server.read(&mut req).await.unwrap();
                if n == 0 {
                    break;
                }
                total.extend_from_slice(&req[..n]);
                if total.ends_with(b"hello world") {
                    break;
                }
            }
            let text = String::from_utf8_lossy(&total);
            assert!(text.contains("Content-Length: 11\r\n"));
            server
                .write_all(b"HTTP/1.1 200 OK\r\n\r\n{\"ok\":true}")
                .await
                .unwrap();
            let _ = server.shutdown().await;
        });
        let body = stream_file_to_stream(
            &mut client,
            "/localapi/v0/file-put/n1/payload.bin",
            file.to_str().unwrap(),
        )
        .await
        .expect("upload should succeed");
        server_task.await.unwrap();
        assert_eq!(body, b"{\"ok\":true}");

        // 2. Bounded response reader rejects oversized daemon responses.
        let big = vec![b'x'; 2048];
        let mut cursor = &big[..];
        let err = read_bounded_async(&mut cursor, 1024)
            .await
            .expect_err("oversized response must fail");
        assert!(err.contains("exceeded maximum allowed size"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Bug #22 (P2): `AcceptSerializer` serializes concurrent accepts for the
    /// same filename while allowing distinct filenames to run in parallel.
    #[tokio::test]
    async fn audit_bug22_accept_serializer_serializes_same_filename() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let serializer = Arc::new(AcceptSerializer::new());
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));

        let mut handles = Vec::new();
        for _ in 0..4 {
            let ser = Arc::clone(&serializer);
            let act = Arc::clone(&active);
            let max = Arc::clone(&max_active);
            handles.push(tokio::spawn(async move {
                let lock = ser.lock_for("same-file.txt");
                let _guard = lock.lock().await;
                let cur = act.fetch_add(1, Ordering::SeqCst) + 1;
                max.fetch_max(cur, Ordering::SeqCst);
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                act.fetch_sub(1, Ordering::SeqCst);
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        assert_eq!(
            max_active.load(Ordering::SeqCst),
            1,
            "same-filename accepts must never execute concurrently"
        );
    }

    /// Bug #22 (P2): two concurrent macOS accepts for the exact same
    /// `(filename, landing_id)` serialize so only ONE download runs, zero
    /// collision duplicates (`report (1).txt`) are created, and both callers
    /// resolve to the exact same saved file with zero PendingInboxAck warnings.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn audit_bug22_concurrent_macos_accept_dedups_and_avoids_duplicate_file() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixListener;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let _g = crate::receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        crate::receipts::ReceiptStore::reset_for_tests();

        let dir = temp_test_dir("audit_bug22_concurrent");
        let sock_path = dir.join("fake.sock");
        let save_dir = dir.join("save");
        std::fs::create_dir_all(&save_dir).unwrap();

        let listener = UnixListener::bind(&sock_path).unwrap();
        let get_hits = Arc::new(AtomicUsize::new(0));
        let get_hits_bg = Arc::clone(&get_hits);
        let server = std::thread::spawn(move || {
            // Expect exactly 2 requests (1 GET + 1 DELETE), never 2 GETs.
            for _ in 0..2 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 1024];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                if req.starts_with("GET ") {
                    get_hits_bg.fetch_add(1, Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(60));
                    let _ = stream.write_all(b"HTTP/1.0 200 OK\r\nContent-Length: 5\r\n\r\nhello");
                } else if req.starts_with("DELETE ") {
                    let _ = stream.write_all(b"HTTP/1.0 200 OK\r\n\r\n");
                }
            }
        });

        let sock_str = sock_path.to_string_lossy().to_string();
        let save_str = save_dir.to_string_lossy().to_string();
        let (r1, r2) = tokio::join!(
            platform::accept_file_with_socket_and_deadline_and_landing(
                &sock_str,
                "report.txt",
                &save_str,
                Some("recv-concurrent-1"),
                Some("inbox-shared-1"),
                std::time::Duration::from_secs(5),
            ),
            platform::accept_file_with_socket_and_deadline_and_landing(
                &sock_str,
                "report.txt",
                &save_str,
                Some("recv-concurrent-2"),
                Some("inbox-shared-1"),
                std::time::Duration::from_secs(5),
            ),
        );
        let p1 = r1.expect("first concurrent accept must succeed");
        let p2 = r2.expect("second concurrent accept must resolve to same landing");
        server.join().unwrap();

        assert_eq!(p1, p2, "both callers must resolve to the same saved path");
        assert_eq!(
            get_hits.load(Ordering::SeqCst),
            1,
            "serialized concurrent accept must issue only ONE GET"
        );
        assert!(
            !save_dir.join("report (1).txt").exists(),
            "must NOT publish a duplicate collision file"
        );
        assert!(
            crate::receipts::ReceiptStore::pending_inbox_acks_for_tests().is_empty(),
            "must NOT leave any PendingInboxAck"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Bug #25 (P2): `retry_pending_inbox_acks_with` performs background
    /// DELETE-only cleanup for pending acks still present in the inbox and
    /// clears the cleanup warning on the corresponding saved receipt.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn audit_bug25_background_retry_pending_inbox_acks_deletes_and_clears_warning() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let _g = crate::receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        crate::receipts::ReceiptStore::reset_for_tests();

        let dir = temp_test_dir("audit_bug25_bg_retry");
        let saved = dir.join("note.txt");
        std::fs::write(&saved, b"saved-bytes").unwrap();

        let mut items = vec![IncomingFile {
            name: "note.txt".into(),
            size: 11,
            peer_name: None,
            landing_id: None,
        }];
        crate::receipts::ReceiptStore::reconcile_inbox_arrivals(&mut items);
        let lid = items[0].landing_id.clone().unwrap();

        finalize_durable_landing_with_delete(
            "note.txt",
            &saved,
            11,
            Some("recv-1".into()),
            Some(&lid),
            Err("transient daemon error".into()),
        );
        assert_eq!(
            crate::receipts::ReceiptStore::pending_inbox_acks_for_tests().len(),
            1
        );
        assert!(crate::receipts::ReceiptStore::snapshot_for_tests()[0]
            .error
            .is_some());

        let delete_calls = Arc::new(AtomicUsize::new(0));
        let del_bg = Arc::clone(&delete_calls);
        let cleared = retry_pending_inbox_acks_with(&items, move |name| {
            let del = Arc::clone(&del_bg);
            async move {
                assert_eq!(name, "note.txt");
                del.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        })
        .await;

        assert_eq!(delete_calls.load(Ordering::SeqCst), 1);
        assert_eq!(cleared.len(), 1);
        assert!(crate::receipts::ReceiptStore::pending_inbox_acks_for_tests().is_empty());
        let snap = crate::receipts::ReceiptStore::snapshot_for_tests();
        assert_eq!(snap.len(), 1);
        assert_eq!(
            snap[0].error, None,
            "background retry DELETE must clear the saved receipt warning"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Bug #26 (P2): CLI runners check `cancel` BEFORE `spawn()`, cap captured
    /// output via `read_pipe_capped`, and support idle-progress timeout on
    /// stdout streaming.
    #[cfg(unix)]
    #[test]
    fn audit_bug26_cli_runners_pre_spawn_cancel_capped_pipes_and_idle_timeout() {
        use std::sync::atomic::AtomicBool;

        let dir = temp_test_dir("audit_bug26_cli");
        let sentinel = dir.join("should-not-exist");
        let cancelled = AtomicBool::new(true);

        // Pre-spawn cancel check in run_command_with_cap_cancellable.
        let mut cmd1 = std::process::Command::new("sh");
        cmd1.args(["-c", &format!("touch '{}'", sentinel.display())]);
        let err1 = run_command_with_cap_cancellable(
            cmd1,
            std::time::Duration::from_secs(5),
            Some(&cancelled),
        )
        .expect_err("already-cancelled command must fail before spawn");
        assert!(err1.contains("cancelled before spawn"));
        assert!(!sentinel.exists(), "command must not have spawned");

        // Pre-spawn cancel check in run_command_stdout_to_file_capped_with_idle.
        let mut out = std::fs::File::create(dir.join("out.bin")).unwrap();
        let mut cmd2 = std::process::Command::new("sh");
        cmd2.args(["-c", &format!("touch '{}'", sentinel.display())]);
        let err2 = run_command_stdout_to_file_capped_with_idle(
            cmd2,
            &mut out,
            std::time::Duration::from_secs(5),
            Some(std::time::Duration::from_secs(2)),
            Some(&cancelled),
        )
        .expect_err("already-cancelled streaming command must fail before spawn");
        assert!(err2.contains("cancelled before spawn"));
        assert!(
            !sentinel.exists(),
            "streaming command must not have spawned"
        );

        // Pipe cap drains full input while capping buffered bytes.
        let big = vec![b'A'; 4096];
        let (buf, truncated) = read_pipe_capped(&big[..], 128);
        assert_eq!(buf.len(), 128);
        assert!(truncated);

        // Idle timeout kills stalled process while active chunks survive past idle_cap.
        let mut stalled_out = std::fs::File::create(dir.join("stalled.bin")).unwrap();
        let mut stalled_cmd = std::process::Command::new("sh");
        stalled_cmd.args(["-c", "exec sleep 3"]);
        let t0 = std::time::Instant::now();
        let stalled_res = run_command_stdout_to_file_capped_with_idle(
            stalled_cmd,
            &mut stalled_out,
            std::time::Duration::from_secs(5),
            Some(std::time::Duration::from_millis(120)),
            None,
        );
        assert!(stalled_res.is_err(), "stalled child must hit idle timeout");
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(2),
            "idle timeout must trigger well before overall cap"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Bug #26 (P2): Windows send argument builder validates `peer_name` and
    /// emits `--` before positional paths so leading `-` paths cannot inject flags.
    #[test]
    fn audit_bug26_windows_send_args_and_peer_name_validation() {
        assert!(validate_cli_peer_name("").is_err());
        assert!(validate_cli_peer_name("--help").is_err());
        assert!(validate_cli_peer_name("peer/evil").is_err());
        assert!(validate_cli_peer_name("my-laptop").is_ok());

        let args = windows_send_file_args(r"C:\tmp\-dash.txt", "my-laptop").unwrap();
        assert_eq!(
            args,
            vec!["file", "cp", "--", r"C:\tmp\-dash.txt", "my-laptop:"]
        );
        assert!(windows_send_file_args(r"C:\tmp\a.txt", "-flag").is_err());
    }

    /// Bug #27 (P2): `sanitize_windows_filename` neutralizes NTFS ADS colons,
    /// Windows-illegal characters, trailing spaces/dots, and reserved DOS device
    /// names (including space-before-dot variants like `CON .txt`).
    #[test]
    fn audit_bug27_sanitize_windows_filename_blocks_ads_and_reserved_devices() {
        assert_eq!(
            sanitize_windows_filename("a.txt:evil.exe"),
            "a.txt_evil.exe"
        );
        assert_eq!(sanitize_windows_filename("CON"), "_CON");
        assert_eq!(sanitize_windows_filename("nul.txt"), "_nul.txt");
        assert_eq!(sanitize_windows_filename("CON .txt"), "_CON .txt");
        assert_eq!(sanitize_windows_filename("COM1"), "_COM1");
        assert_eq!(sanitize_windows_filename("LPT9.log"), "_LPT9.log");
        assert_eq!(sanitize_windows_filename("trailing. "), "trailing");
        assert_eq!(sanitize_windows_filename("a<b>c|d?e*f"), "a_b_c_d_e_f");
        assert_eq!(sanitize_windows_filename("..."), "file");
        assert_eq!(
            sanitize_windows_filename("normal-file_1.txt"),
            "normal-file_1.txt"
        );
    }

    /// Bug #59 (P3): `discover_socket_path_from` skips stale/non-socket files
    /// and selects the first connectable Unix socket.
    #[cfg(unix)]
    #[test]
    fn audit_bug59_discover_socket_path_skips_stale_file_for_live_socket() {
        use std::os::unix::net::UnixListener;

        let dir = temp_test_dir("audit_bug59_sock");
        let stale = dir.join("stale.socket");
        let live = dir.join("live.sock");
        std::fs::write(&stale, b"stale").unwrap();
        let _listener = UnixListener::bind(&live).unwrap();

        let stale_s = stale.to_string_lossy().to_string();
        let live_s = live.to_string_lossy().to_string();
        let chosen = discover_socket_path_from(&[&stale_s, &live_s]);
        assert_eq!(
            chosen, live_s,
            "socket discovery must skip stale non-connectable file and pick live socket"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Bug #59 (P3): macOS `try_socket_get_at` maps HTTP 401/403 to
    /// `SocketGetError::Connect` (triggering CLI fallback + operator hint)
    /// instead of `SocketGetError::Other`.
    #[cfg(target_os = "macos")]
    #[test]
    fn audit_bug59_macos_try_socket_get_maps_401_403_to_connect() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixListener;

        let dir = temp_test_dir("audit_bug59_403");
        let sock = dir.join("denied.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let server = std::thread::spawn(move || {
            for status in ["403 Forbidden", "401 Unauthorized"] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf);
                let _ =
                    stream.write_all(format!("HTTP/1.0 {status}\r\n\r\naccess denied").as_bytes());
            }
        });

        let sock_s = sock.to_string_lossy().to_string();
        for _ in 0..2 {
            match platform::try_socket_get_at(&sock_s, "/localapi/v0/files/") {
                Err(SocketGetError::Connect(msg)) => {
                    assert!(
                        msg.contains("operator"),
                        "expected operator hint in fallback message: {msg}"
                    );
                }
                other => panic!("expected SocketGetError::Connect on 401/403, got: {other:?}"),
            }
        }
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ============================================================
    // Phase 1 Reliability Upgrade Tests
    // ============================================================

    #[test]
    fn p1_adaptive_final_ack_timeout_and_cli_cap() {
        assert_eq!(
            adaptive_final_ack_timeout(0),
            std::time::Duration::from_secs(120)
        );
        assert_eq!(
            adaptive_final_ack_timeout(100 * 1024 * 1024),
            std::time::Duration::from_secs(120)
        );
        assert_eq!(
            adaptive_final_ack_timeout(500 * 1024 * 1024),
            std::time::Duration::from_secs(250)
        );
        assert_eq!(
            adaptive_final_ack_timeout(2 * 1024 * 1024 * 1024),
            std::time::Duration::from_secs(600)
        );

        // CLI cap is never the old 600s hard cap; minimum is 3600s and scales
        // linearly at 256 KiB/s for multi-GB transfers.
        assert_eq!(
            adaptive_cli_send_cap(10 * 1024 * 1024),
            std::time::Duration::from_secs(3600)
        );
        assert_eq!(
            adaptive_cli_send_cap(2 * 1024 * 1024 * 1024),
            std::time::Duration::from_secs(8192)
        );
        assert!(adaptive_cli_send_cap(10 * 1024 * 1024 * 1024).as_secs() >= 40_000);
    }

    #[test]
    fn p1_torn_read_detection_size_and_mtime() {
        let t1 = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let t2 = t1 + std::time::Duration::from_secs(2);

        let id1 = FileIdentitySnapshot {
            len: 4096,
            modified: Some(t1),
        };
        assert!(verify_file_unchanged("/tmp/a.bin", id1, id1).is_ok());

        // Size drift caught
        let grown = FileIdentitySnapshot {
            len: 8192,
            modified: Some(t1),
        };
        let err_size =
            verify_file_unchanged("/tmp/a.bin", id1, grown).expect_err("size drift must fail");
        assert!(
            err_size.contains("Source file modified during transfer"),
            "{err_size}"
        );

        // Same-size mtime drift caught
        let overwritten = FileIdentitySnapshot {
            len: 4096,
            modified: Some(t2),
        };
        let err_mtime = verify_file_unchanged("/tmp/a.bin", id1, overwritten)
            .expect_err("same-size mtime drift must fail");
        assert!(
            err_mtime.contains("Source file modified during transfer"),
            "{err_mtime}"
        );
    }

    #[test]
    fn p1_check_local_free_space_and_fat32_limits() {
        let fake_dir = std::path::Path::new("/tmp/taildrop-test");

        // Normal volume: enforces 16 MiB headroom.
        let one_gib = 1024 * 1024 * 1024u64;
        assert!(
            check_free_space_values(100 * 1024 * 1024, one_gib, 50 * 1024 * 1024, fake_dir).is_ok()
        );
        let err = check_free_space_values(20 * 1024 * 1024, one_gib, 10 * 1024 * 1024, fake_dir)
            .expect_err("10 MiB + 16 MiB headroom > 20 MiB available must fail");
        assert!(err.contains("Insufficient disk space"), "{err}");

        // Tiny volume (<= 32 MiB total): uses exact required_bytes without headroom.
        let tiny_total = 16 * 1024 * 1024u64;
        assert!(
            check_free_space_values(8 * 1024 * 1024, tiny_total, 8 * 1024 * 1024, fake_dir).is_ok()
        );
        let tiny_err =
            check_free_space_values(4 * 1024 * 1024, tiny_total, 8 * 1024 * 1024, fake_dir)
                .expect_err("exceeding available on tiny disk must fail");
        assert!(tiny_err.contains("Insufficient disk space"), "{tiny_err}");

        // FAT32 4 GiB limit checks.
        let fat32_max = (1u64 << 32) - 1;
        let over_4gib = 1u64 << 32;
        assert!(check_fat32_file_size_limit("FAT32", fat32_max, fake_dir).is_ok());
        assert!(check_fat32_file_size_limit("msdos", over_4gib, fake_dir).is_err());
        assert!(check_fat32_file_size_limit("vfat", over_4gib, fake_dir).is_err());
        assert!(check_fat32_file_size_limit("FAT32", over_4gib, fake_dir).is_err());
        assert!(check_fat32_file_size_limit("exfat", over_4gib, fake_dir).is_ok());
        assert!(check_fat32_file_size_limit("apfs", over_4gib, fake_dir).is_ok());

        // Real filesystem probe on temp dir.
        let dir = temp_test_dir("p1_free_space");
        assert!(check_local_free_space(&dir, 1024).is_ok());
        let huge_err = check_local_free_space(&dir, u64::MAX / 2)
            .expect_err("absurdly large required_bytes must fail pre-flight");
        assert!(huge_err.contains("Insufficient disk space"), "{huge_err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn p1_stream_file_to_stream_progress_cancel_stall_and_torn_read() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = temp_test_dir("p1_stream_progress");

        // 1. Multi-chunk (> 2 x 128 KiB) upload emits real monotonic progress callbacks.
        let file = dir.join("big.bin");
        let payload = vec![0x5Au8; 300 * 1024];
        std::fs::write(&file, &payload).unwrap();

        let (mut client, mut server) = tokio::io::duplex(64 * 1024);
        let expected_len = payload.len();
        let server_task = tokio::spawn(async move {
            let mut req = Vec::new();
            let mut buf = [0u8; 16 * 1024];
            let mut header_end = None;
            loop {
                let n = server.read(&mut buf).await.unwrap();
                if n == 0 {
                    break;
                }
                req.extend_from_slice(&buf[..n]);
                if header_end.is_none() {
                    header_end = req.windows(4).position(|w| w == b"\r\n\r\n");
                }
                if let Some(end) = header_end {
                    if req.len() - (end + 4) >= expected_len {
                        break;
                    }
                }
            }
            let end = header_end.expect("HTTP headers present");
            assert_eq!(req.len() - (end + 4), expected_len);
            server
                .write_all(b"HTTP/1.1 200 OK\r\n\r\n{\"ok\":true}")
                .await
                .unwrap();
            let _ = server.shutdown().await;
        });

        let events: Arc<Mutex<Vec<(u64, u64)>>> = Arc::new(Mutex::new(Vec::new()));
        let events_cb = Arc::clone(&events);
        let cb: SendProgressCallback = Arc::new(move |sent, total| {
            events_cb.lock().unwrap().push((sent, total));
        });

        let body = stream_file_to_stream_with_progress(
            &mut client,
            "/localapi/v0/file-put/n1/big.bin",
            file.to_str().unwrap(),
            None,
            Some(cb),
        )
        .await
        .expect("multi-chunk upload should succeed");
        server_task.await.unwrap();
        assert_eq!(body, b"{\"ok\":true}");

        let recorded = events.lock().unwrap().clone();
        assert!(
            recorded.len() >= 4,
            "expected initial + >=3 chunk progress callbacks for 300 KiB file, got {recorded:?}"
        );
        assert_eq!(recorded.first(), Some(&(0, expected_len as u64)));
        assert_eq!(
            recorded.last(),
            Some(&(expected_len as u64, expected_len as u64))
        );
        assert!(
            recorded.windows(2).all(|w| w[0].0 <= w[1].0),
            "progress must be monotonic: {recorded:?}"
        );

        // 2. Cancellation aborts promptly while blocked on a non-reading peer.
        let (mut client_cancel, _server_stuck) = tokio::io::duplex(4096);
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let cancel_trigger = Arc::clone(&cancel_flag);
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
            cancel_trigger.store(true, Ordering::Release);
        });
        let cancel_err = stream_file_to_stream_with_options(
            &mut client_cancel,
            "/localapi/v0/file-put/n1/big.bin",
            file.to_str().unwrap(),
            std::time::Duration::from_secs(10),
            Some(std::time::Duration::from_secs(10)),
            Some(cancel_flag),
            None,
        )
        .await
        .expect_err("cancelled upload must fail");
        assert!(
            cancel_err.to_ascii_lowercase().contains("cancelled"),
            "{cancel_err}"
        );

        // 3. Per-write stall timeout fires promptly on a wedged peer.
        let (mut client_stall, _server_wedged) = tokio::io::duplex(4096);
        let stall_err = stream_file_to_stream_with_options(
            &mut client_stall,
            "/localapi/v0/file-put/n1/big.bin",
            file.to_str().unwrap(),
            std::time::Duration::from_millis(150),
            Some(std::time::Duration::from_secs(10)),
            None,
            None,
        )
        .await
        .expect_err("stalled upload must fail");
        assert!(
            stall_err.to_ascii_lowercase().contains("stalled")
                || stall_err.to_ascii_lowercase().contains("timeout"),
            "{stall_err}"
        );

        // 4. Torn-read detection: modifying source file mid-transfer fails with
        //    "Source file modified during transfer".
        let torn_file = dir.join("mutating.bin");
        std::fs::write(&torn_file, vec![0xABu8; 300 * 1024]).unwrap();
        let torn_path_for_mut = torn_file.clone();
        let mutated = Arc::new(AtomicBool::new(false));
        let mutated_cb = Arc::clone(&mutated);
        let mutate_on_progress: SendProgressCallback = Arc::new(move |sent, _| {
            if sent > 0 && !mutated_cb.swap(true, Ordering::SeqCst) {
                let mut f = std::fs::OpenOptions::new()
                    .append(true)
                    .open(&torn_path_for_mut)
                    .unwrap();
                std::io::Write::write_all(&mut f, b"EXTRA-TORN-BYTES").unwrap();
            }
        });
        let (mut client_torn, mut server_torn) = tokio::io::duplex(64 * 1024);
        let drain_task = tokio::spawn(async move {
            let mut buf = [0u8; 16 * 1024];
            while let Ok(n) = server_torn.read(&mut buf).await {
                if n == 0 {
                    break;
                }
            }
        });
        let torn_err = stream_file_to_stream_with_options(
            &mut client_torn,
            "/localapi/v0/file-put/n1/mutating.bin",
            torn_file.to_str().unwrap(),
            std::time::Duration::from_secs(5),
            Some(std::time::Duration::from_secs(5)),
            None,
            Some(mutate_on_progress),
        )
        .await
        .expect_err("mid-transfer source file modification must fail");
        drop(client_torn);
        let _ = drain_task.await;
        assert!(
            torn_err.contains("Source file modified during transfer"),
            "{torn_err}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn p1_macos_cli_send_progress_cancel_stall_and_torn_read() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex};

        let dir = temp_test_dir("p1_macos_cli_send");
        let src = dir.join("streamed.bin");
        let payload = vec![0x3Cu8; 300 * 1024];
        std::fs::write(&src, &payload).unwrap();

        // 1. Real progress callbacks + exact payload delivered to stdin.
        let stdin_out = dir.join("stdin.bin");
        let ok_stub = dir.join("ok-tailscale.sh");
        std::fs::write(
            &ok_stub,
            format!("#!/bin/sh\ncat > \"{}\"\n", stdin_out.display()),
        )
        .unwrap();
        std::fs::set_permissions(&ok_stub, std::fs::Permissions::from_mode(0o755)).unwrap();

        let events: Arc<Mutex<Vec<(u64, u64)>>> = Arc::new(Mutex::new(Vec::new()));
        let events_cb = Arc::clone(&events);
        let cb: SendProgressCallback = Arc::new(move |sent, total| {
            events_cb.lock().unwrap().push((sent, total));
        });

        let res = platform::macos_send_file_with_binary_full(
            ok_stub.to_str().unwrap(),
            "studio-mac",
            src.to_str().unwrap(),
            std::time::Duration::from_secs(30),
            std::time::Duration::from_secs(10),
            Some(std::time::Duration::from_secs(10)),
            None,
            Some(cb),
        );
        assert!(res.is_ok(), "macos CLI streaming send failed: {res:?}");
        assert_eq!(std::fs::read(&stdin_out).unwrap(), payload);
        let recorded = events.lock().unwrap().clone();
        assert_eq!(recorded.first(), Some(&(0, payload.len() as u64)));
        assert_eq!(
            recorded.last(),
            Some(&(payload.len() as u64, payload.len() as u64))
        );
        assert!(recorded.len() >= 4, "expected chunk progress: {recorded:?}");

        // 2. Zero-byte stall watchdog kills a wedged child promptly.
        let stall_stub = dir.join("stall-tailscale.sh");
        std::fs::write(&stall_stub, "#!/bin/sh\nexec sleep 30\n").unwrap();
        std::fs::set_permissions(&stall_stub, std::fs::Permissions::from_mode(0o755)).unwrap();

        let start = std::time::Instant::now();
        let stall_err = platform::macos_send_file_with_binary_full(
            stall_stub.to_str().unwrap(),
            "studio-mac",
            src.to_str().unwrap(),
            std::time::Duration::from_secs(30),
            std::time::Duration::from_millis(200),
            Some(std::time::Duration::from_secs(10)),
            None,
            None,
        )
        .expect_err("stalled CLI send must fail");
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "stall watchdog should kill child promptly, took {:?}",
            start.elapsed()
        );
        assert!(
            stall_err.to_ascii_lowercase().contains("stalled"),
            "{stall_err}"
        );

        // 3. Cancellation terminates a wedged child promptly.
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let trigger = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(100));
            cancel_bg.store(true, Ordering::Release);
        });
        let cancel_err = platform::macos_send_file_with_binary_full(
            stall_stub.to_str().unwrap(),
            "studio-mac",
            src.to_str().unwrap(),
            std::time::Duration::from_secs(30),
            std::time::Duration::from_secs(30),
            Some(std::time::Duration::from_secs(10)),
            Some(&cancel),
            None,
        )
        .expect_err("cancelled CLI send must fail");
        trigger.join().unwrap();
        assert!(
            cancel_err.to_ascii_lowercase().contains("cancelled"),
            "{cancel_err}"
        );

        // 4. Torn-read detection catches source file mutation mid-stream.
        let torn_src = dir.join("torn-cli.bin");
        std::fs::write(&torn_src, vec![0x77u8; 300 * 1024]).unwrap();
        let torn_mut = torn_src.clone();
        let did_mut = Arc::new(AtomicBool::new(false));
        let did_mut_cb = Arc::clone(&did_mut);
        let mutate_cb: SendProgressCallback = Arc::new(move |sent, _| {
            if sent > 0 && !did_mut_cb.swap(true, Ordering::SeqCst) {
                let mut f = std::fs::OpenOptions::new()
                    .append(true)
                    .open(&torn_mut)
                    .unwrap();
                std::io::Write::write_all(&mut f, b"TORN").unwrap();
            }
        });
        let torn_err = platform::macos_send_file_with_binary_full(
            ok_stub.to_str().unwrap(),
            "studio-mac",
            torn_src.to_str().unwrap(),
            std::time::Duration::from_secs(30),
            std::time::Duration::from_secs(10),
            Some(std::time::Duration::from_secs(10)),
            None,
            Some(mutate_cb),
        )
        .expect_err("mutating source during CLI send must fail");
        assert!(
            torn_err.contains("Source file modified during transfer"),
            "{torn_err}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Phase 1: once `rename` succeeded and the file is safely published on
    /// disk, a non-fatal `PostRenameSync` warning must STILL mark the file
    /// saved and proceed to `DELETE` / `PendingInboxAck` (never leaving the
    /// inbox entry unacknowledged).
    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn p1_post_rename_sync_warning_marks_saved_and_proceeds_to_delete_and_pending_ack() {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let _g = crate::receipts::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        crate::receipts::ReceiptStore::reset_for_tests();

        let dir = temp_test_dir("p1_post_rename_delete");
        let dst_dir = dir.join("dest");
        std::fs::create_dir_all(&dst_dir).unwrap();

        // 1. Async receive path: 0o300 allows create + rename while `sync_parent_dir`
        //    fails with EACCES -> PublishError::PostRenameSync.
        std::fs::set_permissions(&dst_dir, std::fs::Permissions::from_mode(0o300)).unwrap();

        let payload = b"post-rename-async-payload";
        let resp = format!(
            "HTTP/1.0 200 OK\r\nContent-Length: {}\r\n\r\n{}",
            payload.len(),
            std::str::from_utf8(payload).unwrap()
        );
        let delete_called = Arc::new(AtomicBool::new(false));
        let delete_called_clone = Arc::clone(&delete_called);
        let res = receive_http_stream_durable_async_with_landing(
            &dst_dir,
            "async-sync-warn.txt",
            Some("recv-pr-1".to_string()),
            Some("lid-pr-1".to_string()),
            std::time::Duration::from_secs(5),
            std::time::Duration::from_secs(10),
            resp.as_bytes(),
            move || async move {
                delete_called_clone.store(true, Ordering::SeqCst);
                Ok(())
            },
        )
        .await;
        std::fs::set_permissions(&dst_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        let saved_path = res.expect("PostRenameSync must succeed with warning and call DELETE");
        assert!(
            delete_called.load(Ordering::SeqCst),
            "DELETE must run after rename succeeded even when post-rename dir sync failed"
        );
        assert_eq!(std::fs::read(&saved_path).unwrap(), payload);
        let receipt = crate::receipts::ReceiptStore::snapshot_for_tests()
            .into_iter()
            .find(|r| r.receive_id.as_deref() == Some("recv-pr-1"))
            .expect("saved receipt must be recorded");
        assert_eq!(receipt.status, "saved");
        assert!(
            receipt
                .error
                .as_deref()
                .unwrap_or("")
                .contains("post-rename directory sync failed"),
            "expected post-rename sync warning on receipt: {:?}",
            receipt.error
        );

        // 2. Async receive path when BOTH post-rename dir sync AND DELETE fail:
        //    must still mark saved AND retain PendingInboxAck.
        std::fs::set_permissions(&dst_dir, std::fs::Permissions::from_mode(0o300)).unwrap();
        let res2 = receive_http_stream_durable_async_with_landing(
            &dst_dir,
            "async-sync-and-del-warn.txt",
            Some("recv-pr-2".to_string()),
            Some("lid-pr-2".to_string()),
            std::time::Duration::from_secs(5),
            std::time::Duration::from_secs(10),
            resp.as_bytes(),
            || async { Err("HTTP 500 inbox delete failed".to_string()) },
        )
        .await;
        std::fs::set_permissions(&dst_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        let saved_path2 = res2.expect("must still succeed and retain PendingInboxAck");
        assert_eq!(std::fs::read(&saved_path2).unwrap(), payload);
        assert!(
            crate::receipts::ReceiptStore::find_pending_inbox_ack(
                "async-sync-and-del-warn.txt",
                Some("lid-pr-2"),
            )
            .is_some(),
            "PendingInboxAck must be recorded when DELETE fails after PostRenameSync"
        );

        // 3. Sync CLI LocalAPI path (`cli_localapi_accept_durable_with`):
        //    when `run_publish` renames tmp -> dst and returns a post-rename
        //    sync error, it must still mark saved and invoke `run_delete`.
        let listing = br#"[{"Name":"cli-sync-warn.txt","Size":10}]"#.to_vec();
        let cli_delete_called = AtomicBool::new(false);
        let cli_saved = cli_localapi_accept_durable_with(
            "cli-sync-warn.txt",
            dst_dir.to_str().unwrap(),
            Some("recv-pr-3".to_string()),
            Some("lid-pr-3"),
            None,
            || Ok(listing),
            |_, f| {
                f.write_all(b"0123456789").unwrap();
                Ok(10)
            },
            |src, dst, _dir| {
                std::fs::rename(src, dst).unwrap();
                Err("post-rename directory sync failed: EACCES".to_string())
            },
            |_| {
                cli_delete_called.store(true, Ordering::SeqCst);
                Ok(())
            },
        )
        .expect("CLI LocalAPI PostRenameSync must mark saved and run DELETE");
        assert!(
            cli_delete_called.load(Ordering::SeqCst),
            "CLI DELETE must run after rename succeeded"
        );
        assert_eq!(std::fs::read(&cli_saved).unwrap(), b"0123456789");
        let cli_receipt = crate::receipts::ReceiptStore::snapshot_for_tests()
            .into_iter()
            .find(|r| r.receive_id.as_deref() == Some("recv-pr-3"))
            .expect("CLI saved receipt must be recorded");
        assert_eq!(cli_receipt.status, "saved");
        assert!(cli_receipt
            .error
            .as_deref()
            .unwrap_or("")
            .contains("post-rename directory sync failed"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn p1_windows_move_retry_backoff_schedule() {
        // 1. ERROR_SHARING_VIOLATION (32) retries up to 5 times with exact schedule.
        let mut sleeps = Vec::new();
        let mut attempts = 0usize;
        let err = retry_windows_move_with(
            || {
                attempts += 1;
                Err(std::io::Error::from_raw_os_error(32))
            },
            |ms| sleeps.push(ms),
        )
        .expect_err("persistent sharing violation must fail after 5 retries");
        assert_eq!(err.raw_os_error(), Some(32));
        assert_eq!(attempts, 6); // 1 initial + 5 retries
        assert_eq!(sleeps, vec![50, 100, 200, 400, 500]);

        // 2. ERROR_LOCK_VIOLATION (33) succeeds on attempt 3 after [50, 100] sleeps.
        let mut sleeps_lock = Vec::new();
        let mut lock_attempts = 0usize;
        retry_windows_move_with(
            || {
                lock_attempts += 1;
                if lock_attempts < 3 {
                    Err(std::io::Error::from_raw_os_error(33))
                } else {
                    Ok(())
                }
            },
            |ms| sleeps_lock.push(ms),
        )
        .expect("transient lock violation should recover on attempt 3");
        assert_eq!(lock_attempts, 3);
        assert_eq!(sleeps_lock, vec![50, 100]);

        // 3. Non-transient OS error (e.g. ERROR_ACCESS_DENIED = 5) does not retry.
        let mut sleeps_perm = Vec::new();
        let mut perm_attempts = 0usize;
        let perm_err = retry_windows_move_with(
            || {
                perm_attempts += 1;
                Err(std::io::Error::from_raw_os_error(5))
            },
            |ms| sleeps_perm.push(ms),
        )
        .expect_err("non-transient error must fail immediately");
        assert_eq!(perm_err.raw_os_error(), Some(5));
        assert_eq!(perm_attempts, 1);
        assert!(sleeps_perm.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn p1_eintr_retry_in_sync_socket_readers() {
        struct EintrReader<'a> {
            data: &'a [u8],
            pos: usize,
            calls: usize,
        }
        impl std::io::Read for EintrReader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.calls += 1;
                if self.calls % 2 == 1 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "simulated EINTR",
                    ));
                }
                if self.pos >= self.data.len() {
                    return Ok(0);
                }
                let take = (self.data.len() - self.pos).min(buf.len()).min(7);
                buf[..take].copy_from_slice(&self.data[self.pos..self.pos + take]);
                self.pos += take;
                Ok(take)
            }
        }

        // 1. read_bounded_sync recovers from repeated EINTR.
        let mut r1 = EintrReader {
            data: b"hello-eintr-resilient-world",
            pos: 0,
            calls: 0,
        };
        let out = read_bounded_sync(
            &mut r1,
            1024,
            std::time::Instant::now() + std::time::Duration::from_secs(5),
        )
        .expect("read_bounded_sync must retry on EINTR");
        assert_eq!(out, b"hello-eintr-resilient-world");

        // 2. read_http_download_sync_cancellable recovers from repeated EINTR.
        let raw_http = b"HTTP/1.0 200 OK\r\nContent-Length: 14\r\n\r\neintr-body-ok!";
        let mut r2 = EintrReader {
            data: raw_http,
            pos: 0,
            calls: 0,
        };
        let dir = temp_test_dir("p1_eintr_sync");
        let dest = dir.join("eintr.bin");
        let mut f = std::fs::File::create(&dest).unwrap();
        let written = read_http_download_sync_cancellable(&mut r2, &mut f, None)
            .expect("read_http_download_sync_cancellable must retry on EINTR");
        drop(f);
        assert_eq!(written, 14);
        assert_eq!(std::fs::read(&dest).unwrap(), b"eintr-body-ok!");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn p1_stall_watchdog_clock_guards_sleep_jumps() {
        let mut clock = StallWatchdogClock::new(std::time::Duration::from_millis(25));
        // Accumulate 40s of genuine idle time.
        for _ in 0..40 {
            clock.advance(std::time::Duration::from_secs(1), false);
        }
        assert_eq!(clock.idle_elapsed(), std::time::Duration::from_secs(40));
        assert_eq!(clock.wall_elapsed(), std::time::Duration::from_secs(40));

        // Simulate a 300s OS sleep/hibernation jump in a single tick.
        clock.advance(std::time::Duration::from_secs(300), false);
        assert_eq!(
            clock.idle_elapsed(),
            std::time::Duration::ZERO,
            "sleep/wake jump must reset idle liveness window instead of killing stream immediately"
        );
        assert!(
            clock.wall_elapsed() < std::time::Duration::from_secs(41),
            "sleep/wake jump must not inflate wall_elapsed by 300s: {:?}",
            clock.wall_elapsed()
        );

        // Subsequent genuine awake idle ticks still accumulate and trip a 60s stall.
        for _ in 0..60 {
            clock.advance(std::time::Duration::from_secs(1), false);
        }
        assert_eq!(clock.idle_elapsed(), std::time::Duration::from_secs(60));
    }

    #[test]
    fn p1_is_transient_taildrop_error_classification() {
        // Transient errors -> true
        for msg in [
            "File transfer stalled writing to Tailscale daemon (no progress for 60s)",
            "Timeout reading response from Tailscale daemon",
            "Tailscale daemon closed connection during file transfer (broken pipe)",
            "Failed to write file data: Connection reset by peer",
            "Tailscale API error (503): service unavailable",
            "Tailscale API error (502): bad gateway",
            "Tailscale API error (429): rate limited",
            "Truncated download: received 100 of 500 advertised bytes",
            "The process cannot access the file because it is being used by another process (sharing violation)",
            "open pipe: ERROR_PIPE_BUSY",
            "Failed to connect to Tailscale daemon: connection refused",
            "Tailscale is still starting — try again in a moment",
        ] {
            assert!(
                is_transient_taildrop_error(msg),
                "expected transient=true for: {msg}"
            );
        }

        // Permanent errors -> false
        for msg in [
            "File transfer cancelled (process terminated)",
            "Source file modified during transfer: '/tmp/a' changed",
            "Insufficient disk space in '/Volumes/USB': need 5000 bytes",
            "Insufficient disk space / filesystem limit: FAT32 does not support files larger than 4 GiB",
            "Access denied to the Tailscale socket. Run this once: sudo tailscale set --operator=$USER",
            "Tailscale API error (403): forbidden",
            "Tailscale API error (401): unauthorized",
            "Tailscale API error (404): not found",
            "Tailscale API error (400): bad peer",
            "Cannot send '/tmp/fifo': only regular files are supported",
            "Invalid Tailscale peer ID '../etc'",
            "Tailscale is signed out (NeedsLogin)",
            "Tailscale is stopped — start Tailscale to connect",
            "File 'x.txt' is not in the Tailscale inbox",
        ] {
            assert!(
                !is_transient_taildrop_error(msg),
                "expected transient=false for: {msg}"
            );
        }
    }
}
