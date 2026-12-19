//! Windows C# helper: installer, proven host/account capability and D/F/Z sink.
//! See agents/THIRD_PARTY.md for provenance and honest receive limitations.
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine as _;
use tokio::sync::OnceCell;
use tokio_util::sync::CancellationToken;

use super::agent::{
    self, AgentRecvOptions, AgentReply, AgentSpace, ExecChannel, ReplyReader, CLEANUP_WAIT,
    PLACE_MAX_WAIT, PLACE_WAIT,
};
use super::transfer::{stage_dir_name, CopySink, FileMeta};
use super::transport::SftpTransport;
use super::{BrowserError, ErrorKind, MAX_DEPTH, MAX_FIELD_BYTES, MAX_LISTING_ENTRIES};

pub const AGENT_CS: &str = include_str!("../../agents/agent.cs");
/// Pin of the ACTIVE successor payload (reviewed vendor divergence; the
/// upstream c95f1b7 bytes are preserved and pinned separately in
/// agents/agent.upstream-c95f1b7.cs). See agents/THIRD_PARTY.md.
pub const SOURCE_HASH: &str = "36eae89f5aab8a19";
/// Maximum Unix timestamp (seconds) representable in signed Win32 FILETIME
/// (`mtime * 10_000_000 + 116_444_736_000_000_000 <= i64::MAX`, also ≤ 15 digits
/// for `agent.cs:Number()`). Audit Bug #62.
const MAX_WINDOWS_MTIME: i64 = 910_692_730_085;

fn clamp_windows_mtime(mtime: i64) -> i64 {
    mtime.clamp(0, MAX_WINDOWS_MTIME)
}
const INSTALL_WAIT: Duration = Duration::from_secs(180);
const PS_QUERY_WAIT: Duration = Duration::from_secs(15);
/// Crisp attach / exec-open timeout for connecting to an installed Windows helper.
pub const CONNECT_WAIT: Duration = Duration::from_secs(5);
/// Crisp known-answer probe timeout for verifying an installed Windows helper.
pub const PROBE_WAIT: Duration = Duration::from_secs(5);
const IO_WAIT: Duration = Duration::from_secs(30);
const CACHE_TTL: Duration = Duration::from_secs(600);
const CACHE_CAP: usize = 128;

pub fn unavailable() -> BrowserError {
    BrowserError::unsupported("Windows helper is not proven for this host and account — browse and pull remain available; retry the probe or check PowerShell/exec permissions")
}

/// Only constructed after a known-answer execution. Invalidation revokes all
/// outstanding clones (including transports already opened by another call).
#[derive(Clone, Debug)]
pub struct WinAgent {
    exe: String,
    valid: Arc<AtomicBool>,
}
impl WinAgent {
    fn new(exe: String) -> Self {
        Self {
            exe,
            valid: Arc::new(AtomicBool::new(true)),
        }
    }
    pub fn proven(&self) -> bool {
        self.valid.load(Ordering::SeqCst)
    }
    fn revoke(&self) {
        self.valid.store(false, Ordering::SeqCst);
    }
    fn command(&self) -> Result<String, BrowserError> {
        if !self.proven() {
            return Err(unavailable());
        }
        validate_exe(&self.exe)?;
        Ok(format!("cmd /c \"{}\"", self.exe))
    }
    fn failure(&self, rc: Option<u32>, stderr: &str) -> BrowserError {
        if helper_missing(stderr) {
            self.revoke();
        }
        classify_failure(rc, stderr)
    }
}

pub fn helper_missing(stderr: &str) -> bool {
    let s = stderr.to_lowercase();
    s.contains("not recognized")
        || s.contains("cannot find the file")
        || s.contains("could not be found")
        || s.contains("command not found")
}
pub fn classify_failure(rc: Option<u32>, stderr: &str) -> BrowserError {
    let kind = if helper_missing(stderr) {
        ErrorKind::Unsupported
    } else {
        match rc {
            Some(17) => ErrorKind::Exists,
            Some(4) => ErrorKind::Notfound,
            Some(3 | 5) => ErrorKind::Denied,
            None => ErrorKind::Unreachable,
            _ => super::transport::classify_message(stderr),
        }
    };
    let mut e = agent::classify_agent_failure(rc, stderr);
    e.kind = kind;
    e
}

/// Fixed loader: UTF-16LE, never the login shell's quoting dialect.
pub fn win_ps(script: &str) -> String {
    let bytes: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    format!(
        "powershell -NoProfile -NonInteractive -InputFormat None -EncodedCommand {}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    )
}
fn ps_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// The sole path allowed in shell text: a validated, hash-bound installed exe.
/// Stricter than upstream WIN_PATH_RE: also refuse & ; ! ( ) to narrow both shells.
fn shell_path(path: &str) -> Result<(), BrowserError> {
    let b = path.as_bytes();
    if b.len() < 4
        || !b[0].is_ascii_alphabetic()
        || b[1] != b':'
        || b[2] != b'\\'
        || path
            .chars()
            .any(|c| c.is_control() || "\"<>|?*%$`&;!()".contains(c))
    {
        return Err(BrowserError::unsupported(
            "Windows helper cannot start from this account's local app path",
        ));
    }
    validate_absolute(path)
}
fn validate_exe(exe: &str) -> Result<(), BrowserError> {
    shell_path(exe)?;
    if !exe.ends_with(&format!("\\TailFiles\\agent-{SOURCE_HASH}.exe")) {
        return Err(unavailable());
    }
    Ok(())
}

fn check_name(name: &str) -> Result<(), BrowserError> {
    if let Some(why) = super::winnames::windows_name_problem(name) {
        return Err(BrowserError::new(
            ErrorKind::Denied,
            format!("{name:?}: {why}"),
        ));
    }
    Ok(())
}
/// Drive prefix is exempt from name checks; every remaining component is not.
/// Supports the SFTP /C:/ spelling and native C:\\ spelling, not UNC/device paths.
pub fn validate_absolute(path: &str) -> Result<(), BrowserError> {
    if path.len() > MAX_FIELD_BYTES {
        return Err(BrowserError::other("Windows path too long"));
    }
    let p = path.strip_prefix('/').unwrap_or(path);
    let b = p.as_bytes();
    if b.len() < 3 || !b[0].is_ascii_alphabetic() || b[1] != b':' || !matches!(b[2], b'/' | b'\\') {
        return Err(BrowserError::new(
            ErrorKind::Denied,
            "Windows helper requires an absolute drive path",
        ));
    }
    let rest = &p[3..];
    if rest.is_empty() {
        return Ok(());
    }
    for n in rest.split(['/', '\\']) {
        check_name(n)?;
    }
    Ok(())
}
fn validate_relative(rel: &str) -> Result<(), BrowserError> {
    if rel.len() > MAX_FIELD_BYTES || rel.split('/').count() > MAX_DEPTH {
        return Err(BrowserError::other(
            "Windows relative path exceeds protocol limits",
        ));
    }
    for n in rel.split('/') {
        check_name(n)?;
    }
    Ok(())
}
fn fields(verb: &str, args: &[&str]) -> Result<Vec<u8>, BrowserError> {
    let mut bytes = Vec::new();
    for f in std::iter::once(verb).chain(args.iter().copied()) {
        if f.len() > MAX_FIELD_BYTES || f.contains('\0') {
            return Err(BrowserError::other("invalid Windows helper field"));
        }
        bytes.extend_from_slice(f.as_bytes());
        bytes.push(0);
    }
    Ok(bytes)
}
fn timeout_error() -> BrowserError {
    BrowserError::new(
        ErrorKind::Unreachable,
        "Windows helper I/O timed out; no SFTP write fallback",
    )
}

/// Cap WHILE reading, and bound the ENTIRE open/write/EOF/read/exit operation.
async fn capture(
    t: &dyn SftpTransport,
    cmd: &str,
    input: &[u8],
    budget: Duration,
    cap: usize,
) -> Result<(Vec<u8>, Option<u32>, String), BrowserError> {
    let deadline = tokio::time::Instant::now() + budget;
    let mut ch = tokio::time::timeout_at(deadline, t.open_exec(cmd))
        .await
        .map_err(|_| timeout_error())??;
    let result = tokio::time::timeout_at(deadline, async {
        // Even a failed write must close stdin before waiting (PS InputFormat None).
        let write = ch.write_all(input).await;
        let eof = ch.close_stdin().await;
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            let n = ch.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            if n > cap.saturating_sub(out.len()) {
                return Err(BrowserError::other("Windows helper output exceeded cap"));
            }
            out.extend_from_slice(&buf[..n]);
        }
        let rc = ch.wait_exit(budget).await;
        let stderr = ch.stderr_tail();
        if let Err(e) = write.and(eof) {
            return Err(if rc == Some(0) {
                e
            } else {
                classify_failure(rc, &stderr)
            });
        }
        Ok((out, rc, stderr))
    })
    .await
    .unwrap_or_else(|_| Err(timeout_error()));
    if result.is_err() {
        // EOF failure must never suppress diagnostic collection. A process
        // that exited before write/EOF may only report 'not recognized' here.
        let rc = tokio::time::timeout(CLEANUP_WAIT, async {
            let _ = ch.close_stdin().await;
            ch.wait_exit(CLEANUP_WAIT).await
        })
        .await
        .ok()
        .flatten();
        let stderr = ch.stderr_tail();
        if helper_missing(&stderr) {
            return Err(classify_failure(rc, &stderr));
        }
    }
    result
}

fn compile_script_for(folder: &str, source_name: &str, hash: &str) -> String {
    // Source is exclusive and attempt-unique, while the final exe stays
    // source-hash-bound. An interrupted upload can leave an orphan source,
    // never poison subsequent retries or cause us to overwrite its name.
    format!("$ErrorActionPreference = 'Stop'; $ProgressPreference = 'SilentlyContinue'\n$d = {}; $h = '{hash}'\n$src = Join-Path $d {}\n$tmp = Join-Path $d ('agent-' + $h + '.' + $PID + '.exe')\ntry {{\nAdd-Type -OutputAssembly $tmp -OutputType ConsoleApplication -TypeDefinition ([IO.File]::ReadAllText($src))\ntry {{ Move-Item -LiteralPath $tmp -Destination (Join-Path $d ('agent-' + $h + '.exe')) }} catch {{ if (!(Test-Path -LiteralPath (Join-Path $d ('agent-' + $h + '.exe')) -PathType Leaf)) {{ throw }} }}\n}} finally {{\nRemove-Item -LiteralPath $tmp -ErrorAction SilentlyContinue\nRemove-Item -LiteralPath $src -ErrorAction SilentlyContinue\n}}\n'installed'\n", ps_quote(folder), ps_quote(source_name))
}
fn compile_script(folder: &str, source_name: &str) -> String {
    compile_script_for(folder, source_name, SOURCE_HASH)
}
async fn install_and_prove(t: &dyn SftpTransport) -> Result<WinAgent, BrowserError> {
    tokio::time::timeout(INSTALL_WAIT, async {
        let query = format!("[Console]::OutputEncoding = [Text.Encoding]::UTF8\n$d = [Environment]::GetFolderPath('LocalApplicationData'); $d\nTest-Path -LiteralPath (Join-Path $d 'TailFiles\\agent-{SOURCE_HASH}.exe')\n");
        let (out, rc, err) = capture(t, &win_ps(&query), b"", PS_QUERY_WAIT, 4096).await?;
        if rc != Some(0) { return Err(classify_failure(rc, &err)); }
        let text = String::from_utf8(out).map_err(|_| BrowserError::other("invalid Windows app folder output"))?;
        let clean = text.replace('\r', "");
        let lines: Vec<_> = clean.trim_end_matches('\n').split('\n').collect();
        if lines.len() != 2 || !matches!(lines[1], "True" | "False") { return Err(unavailable()); }
        let local = lines[0].trim_start_matches('\u{feff}');
        shell_path(local)?;
        let folder = format!("{}\\TailFiles", local.trim_end_matches('\\'));
        let exe = format!("{folder}\\agent-{SOURCE_HASH}.exe");
        validate_exe(&exe)?;
        if lines[1] != "True" {
            // The ONLY Windows SFTP write exception: installer source placement.
            let sftp_dir = format!("/{}", folder.replace('\\', "/"));
            match t.mkdir(&sftp_dir, 0o700).await {
                Ok(()) => (),
                Err(e) => {
                    if !t
                        .lstat(&sftp_dir)
                        .await?
                        .is_some_and(|n| n.is_dir && !n.is_symlink)
                    {
                        return Err(e);
                    }
                }
            }
            let source_name = format!("agent-{SOURCE_HASH}.{}.cs", super::transfer::new_stage_tag());
            let src = format!("{sftp_dir}/{source_name}");
            let mut writer = t.create_exclusive(&src, 0o600).await?;
            let write = writer.write_all(AGENT_CS.as_bytes()).await;
            let close = writer.close().await;
            write?; close?;
            let (out, rc, err) = capture(t, &win_ps(&compile_script(&folder, &source_name)), b"", INSTALL_WAIT, 4096).await?;
            if rc != Some(0) || !out.windows(9).any(|w| w == b"installed") { return Err(classify_failure(rc, &err)); }
        }
        // Test-Path/installed alone is NEVER capability proof, even for existing exe.
        let agent = WinAgent::new(exe);
        let basename = format!("agent-{SOURCE_HASH}.exe");
        let payload = fields("exists", &[&folder, "1", &basename])?;
        let (out, rc, err) = capture(t, &agent.command()?, &payload, PROBE_WAIT, 16).await?;
        if rc != Some(0) || out != b"1" { return Err(agent.failure(rc, &err)); }
        Ok(agent)
    }).await.map_err(|_| timeout_error())?
}

/// Crisp bounded attach probe (`PROBE_WAIT` = 5s) for an already-known Windows
/// helper executable path (e.g. fast reconnect verification).
#[allow(dead_code)]
pub async fn quick_attach_probe(
    t: &dyn SftpTransport,
    exe: &str,
) -> Result<WinAgent, BrowserError> {
    validate_exe(exe)?;
    let suffix = format!("\\agent-{SOURCE_HASH}.exe");
    let folder = exe.strip_suffix(&suffix).ok_or_else(unavailable)?;
    let agent = WinAgent::new(exe.to_string());
    let basename = format!("agent-{SOURCE_HASH}.exe");
    let payload = fields("exists", &[folder, "1", &basename])?;
    let (out, rc, err) = capture(t, &agent.command()?, &payload, PROBE_WAIT, 16).await?;
    if rc != Some(0) || out != b"1" {
        return Err(agent.failure(rc, &err));
    }
    Ok(agent)
}

type CacheCell = Arc<OnceCell<Option<WinAgent>>>;
struct CacheEntry {
    at: Instant,
    active: Arc<AtomicBool>,
    cell: CacheCell,
}
#[derive(Default)]
pub struct WinAgentCache {
    inner: Mutex<HashMap<String, CacheEntry>>,
}
impl WinAgentCache {
    fn key(host: &str, user: &str) -> String {
        format!("{host}\0{user}")
    }
    pub fn get(&self, host: &str, user: &str) -> Option<WinAgent> {
        let map = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let e = map.get(&Self::key(host, user))?;
        if e.at.elapsed() > CACHE_TTL || !e.active.load(Ordering::SeqCst) {
            return None;
        }
        e.cell.get()?.as_ref().filter(|a| a.proven()).cloned()
    }
    pub async fn get_or_probe(
        &self,
        host: &str,
        user: &str,
        t: &dyn SftpTransport,
    ) -> Option<WinAgent> {
        let key = Self::key(host, user);
        let (cell, active) = {
            let mut map = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            map.retain(|_, e| {
                e.at.elapsed() <= CACHE_TTL
                    && !e
                        .cell
                        .get()
                        .is_some_and(|a| a.as_ref().is_some_and(|a| !a.proven()))
            });
            if let Some(e) = map.get(&key) {
                (e.cell.clone(), e.active.clone())
            } else {
                if map.len() >= CACHE_CAP {
                    // Fail closed instead of evicting a live single-flight and duplicating installs.
                    return None;
                }
                let cell = Arc::new(OnceCell::new());
                let active = Arc::new(AtomicBool::new(true));
                map.insert(
                    key.clone(),
                    CacheEntry {
                        at: Instant::now(),
                        active: active.clone(),
                        cell: cell.clone(),
                    },
                );
                (cell, active)
            }
        };
        let value = cell
            .get_or_init(|| async {
                match install_and_prove(t).await {
                    Ok(a) => Some(a),
                    Err(e) => {
                        log::info!("Windows helper unproven on {host} for {user}: {e}");
                        None
                    }
                }
            })
            .await;
        // Holistic #15: evict completed failed probes immediately so transient
        // errors do not pin writes disabled for CACHE_TTL (10 min), while still
        // preserving single-flighting across concurrent callers.
        if value.is_none() {
            let mut map = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            if map.get(&key).is_some_and(|e| Arc::ptr_eq(&e.cell, &cell)) {
                map.remove(&key);
            }
            return None;
        }
        if !active.load(Ordering::SeqCst) {
            if let Some(a) = value {
                a.revoke();
            }
            return None;
        }
        value.as_ref().filter(|a| a.proven()).cloned()
    }
    pub fn invalidate_host(&self, host: &str) {
        let mut map = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        map.retain(|key, e| {
            if !key.starts_with(&format!("{host}\0")) {
                return true;
            }
            e.active.store(false, Ordering::SeqCst);
            if let Some(Some(a)) = e.cell.get() {
                a.revoke();
            }
            false
        });
    }
}

fn require(t: &dyn SftpTransport) -> Result<WinAgent, BrowserError> {
    t.win_agent().filter(|a| a.proven()).ok_or_else(unavailable)
}
async fn verb(
    t: &dyn SftpTransport,
    verb: &str,
    args: &[&str],
    budget: Duration,
) -> Result<Vec<u8>, BrowserError> {
    let a = require(t)?;
    let captured = capture(
        t,
        &a.command()?,
        &fields(verb, args)?,
        budget,
        MAX_LISTING_ENTRIES,
    )
    .await;
    let (out, rc, err) = match captured {
        Ok(value) => value,
        Err(e) => {
            if helper_missing(&e.message) {
                a.revoke();
            }
            return Err(e);
        }
    };
    if rc != Some(0) {
        return Err(a.failure(rc, &err));
    }
    Ok(out)
}
pub async fn exists(
    t: &dyn SftpTransport,
    dir: &str,
    names: &[String],
) -> Result<Vec<String>, BrowserError> {
    validate_absolute(dir)?;
    for n in names {
        check_name(n)?;
    }
    let count = names.len().to_string();
    let mut args = vec![dir, count.as_str()];
    args.extend(names.iter().map(String::as_str));
    let out = verb(t, "exists", &args, IO_WAIT).await?;
    if out.len() != names.len() || !out.iter().all(|b| matches!(b, b'0' | b'1')) {
        return Err(BrowserError::other("invalid Windows exists reply"));
    }
    Ok(names
        .iter()
        .zip(out)
        .filter(|(_, b)| *b == b'1')
        .map(|(n, _)| n.clone())
        .collect())
}
pub async fn rename(
    t: &dyn SftpTransport,
    dir: &str,
    old: &str,
    new: &str,
) -> Result<(), BrowserError> {
    validate_absolute(dir)?;
    check_name(old)?;
    check_name(new)?;
    verb(t, "rename", &[dir, old, new], IO_WAIT)
        .await
        .map(|_| ())
}
pub async fn delete(t: &dyn SftpTransport, paths: &[String]) -> Result<(), BrowserError> {
    for p in paths {
        validate_absolute(p)?;
    }
    let count = paths.len().to_string();
    let mut args = vec![count.as_str()];
    args.extend(paths.iter().map(String::as_str));
    verb(t, "delete", &args, PLACE_WAIT).await.map(|_| ())
}

/// v2: query available and total bytes on the Windows volume containing `dir`
/// through `agent.cs`'s `space` verb.
#[allow(dead_code)]
pub async fn win_agent_space_info(
    t: &dyn SftpTransport,
    dir: &str,
) -> Result<AgentSpace, BrowserError> {
    validate_absolute(dir)?;
    let out = verb(t, "space", &[dir], PROBE_WAIT).await?;
    agent::parse_space_reply(&out)
}

/// v2: query available bytes on the Windows volume containing `dir` through
/// `agent.cs`'s `space` verb (pre-flight helper for Wave 2 `p2-engine`).
#[allow(dead_code)]
pub async fn win_agent_free_space(t: &dyn SftpTransport, dir: &str) -> Result<u64, BrowserError> {
    Ok(win_agent_space_info(t, dir).await?.available_bytes)
}
pub async fn mkdir(t: &dyn SftpTransport, dir: &str, name: &str) -> Result<(), BrowserError> {
    check_name(name)?;
    let mtime = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .ok_or_else(|| BrowserError::other("current time is outside Windows helper range"))?;
    let mut sink = WinAgentSink::open(t, dir, &super::transfer::new_stage_tag(), false).await?;
    let result = async {
        sink.dir_begin(name, 0o755, mtime).await?;
        sink.dir_end().await?;
        let (conflicts, errors) = sink.place(&[name.to_string()], false).await?;
        if !conflicts.is_empty() {
            return Err(BrowserError::exists(conflicts, dir, false));
        }
        if !errors.is_empty() {
            return Err(BrowserError::other(
                "Windows helper could not create folder",
            ));
        }
        Ok(())
    }
    .await;
    let cleanup = sink.remove().await;
    result.and(cleanup)
}

pub struct WinAgentSink {
    ch: Box<dyn ExecChannel>,
    agent: WinAgent,
    opts: AgentRecvOptions,
    placed: bool,
    /// Set once `wait_exit` has returned `Some(_)` so `remove()` does not
    /// re-wait unnecessarily without conflating early exit with `placed`.
    exited: bool,
    /// Finding #8: v1 `agent.cs` commits completed files/dirs incrementally
    /// during streaming, so once any `D` or `F` record is transmitted, the
    /// destination may have changed even if a later item fails or cancels.
    /// In v2 resumable mode, placement only begins at `Z`.
    mutated: bool,
    /// Audit Bug #4: true while `write_all` is in flight so mid-frame
    /// cancellation closes stdin for EOF cleanup instead of injecting `'X'`
    /// into an incomplete `D`/`F` record or 1-byte file payload.
    mid_frame: bool,
    stdin_closed: bool,
    paths: HashMap<String, String>,
    records: HashSet<String>,
    remaining: Option<u64>,
    cancel: CancellationToken,
    io_wait: Duration,
    place_wait: Duration,
    last_progress_bytes: u64,
    acked_files: Vec<String>,
    nacked_files: Vec<(String, String)>,
}
impl WinAgentSink {
    pub async fn open(
        t: &dyn SftpTransport,
        dir: &str,
        tag: &str,
        replace: bool,
    ) -> Result<Self, BrowserError> {
        Self::open_with_cancel(t, dir, tag, replace, CancellationToken::new()).await
    }
    pub async fn open_with_cancel(
        t: &dyn SftpTransport,
        dir: &str,
        tag: &str,
        replace: bool,
        cancel: CancellationToken,
    ) -> Result<Self, BrowserError> {
        Self::open_v2(t, dir, tag, replace, AgentRecvOptions::default(), cancel).await
    }
    /// Opt-in Agent Protocol v2 constructor for `WinAgentSink` supporting
    /// resumable staging, offset-resume `R`, end-to-end SHA-256 `H`,
    /// heartbeats `P`, and per-file `O`/`N` ACKs/NACKs.
    #[allow(dead_code)]
    pub async fn open_v2(
        t: &dyn SftpTransport,
        dir: &str,
        tag: &str,
        replace: bool,
        opts: AgentRecvOptions,
        cancel: CancellationToken,
    ) -> Result<Self, BrowserError> {
        let agent = require(t)?;
        validate_absolute(dir)?;
        let cmd = agent.command()?;
        let ch = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return Err(BrowserError::other("Cancelled").with_destination_changed(false));
            }
            res = tokio::time::timeout(CONNECT_WAIT, t.open_exec(&cmd)) => {
                res.map_err(|_| timeout_error())??
            }
        };
        Self::start_v2_with_timeouts(
            ch,
            agent,
            dir,
            tag,
            replace,
            opts,
            cancel,
            IO_WAIT,
            PLACE_MAX_WAIT,
        )
        .await
    }
    #[cfg_attr(not(test), allow(dead_code))]
    async fn start(
        ch: Box<dyn ExecChannel>,
        agent: WinAgent,
        dir: &str,
        tag: &str,
        replace: bool,
    ) -> Result<Self, BrowserError> {
        Self::start_with_cancel(ch, agent, dir, tag, replace, CancellationToken::new()).await
    }
    #[cfg_attr(not(test), allow(dead_code))]
    async fn start_with_cancel(
        ch: Box<dyn ExecChannel>,
        agent: WinAgent,
        dir: &str,
        tag: &str,
        replace: bool,
        cancel: CancellationToken,
    ) -> Result<Self, BrowserError> {
        Self::start_v2_with_timeouts(
            ch,
            agent,
            dir,
            tag,
            replace,
            AgentRecvOptions::default(),
            cancel,
            IO_WAIT,
            PLACE_MAX_WAIT,
        )
        .await
    }
    #[allow(clippy::too_many_arguments)]
    async fn start_v2_with_timeouts(
        ch: Box<dyn ExecChannel>,
        agent: WinAgent,
        dir: &str,
        tag: &str,
        replace: bool,
        opts: AgentRecvOptions,
        cancel: CancellationToken,
        io_wait: Duration,
        place_wait: Duration,
    ) -> Result<Self, BrowserError> {
        validate_absolute(dir)?;
        if tag.len() != 16
            || !tag
                .bytes()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        {
            return Err(BrowserError::other("invalid Windows temp tag"));
        }
        let mode = agent::recv_mode_field(replace, &opts)?;
        let mut sink = Self {
            ch,
            agent,
            opts,
            placed: false,
            exited: false,
            mutated: false,
            mid_frame: false,
            stdin_closed: false,
            paths: HashMap::new(),
            records: HashSet::new(),
            remaining: None,
            cancel,
            io_wait,
            place_wait,
            last_progress_bytes: 0,
            acked_files: Vec::new(),
            nacked_files: Vec::new(),
        };
        let input = fields("recv", &[dir, &stage_dir_name(tag), &mode])?;
        if let Err(mut e) = sink.write(&input).await {
            // Audit Bug #39: mirror transfer/mod.rs cleanup failure handling —
            // propagate destination_changed(true) and cleanup detail if remove()
            // fails or times out.
            if let Err(cleanup) = sink.remove().await {
                e.destination_changed = Some(true);
                if !e.message.contains("cleanup") && !e.message.contains("retained") {
                    e.message = format!("{} (staging cleanup incomplete: {})", e.message, cleanup);
                }
            }
            return Err(e);
        }
        Ok(sink)
    }

    /// v2: send an `M` runtime option record on an open Windows `recv` stream.
    #[allow(dead_code)]
    pub async fn send_mode_option(&mut self, option: &str) -> Result<(), BrowserError> {
        if self.remaining.is_some() {
            return Err(BrowserError::other("unfinished Windows file payload"));
        }
        let rec = agent::m_record(option)?;
        self.write(&rec).await
    }

    /// v2: begin resuming a staged Windows file at byte `offset` with expected
    /// SHA-256 `prefix_sha256` over `[0..offset)`.
    #[allow(dead_code)]
    pub async fn file_resume_begin(
        &mut self,
        rel: &str,
        meta: &FileMeta,
        offset: u64,
        prefix_sha256: &str,
    ) -> Result<(), BrowserError> {
        if self.cancel.is_cancelled() {
            return Err(self.cancel_and_settle().await);
        }
        self.admit(rel)?;
        if meta.size > 999_999_999_999_999 || offset > meta.size {
            return Err(BrowserError::other(
                "Windows resume bounds exceed protocol limits",
            ));
        }
        let remaining = meta.size - offset;
        let mtime = clamp_windows_mtime(meta.mtime);
        let rec = agent::r_record(rel, meta.mode, mtime, offset, remaining, prefix_sha256)?;
        if self.opts.resumable_txid.is_none() {
            self.mutated = true;
        }
        self.remaining = Some(remaining);
        self.write(&rec).await
    }

    /// v2: send trailing `H <sha256_hex>\0` checksum verification frame after
    /// `file_end`. When `opts.stream_acks` is enabled, awaits the helper's
    /// inline `O`/`N` ACK/NACK frame before returning.
    #[allow(dead_code)]
    pub async fn file_verify_sha256(&mut self, sha256_hex: &str) -> Result<(), BrowserError> {
        if self.remaining.is_some() {
            return Err(BrowserError::other("unfinished Windows file payload"));
        }
        let rec = agent::h_record(sha256_hex)?;
        self.write(&rec).await?;
        if self.opts.stream_acks {
            let mut reader = ReplyReader::new();
            let cancel = self.cancel.clone();
            let io_wait = self.io_wait;
            loop {
                let next = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        return Err(self.cancel_and_settle().await);
                    }
                    r = tokio::time::timeout(io_wait, reader.next(self.ch.as_mut())) => {
                        match r {
                            Ok(inner) => inner?,
                            Err(_) => return Err(timeout_error()),
                        }
                    }
                };
                match next {
                    Some(AgentReply::Progress(b)) => {
                        self.last_progress_bytes = b;
                    }
                    Some(AgentReply::FileOk(rel)) => {
                        self.acked_files.push(rel);
                        break;
                    }
                    Some(AgentReply::FileNack(rel, msg)) => {
                        self.nacked_files.push((rel.clone(), msg.clone()));
                        let _ = self.eof().await;
                        let rc = self.ch.wait_exit(CLEANUP_WAIT).await;
                        if rc.is_some() {
                            self.exited = true;
                        }
                        let stderr = self.ch.stderr_tail();
                        let mut err = if rc.is_some_and(|c| c != 0) || !stderr.trim().is_empty() {
                            self.agent.failure(rc, &stderr)
                        } else {
                            BrowserError::other(format!("{rel}: {msg}"))
                                .with_agent_rc(agent::AGENT_RC_CHECKSUM_MISMATCH)
                        };
                        if err.agent_rc.is_none() {
                            err = err.with_agent_rc(agent::AGENT_RC_CHECKSUM_MISMATCH);
                        }
                        return Err(err);
                    }
                    None => {
                        let _ = self.eof().await;
                        let rc = self.ch.wait_exit(CLEANUP_WAIT).await;
                        if rc.is_some() {
                            self.exited = true;
                        }
                        return Err(self.agent.failure(rc, &self.ch.stderr_tail()));
                    }
                    Some(other) => {
                        return Err(BrowserError::other(format!(
                            "unexpected Windows helper reply while awaiting file ACK: {other:?}"
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    /// v2: explicitly cancel the transfer (sends `X` on a clean record boundary
    /// + closes stdin + waits exit) so a resumable stage is cleanly deleted.
    #[allow(dead_code)]
    pub async fn cancel_explicit(&mut self) -> Result<(), BrowserError> {
        if !self.stdin_closed && !self.mid_frame && self.remaining.is_none() {
            let _ = tokio::time::timeout(Duration::from_secs(2), self.ch.write_all(b"X")).await;
        }
        let eof = self.eof().await;
        if !(self.placed || self.exited) {
            let rc = self.ch.wait_exit(CLEANUP_WAIT).await;
            if rc.is_some() {
                self.exited = true;
            }
        }
        eof
    }

    /// v2: close stdin WITHOUT sending `X` and wait bounded for the helper to
    /// flush open handles and exit while preserving a resumable stage.
    #[allow(dead_code)]
    pub async fn disconnect_preserve_stage(&mut self) -> Result<(), BrowserError> {
        let eof = self.eof().await;
        if !(self.placed || self.exited) {
            let rc = self.ch.wait_exit(CLEANUP_WAIT).await;
            if rc.is_some() {
                self.exited = true;
            }
        }
        eof
    }

    #[allow(dead_code)]
    pub fn last_progress_bytes(&self) -> u64 {
        self.last_progress_bytes
    }

    #[allow(dead_code)]
    pub fn acked_files(&self) -> &[String] {
        &self.acked_files
    }

    #[allow(dead_code)]
    pub fn nacked_files(&self) -> &[(String, String)] {
        &self.nacked_files
    }
    /// Holistic Finding #6 (Option A) & Audit Bug #4: cancel cooperatively on
    /// a clean record boundary (`!mid_frame && remaining.is_none()`) by sending
    /// `X` + closing stdin; otherwise only close stdin for EOF cleanup so `'X'`
    /// can never be injected into an in-flight `D`/`F` record or payload.
    async fn cancel_and_settle(&mut self) -> BrowserError {
        if !self.stdin_closed && !self.mid_frame && self.remaining.is_none() {
            let _ = tokio::time::timeout(Duration::from_secs(2), self.ch.write_all(b"X")).await;
        }
        let _ = self.eof().await;
        let rc = self.ch.wait_exit(CLEANUP_WAIT).await;
        if rc.is_some() {
            self.exited = true;
        }
        let changed = self.may_have_changed_destination();
        match rc {
            Some(3) | Some(0) => BrowserError::other("Cancelled").with_destination_changed(changed),
            Some(code) => {
                let stderr = self.ch.stderr_tail();
                // EOF mid-frame or mid-payload surfaces rc 2 ("short input")
                // after `catch` cleaned all open temp handles cleanly.
                if (self.mid_frame || self.remaining.is_some())
                    && code == 2
                    && stderr.trim() == "short input"
                {
                    BrowserError::other("Cancelled").with_destination_changed(changed)
                } else {
                    let fail = self.agent.failure(Some(code), &stderr);
                    BrowserError::new(fail.kind, format!("Cancelled ({})", fail.message))
                        .with_destination_changed(true)
                }
            }
            None => BrowserError::new(
                ErrorKind::Unreachable,
                format!(
                    "Cancelled (Windows copy helper did not exit within {}s of cancellation; unfinished temp items may remain)",
                    CLEANUP_WAIT.as_secs()
                ),
            )
            .with_destination_changed(true),
        }
    }
    async fn write(&mut self, bytes: &[u8]) -> Result<(), BrowserError> {
        if self.cancel.is_cancelled() {
            return Err(self.cancel_and_settle().await);
        }
        let cancel = self.cancel.clone();
        let io_wait = self.io_wait;
        self.mid_frame = true;
        let res = tokio::select! {
            biased;
            _ = cancel.cancelled() => None,
            r = tokio::time::timeout(io_wait, self.ch.write_all(bytes)) => {
                Some(r)
            }
        };
        match res {
            Some(Ok(Ok(()))) => {
                self.mid_frame = false;
                Ok(())
            }
            Some(Ok(Err(orig))) => {
                // Audit Bug #34: close stdin and collect bounded helper exit
                // status + stderr so early bails (Denied / Unsupported / case
                // clash / disk full) are not lost behind generic write/EPIPE.
                let _ = self.eof().await;
                let rc = self.ch.wait_exit(CLEANUP_WAIT).await;
                if rc.is_some() {
                    self.exited = true;
                }
                let stderr = self.ch.stderr_tail();
                let mut err = if rc.is_some_and(|c| c != 0) || !stderr.trim().is_empty() {
                    self.agent.failure(rc, &stderr)
                } else {
                    orig
                };
                if self.may_have_changed_destination() {
                    err = err.with_destination_changed(true);
                }
                Err(err)
            }
            Some(Err(_)) => {
                Err(timeout_error().with_destination_changed(self.may_have_changed_destination()))
            }
            None => Err(self.cancel_and_settle().await),
        }
    }
    fn admit(&mut self, rel: &str) -> Result<(), BrowserError> {
        validate_relative(rel)?;
        if self.remaining.is_some() {
            return Err(BrowserError::other("unfinished Windows file payload"));
        }
        if self.records.len() >= MAX_LISTING_ENTRIES {
            return Err(BrowserError::other("too many Windows stream entries"));
        }
        let mut path = String::new();
        for n in rel.split('/') {
            if !path.is_empty() {
                path.push('/');
            }
            path.push_str(n);
            let folded = path.to_uppercase();
            if self.paths.get(&folded).is_some_and(|p| p != &path) {
                return Err(BrowserError::new(
                    ErrorKind::Denied,
                    format!("Windows case clash in {rel}"),
                ));
            }
            if self.paths.len() >= MAX_LISTING_ENTRIES && !self.paths.contains_key(&folded) {
                return Err(BrowserError::other("too many Windows path components"));
            }
            self.paths.insert(folded, path.clone());
        }
        if !self.records.insert(rel.to_owned()) {
            return Err(BrowserError::other("duplicate Windows stream record"));
        }
        Ok(())
    }
    async fn eof(&mut self) -> Result<(), BrowserError> {
        if !self.stdin_closed {
            self.stdin_closed = true;
            tokio::time::timeout(CLEANUP_WAIT, self.ch.close_stdin())
                .await
                .map_err(|_| timeout_error())??;
        }
        Ok(())
    }
}
#[async_trait]
impl CopySink for WinAgentSink {
    async fn dir_begin(&mut self, rel: &str, mode: u32, mtime: i64) -> Result<(), BrowserError> {
        if self.cancel.is_cancelled() {
            return Err(self.cancel_and_settle().await);
        }
        self.admit(rel)?;
        let mtime = clamp_windows_mtime(mtime);
        let rec = agent::d_record(rel, mode & 0o777, mtime)?;
        if self.opts.resumable_txid.is_none() {
            self.mutated = true;
        }
        self.write(&rec).await
    }
    async fn dir_end(&mut self) -> Result<(), BrowserError> {
        Ok(())
    }
    async fn file_begin(&mut self, rel: &str, meta: &FileMeta) -> Result<(), BrowserError> {
        if self.cancel.is_cancelled() {
            return Err(self.cancel_and_settle().await);
        }
        self.admit(rel)?;
        if meta.size > 999_999_999_999_999 {
            return Err(BrowserError::other(
                "Windows numeric field exceeds protocol limits",
            ));
        }
        let mtime = clamp_windows_mtime(meta.mtime);
        let rec = agent::f_record(rel, meta.mode, mtime, meta.size)?;
        if self.opts.resumable_txid.is_none() {
            self.mutated = true;
        }
        // Audit Bug #4: set `remaining` BEFORE transmitting the `F` header so
        // mid-write cancellation never injects `'X'` as a 1-byte file payload.
        self.remaining = Some(meta.size);
        self.write(&rec).await
    }
    async fn file_chunk(&mut self, data: &[u8]) -> Result<(), BrowserError> {
        if self.cancel.is_cancelled() {
            return Err(self.cancel_and_settle().await);
        }
        let left = self
            .remaining
            .ok_or_else(|| BrowserError::other("Windows file header missing"))?;
        if data.len() as u64 > left {
            return Err(BrowserError::other(
                "Windows file payload longer than declared",
            ));
        }
        self.write(data).await?;
        self.remaining = Some(left - data.len() as u64);
        Ok(())
    }
    async fn file_end(&mut self, _mode: u32, _mtime: i64) -> Result<(), BrowserError> {
        if self.remaining != Some(0) {
            return Err(BrowserError::other("short Windows file payload"));
        }
        self.remaining = None;
        Ok(())
    }
    async fn symlink(&mut self, rel: &str, _target: &str) -> Result<bool, BrowserError> {
        validate_relative(rel)?;
        Ok(false) // upstream C# has no L verb; walker counts skip.
    }
    fn may_have_changed_destination(&self) -> bool {
        self.mutated || self.placed
    }
    async fn place_selective(
        &mut self,
        _names: &[String],
        _replace: bool,
        _replace_allow: Option<&[String]>,
        cancel: &CancellationToken,
    ) -> Result<(Vec<String>, Vec<(String, String)>), BrowserError> {
        if self.remaining.is_some() {
            return Err(BrowserError::other("unfinished Windows file payload"));
        }
        // Holistic Finding #6 (Option A): check cancellation BEFORE writing `Z`
        // so `agent.cs` receives `X` instead of `Z`, aborts all pending `Finish`
        // directory placements, and cleans `temps` cleanly.
        if cancel.is_cancelled() || self.cancel.is_cancelled() {
            return Err(self.cancel_and_settle().await);
        }
        let sink_cancel = self.cancel.clone();
        let io_wait = self.io_wait;
        let deadline = tokio::time::Instant::now() + self.place_wait;
        self.mutated = true;
        self.write(b"Z").await?;
        self.eof().await?;
        let mut reader = ReplyReader::new();
        let mut errors = Vec::new();
        let result = async {
            let mut conflicts = Vec::new();
            let mut done = false;
            loop {
                let now = tokio::time::Instant::now();
                if now >= deadline {
                    return Err(timeout_error().with_destination_changed(true));
                }
                let step_wait = std::cmp::min(io_wait, deadline - now);
                let step = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => None,
                    _ = sink_cancel.cancelled() => None,
                    r = tokio::time::timeout(step_wait, reader.next(self.ch.as_mut())) => {
                        match r {
                            Ok(inner) => Some(inner?),
                            Err(_) => return Err(timeout_error().with_destination_changed(true)),
                        }
                    }
                };
                let Some(reply_opt) = step else {
                    return Err(self.cancel_and_settle().await);
                };
                let Some(reply) = reply_opt else {
                    break;
                };
                match reply {
                    AgentReply::Progress(bytes) => {
                        self.last_progress_bytes = bytes;
                    }
                    AgentReply::FileOk(rel) => {
                        self.acked_files.push(rel);
                    }
                    AgentReply::FileNack(rel, msg) => {
                        self.nacked_files.push((rel.clone(), msg.clone()));
                        errors.push((rel, msg));
                    }
                    AgentReply::Conflict(p) => conflicts.push(p),
                    AgentReply::Error(p) => {
                        errors.push((p, "Windows helper placement failed".to_owned()))
                    }
                    AgentReply::Cancelled => {
                        return Err(self.cancel_and_settle().await);
                    }
                    AgentReply::Done => {
                        done = true;
                        break;
                    }
                }
            }
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            let rc = self.ch.wait_exit(rem.max(Duration::from_secs(1))).await;
            if !done || rc != Some(0) {
                return Err(self.agent.failure(rc, &self.ch.stderr_tail()));
            }
            self.placed = true;
            Ok(conflicts)
        }
        .await;
        let conflicts =
            result.map_err(|err| crate::browser::transfer::with_placement_errors(err, &errors))?;
        Ok((conflicts, errors))
    }
    async fn remove(&mut self) -> Result<(), BrowserError> {
        // EOF cleanup ONLY (plus explicit `X` on resumable user cancel).
        // Never delete a temporary path by client-known name.
        tokio::time::timeout(CLEANUP_WAIT, async {
            if self.opts.resumable_txid.is_some()
                && !self.placed
                && !self.stdin_closed
                && self.cancel.is_cancelled()
                && !self.mid_frame
                && self.remaining.is_none()
            {
                let _ = tokio::time::timeout(Duration::from_secs(2), self.ch.write_all(b"X")).await;
            }
            let eof = self.eof().await;
            if !(self.placed || self.exited) || eof.is_err() {
                let rc = self.ch.wait_exit(CLEANUP_WAIT).await;
                if helper_missing(&self.ch.stderr_tail()) {
                    self.agent.revoke();
                }
                if rc.is_none() {
                    return Err(timeout_error());
                }
                self.exited = true;
            }
            eof
        })
        .await
        .map_err(|_| timeout_error())?
    }
}

#[cfg(test)]
mod tests;
