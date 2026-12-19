//! M2b: the POSIX exec-agent lane (report §7.4 "M2 exec agents" column).
//!
//! On POSIX remotes that can exec `perl` (probed ONCE per host/account and
//! cached in `AgentCapCache`), copies place through the vendored MIT Perl
//! agent (`src-tauri/agents/agent.pl`, provenance + sha256 pins in
//! `src-tauri/agents/THIRD_PARTY.md`) over an SSH exec channel instead of
//! the SFTP placement tiers. What this buys (the v1 ceilings it removes):
//!
//!   - ATOMIC no-replace placement independent of server SFTP extensions:
//!     the agent renames through two held dir-fds with renameat2
//!     RENAME_NOREPLACE (Linux) / renameatx_np RENAME_EXCL (macOS), failing
//!     CLOSED on filesystems without an atomic primitive. The
//!     hardlink@openssh.com tier only exists where advertised, and
//!     check-then-rename has the documented TOCTOU window — with the agent,
//!     a name that appears AFTER the listing is still refused (the rename
//!     itself is the check).
//!   - HANDLE-BOUND stage cleanup on every exit path: the agent holds its
//!     stage dir-fd from creation to removal and deletes through that handle
//!     only (`drop_stage` = empty via held handles + dev/ino-matched rmdir),
//!     triggered by finish, failure, stdin EOF, SIGPIPE, HUP or TERM. Our
//!     side NEVER removes anything remote by name — cleanup ordering mirrors
//!     the plugin (bin/tailfiles:2318-2349): close the agent's stdin FIRST,
//!     wait bounded, the agent self-cleans on EOF.
//!   - PHYSICAL delete re-check (`agent_delete`): the vendored POSIX delete
//!     script re-resolves every target's parent with `cd -P` at delete time
//!     and re-runs the home guard against the PHYSICAL spelling, closing the
//!     "path changed between confirm and delete" class.
//!
//! Hosts where the probe says no-perl / no-exec keep the CURRENT SFTP tiers
//! UNCHANGED (`RemoteSink`); tier selection lives in `transfer::run_copy`
//! and never silently downgrades — the SFTP tiers ARE the documented
//! fallback, with their ceilings documented in remote_side.rs.
//!
//! Wire protocol (report §1.4, plugin-exact):
//!   remote command = the FIXED `AGENT_CMD` string below; stdin =
//!   "<byte length of AGENT_PL>\n" + AGENT_PL + NUL-terminated fields, the
//!   first field being the verb. For `recv`: dst_dir, stage_name,
//!   "replace"|"keep"; then stream records `D rel\0 mode\0 mtime\0`,
//!   `F rel\0 mode\0 mtime\0 size\0` + exactly `size` raw bytes,
//!   `L rel\0 target\0`, terminated by a single `Z` byte. After `Z` the
//!   agent places, drops its stage and replies `C rel\0` (conflict),
//!   `E rel\0` (error) records and a final `Z`. Bail paths print to stderr
//!   and exit non-zero AFTER removing the stage through held handles.
//!   Paths are DATA on stdin — nothing user-controlled ever reaches the
//!   remote shell (plugin invariant §4.9).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use tokio::sync::OnceCell;
use tokio_util::sync::CancellationToken;

use crate::browser::transfer::{stage_dir_name, CopySink, FileMeta};
use crate::browser::transport::{classify_message, SftpTransport};
use crate::browser::{BrowserError, ErrorKind, MAX_FIELD_BYTES};

/// The vendored Perl agent, sent verbatim over the length-prefix framing.
/// Byte-faithful to the plugin's AGENT_PL below the attribution header
/// (the single documented deviation; sha256-pinned in THIRD_PARTY.md and
/// re-pinned by the `vendored_*` tests below). The header is Perl comments
/// — semantically inert — and the length prefix measures THIS file as sent.
pub const AGENT_PL: &str = include_str!("../../agents/agent.pl");

/// The fixed remote bootstrap command — byte-identical to the plugin's
/// AGENT_CMD (bin/tailfiles:1264-1265), pinned by `agent_cmd_is_plugin_exact`.
/// perl reads the length line, reads exactly that many bytes, evals them.
/// Exit 2 on a short/absent read is the probe's positive signal: perl RAN
/// and honored the framing contract.
pub const AGENT_CMD: &str = "perl -e 'my $n = <STDIN>; defined $n or exit 2; read(STDIN, my $c, $n) == $n or exit 2; eval $c; die $@ if $@; exit 0'";

/// The vendored POSIX delete script (runtime value of the plugin's
/// POSIX_DELETE_SCRIPT, byte-identical; see THIRD_PARTY.md). A trailing
/// newline is appended for file hygiene and trimmed at embed time.
#[cfg(test)]
pub const POSIX_DELETE_SCRIPT: &str = include_str!("../../agents/posix_delete.sh");

/// The fixed delete command: plugin `POSIX_DELETE_CMD = "xargs -0 sh -c
/// '%s' sh"`. Paths travel NUL-separated on stdin — never through a shell
/// word. The script contains no single quotes (pinned by test), so the
/// `sh -c '…'` wrap is exact.
#[cfg(test)]
pub fn posix_delete_cmd() -> String {
    format!(
        "xargs -0 sh -c '{}' sh",
        POSIX_DELETE_SCRIPT.trim_end_matches('\n')
    )
}

/// stderr capture cap for one exec channel (diagnostics only).
pub const STDERR_CAP: usize = 64 * 1024;
/// Hard cap on the total reply stream after `Z` (conflicts/errors lists).
pub const MAX_REPLY_BYTES: usize = 64 * 1024 * 1024;

/// Per-operation I/O idle deadline for agent writes, EOF, and reply reads
/// (Finding #10: prevents an unresponsive remote filesystem from wedging the
/// serial copy pump indefinitely while SSH keepalives keep responding).
pub const STREAM_IO_WAIT: Duration = Duration::from_secs(60);
/// Capability probe budget (open exec → write probe → EOF → exit code).
pub const PROBE_WAIT: Duration = Duration::from_secs(15);
/// Plugin cleanup wait: stdin closed, bounded wait for the agent to
/// self-clean and exit before we let the session end (bin/tailfiles:2334).
pub const CLEANUP_WAIT: Duration = Duration::from_secs(20);
/// Placement (post-Z) and delete budgets — the plugin's copy/delete timeouts.
pub const PLACE_WAIT: Duration = Duration::from_secs(300);
/// Generous overall placement cap when the agent emits periodic heartbeats
/// (`P <bytes>\0`), guarded by SSH keepalives and the per-frame `STREAM_IO_WAIT`
/// liveness watchdog so large directory merges >60s never falsely time out.
pub const PLACE_MAX_WAIT: Duration = Duration::from_secs(3600);
pub const DELETE_WAIT: Duration = Duration::from_secs(300);
/// Negative cache TTL for transient `AgentCap::SftpOnly` probe results so a
/// brief exec/network hiccup never permanently pins a host to SFTP-only for
/// the entire session.
pub const NEGATIVE_CAP_TTL: Duration = Duration::from_secs(60);

/// Distinct exit code emitted by `agent.pl` / `agent.cs` when trailing `H`
/// end-to-end SHA-256 verification fails.
#[allow(dead_code)]
pub const AGENT_RC_CHECKSUM_MISMATCH: u32 = 11;
/// Distinct exit code emitted by `agent.pl` / `agent.cs` when offset-resume
/// `R` prefix SHA-256 verification or staged file length check fails.
#[allow(dead_code)]
pub const AGENT_RC_RESUME_MISMATCH: u32 = 12;

/// Opt-in Agent Protocol v2 options for `AgentSink::open_v2` and
/// `WinAgentSink::open_v2`. Default (`AgentRecvOptions::default()`) produces
/// exact v1 wire framing for full backward compatibility.
#[allow(dead_code)]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentRecvOptions {
    /// Enable v2 stdout framing (`P` heartbeats, per-file `O` ACKs during
    /// placement, and `N` NACK frames on verification failures).
    pub v2: bool,
    /// Enable resumable staging (`stage_policy=resumable`) bound to this
    /// transaction ID stored in `.tailfiles-txid`. Unexpected EOF/disconnect
    /// flushes open handles and preserves the stage; explicit `X` removes it.
    pub resumable_txid: Option<String>,
    /// Emit inline `O <rel>\0` ACKs after each file/H record during streaming
    /// (for callers that drain per-file ACKs via `file_verify_sha256`).
    pub stream_acks: bool,
}

/// Remote filesystem capacity returned by the v2 `space` subcommand.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentSpace {
    pub available_bytes: u64,
    pub total_bytes: u64,
}

/// What a remote can do for us beyond SFTP. Probed once per host/account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentCap {
    /// No usable exec channel (refused, or the probe timed out): SFTP tiers
    /// unchanged — the documented fallback, never a silent downgrade.
    SftpOnly,
    /// Exec works but `perl` didn't run (e.g. exit 127): SFTP tiers
    /// unchanged, same documented note.
    ExecNoPerl,
    /// The vendored Perl agent runs (bootstrap honored the framing contract
    /// and exited 2 on immediate EOF): atomic agent placement + delete
    /// re-check available.
    PerlExec,
}

/// A remote command execution channel: stdin is ours to write, stdout is
/// the agent's reply stream, stderr is captured (capped) for diagnostics.
/// Implemented by the real russh exec channel (`session::SshExecChannel`)
/// and, for tests, by `LocalExecChannel` (the loopback harness: the exact
/// same NUL-framed protocol against a local `sh -c` child — the protocol
/// is the contract, not the transport).
#[async_trait]
#[allow(clippy::double_must_use)] // async_trait + Result output (known interaction)
pub trait ExecChannel: Send {
    /// Write to the remote process's stdin. Fails once the channel is dead
    /// (a bailed agent surfaces here at the next write, like EPIPE).
    async fn write_all(&mut self, data: &[u8]) -> Result<(), BrowserError>;
    /// Read the reply stream (stdout). `Ok(0)` = EOF.
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, BrowserError>;
    /// End the remote process's stdin (SSH channel EOF / closing the pipe).
    /// This is the cleanup trigger: the agent self-cleans its stage on EOF.
    async fn close_stdin(&mut self) -> Result<(), BrowserError>;
    /// Wait (bounded) for the exit code. `None` = timeout or no code
    /// (signalled/killed) — callers treat it as "capability unknown".
    async fn wait_exit(&mut self, timeout: Duration) -> Option<u32>;
    /// Captured stderr (lossy, capped at `STDERR_CAP`) for error messages.
    fn stderr_tail(&self) -> String;
}

// ---------------------------------------------------------------------------
// Framing (plugin agent_input / record shapes — pinned by tests)
// ---------------------------------------------------------------------------

fn check_field(f: &str) -> Result<(), BrowserError> {
    if f.as_bytes().contains(&0) {
        return Err(BrowserError::other(
            "a path for the remote helper contains an interior NUL byte",
        ));
    }
    if f.len() > MAX_FIELD_BYTES {
        return Err(BrowserError::other(
            "a path for the remote helper is longer than the protocol cap",
        ));
    }
    Ok(())
}

/// The stdin prefix for one agent run: `"<len>\n" + AGENT_PL + fields…\0`,
/// the first field being the verb. Port of the plugin's `agent_input`
/// (bin/tailfiles:1274-1279) — measures the code as SENT (our attribution
/// header rides along as inert Perl comments).
pub fn agent_stdin_prefix(verb: &str, fields: &[&str]) -> Result<Vec<u8>, BrowserError> {
    let code = AGENT_PL.as_bytes();
    let mut out = Vec::with_capacity(24 + code.len());
    out.extend_from_slice(code.len().to_string().as_bytes());
    out.push(b'\n');
    out.extend_from_slice(code);
    check_field(verb)?;
    out.extend_from_slice(verb.as_bytes());
    out.push(0);
    for f in fields {
        check_field(f)?;
        out.extend_from_slice(f.as_bytes());
        out.push(0);
    }
    Ok(out)
}

fn record(tag: u8, fields: &[&str]) -> Result<Vec<u8>, BrowserError> {
    let mut out = Vec::with_capacity(64);
    out.push(tag);
    for f in fields {
        check_field(f)?;
        out.extend_from_slice(f.as_bytes());
        out.push(0);
    }
    Ok(out)
}

/// `D rel\0 mode\0 mtime\0` — a directory in the stream (agent applies
/// `(mode & 0777) | 0700` + mtime through its held fd when the dir closes).
pub fn d_record(rel: &str, mode: u32, mtime: i64) -> Result<Vec<u8>, BrowserError> {
    record(b'D', &[rel, &mode.to_string(), &mtime.to_string()])
}

/// `F rel\0 mode\0 mtime\0 size\0` — a file header; exactly `size` raw
/// bytes must follow. Mode is masked 0o777 here (W1: setuid/setgid/sticky
/// never travel; the agent masks again on its side).
pub fn f_record(rel: &str, mode: u32, mtime: i64, size: u64) -> Result<Vec<u8>, BrowserError> {
    record(
        b'F',
        &[
            rel,
            &(mode & 0o777).to_string(),
            &mtime.to_string(),
            &size.to_string(),
        ],
    )
}

/// `L rel\0 target\0` — a symlink (created inside the stage; never followed).
pub fn l_record(rel: &str, target: &str) -> Result<Vec<u8>, BrowserError> {
    record(b'L', &[rel, target])
}

/// Validate a resumable staging transaction ID (`^[0-9A-Za-z._-]{8,128}$`).
#[allow(dead_code)]
pub fn validate_txid(txid: &str) -> Result<(), BrowserError> {
    if txid.len() < 8
        || txid.len() > 128
        || txid == "."
        || txid == ".."
        || !txid
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(BrowserError::other(
            "invalid resumable transaction ID for remote helper",
        ));
    }
    Ok(())
}

/// Validate and lowercase-normalize a 64-hex SHA-256 digest string.
#[allow(dead_code)]
pub fn validate_sha256_hex(hex: &str) -> Result<String, BrowserError> {
    let trimmed = hex.trim();
    if trimmed.len() != 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(BrowserError::other(
            "invalid SHA-256 hex digest for remote helper",
        ));
    }
    Ok(trimmed.to_ascii_lowercase())
}

/// Encode the `recv` mode field: plain `"keep"`/`"replace"` when default v1,
/// or `"<base>:<opt1>,<opt2>"` when v2 options are enabled.
pub fn recv_mode_field(replace: bool, opts: &AgentRecvOptions) -> Result<String, BrowserError> {
    let base = if replace { "replace" } else { "keep" };
    let mut parts: Vec<String> = Vec::new();
    if opts.v2 || opts.stream_acks {
        parts.push("v2".to_string());
    }
    if opts.stream_acks {
        parts.push("ack".to_string());
    }
    if let Some(ref txid) = opts.resumable_txid {
        validate_txid(txid)?;
        parts.push(format!("resumable={txid}"));
    }
    if parts.is_empty() {
        Ok(base.to_string())
    } else {
        Ok(format!("{base}:{}", parts.join(",")))
    }
}

/// `M <opt>\0` — v2 runtime mode/option control record.
#[allow(dead_code)]
pub fn m_record(option: &str) -> Result<Vec<u8>, BrowserError> {
    record(b'M', &[option])
}

/// `R rel\0 mode\0 mtime\0 offset\0 remaining\0 prefix_sha256\0` — v2 offset-resume
/// file header; verifies `[0..offset)` SHA-256 matches `prefix_sha256`, seeks/truncates
/// to `offset`, and expects exactly `remaining` raw bytes to follow.
#[allow(dead_code)]
pub fn r_record(
    rel: &str,
    mode: u32,
    mtime: i64,
    offset: u64,
    remaining: u64,
    prefix_sha256: &str,
) -> Result<Vec<u8>, BrowserError> {
    let prefix = validate_sha256_hex(prefix_sha256)?;
    record(
        b'R',
        &[
            rel,
            &(mode & 0o777).to_string(),
            &mtime.to_string(),
            &offset.to_string(),
            &remaining.to_string(),
            &prefix,
        ],
    )
}

/// `H <64-hex-sha256>\0` — v2 end-to-end SHA-256 checksum trailer following
/// an `F` or `R` file payload.
#[allow(dead_code)]
pub fn h_record(sha256_hex: &str) -> Result<Vec<u8>, BrowserError> {
    let norm = validate_sha256_hex(sha256_hex)?;
    record(b'H', &[&norm])
}

/// One reply record from the agent (v1: `C`/`E`/`K`/`Z`; v2 adds `P`/`O`/`N`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentReply {
    /// `C rel\0` — the name exists and replace consent was not given (or a
    /// folder/file kind mismatch under replace).
    Conflict(String),
    /// `E rel\0` — placement failed for this item (non-atomic FS, etc).
    Error(String),
    /// `P <bytes>\0` — v2 heartbeat/progress frame; resets liveness timers.
    Progress(u64),
    /// `O <rel>\0` — v2 per-file ACK (verified/placed cleanly).
    FileOk(String),
    /// `N <rel>\0<msg>\0` — v2 per-file NACK (checksum/resume/placement failure).
    FileNack(String, String),
    /// `K` — the agent observed cooperative cancellation during placement,
    /// stopped starting new mutations, and dropped its stage (Holistic #6).
    Cancelled,
    /// Final `Z` — the agent finished placing and dropped its stage.
    Done,
}

/// Incremental reader for the agent reply stream, with the protocol caps
/// (per-field ≤ MAX_FIELD_BYTES, total ≤ MAX_REPLY_BYTES).
#[derive(Default)]
pub struct ReplyReader {
    total: usize,
    pending_tag: Option<u8>,
    pending_first: Option<String>,
    field: Vec<u8>,
}

impl ReplyReader {
    pub fn new() -> Self {
        Self::default()
    }

    /// Next reply record; `Ok(None)` on a clean EOF before `Z` (the agent
    /// died mid-place — the caller maps the exit code + stderr).
    pub async fn next(
        &mut self,
        ch: &mut dyn ExecChannel,
    ) -> Result<Option<AgentReply>, BrowserError> {
        // Cancellation may interrupt a field between bytes. Keep its tag and
        // bytes on the reader so settlement resumes the same record.
        let tag = match self.pending_tag {
            Some(tag) => tag,
            None => match self.read_byte(ch).await? {
                Some(b) => b,
                None => return Ok(None),
            },
        };
        match tag {
            b'Z' => Ok(Some(AgentReply::Done)),
            b'K' => Ok(Some(AgentReply::Cancelled)),
            b'C' | b'E' | b'O' => {
                self.pending_tag = Some(tag);
                let rel = self.read_field(ch).await?;
                self.pending_tag = None;
                Ok(Some(match tag {
                    b'C' => AgentReply::Conflict(rel),
                    b'E' => AgentReply::Error(rel),
                    _ => AgentReply::FileOk(rel),
                }))
            }
            b'P' => {
                self.pending_tag = Some(tag);
                let raw = self.read_field(ch).await?;
                self.pending_tag = None;
                let bytes = raw.trim().parse::<u64>().map_err(|_| {
                    BrowserError::other("the remote helper sent an invalid progress record")
                })?;
                Ok(Some(AgentReply::Progress(bytes)))
            }
            b'N' => {
                self.pending_tag = Some(tag);
                let rel = match self.pending_first.take() {
                    Some(r) => r,
                    None => self.read_field(ch).await?,
                };
                self.pending_first = Some(rel);
                let msg = self.read_field(ch).await?;
                let rel = self.pending_first.take().unwrap_or_default();
                self.pending_tag = None;
                Ok(Some(AgentReply::FileNack(rel, msg)))
            }
            other => Err(BrowserError::other(format!(
                "the remote helper replied with an unknown record ({other:#04x})"
            ))),
        }
    }

    async fn read_byte(&mut self, ch: &mut dyn ExecChannel) -> Result<Option<u8>, BrowserError> {
        let mut b = [0u8; 1];
        let n = ch.read(&mut b).await?;
        if n == 0 {
            return Ok(None);
        }
        self.bump(1)?;
        Ok(Some(b[0]))
    }

    async fn read_field(&mut self, ch: &mut dyn ExecChannel) -> Result<String, BrowserError> {
        loop {
            match self.read_byte(ch).await? {
                None => {
                    return Err(BrowserError::other(
                        "the remote helper's reply ended mid-record",
                    ))
                }
                Some(0) => break,
                Some(b) => {
                    self.field.push(b);
                    if self.field.len() > MAX_FIELD_BYTES {
                        return Err(BrowserError::other(
                            "the remote helper sent a name longer than the protocol cap",
                        ));
                    }
                }
            }
        }
        Ok(String::from_utf8_lossy(&std::mem::take(&mut self.field)).into_owned())
    }

    fn bump(&mut self, n: usize) -> Result<(), BrowserError> {
        self.total += n;
        if self.total > MAX_REPLY_BYTES {
            return Err(BrowserError::other(
                "the remote helper's reply stream is longer than any real one",
            ));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// AgentSink — the CopySink that drives the vendored Perl agent
// ---------------------------------------------------------------------------

/// Destination sink over the exec channel: streams the copy into the
/// agent's private stage and lets the AGENT do placement + cleanup through
/// its own held handles. Our side never creates, renames, or removes
/// anything on this host by name — not the stage, not the destination.
pub struct AgentSink {
    ch: Box<dyn ExecChannel>,
    /// Kept for diagnostics only — cleanup is the agent's (handle-bound).
    #[allow(dead_code)]
    stage_name: String,
    opts: AgentRecvOptions,
    placed: bool,
    /// Finding #8/#10: set once `Z` has been written (placement may have
    /// begun on the remote host) so timeout/cancel/error conservatively marks
    /// `destination_changed = true`.
    placement_started: bool,
    stdin_closed: bool,
    cancel: CancellationToken,
    io_wait: Duration,
    place_wait: Duration,
    last_progress_bytes: u64,
    acked_files: Vec<String>,
    nacked_files: Vec<(String, String)>,
}

impl AgentSink {
    /// Open the agent on `transport`'s exec channel and start the `recv`
    /// verb. `replace` is baked into the prefix ("replace"/"keep") exactly
    /// like the plugin's recv framing; `run_copy` passes the same
    /// `req.replace` here and to `place`.
    #[cfg_attr(not(all(test, unix)), allow(dead_code))]
    pub async fn open(
        t: &dyn SftpTransport,
        dst_dir: &str,
        tag: &str,
        replace: bool,
    ) -> Result<Self, BrowserError> {
        Self::open_with_cancel(t, dst_dir, tag, replace, CancellationToken::new()).await
    }

    pub async fn open_with_cancel(
        t: &dyn SftpTransport,
        dst_dir: &str,
        tag: &str,
        replace: bool,
        cancel: CancellationToken,
    ) -> Result<Self, BrowserError> {
        Self::open_with_timeouts(
            t,
            dst_dir,
            tag,
            replace,
            cancel,
            STREAM_IO_WAIT,
            PLACE_MAX_WAIT,
        )
        .await
    }

    /// Opt-in Agent Protocol v2 constructor supporting resumable staging,
    /// offset-resume `R`, end-to-end SHA-256 `H`, heartbeats `P`, and per-file
    /// `O`/`N` ACKs/NACKs.
    #[allow(dead_code)]
    pub async fn open_v2(
        t: &dyn SftpTransport,
        dst_dir: &str,
        tag: &str,
        replace: bool,
        opts: AgentRecvOptions,
        cancel: CancellationToken,
    ) -> Result<Self, BrowserError> {
        Self::open_v2_with_timeouts(
            t,
            dst_dir,
            tag,
            replace,
            opts,
            cancel,
            STREAM_IO_WAIT,
            PLACE_MAX_WAIT,
        )
        .await
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) async fn open_with_timeouts(
        t: &dyn SftpTransport,
        dst_dir: &str,
        tag: &str,
        replace: bool,
        cancel: CancellationToken,
        io_wait: Duration,
        place_wait: Duration,
    ) -> Result<Self, BrowserError> {
        Self::open_v2_with_timeouts(
            t,
            dst_dir,
            tag,
            replace,
            AgentRecvOptions::default(),
            cancel,
            io_wait,
            place_wait,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn open_v2_with_timeouts(
        t: &dyn SftpTransport,
        dst_dir: &str,
        tag: &str,
        replace: bool,
        opts: AgentRecvOptions,
        cancel: CancellationToken,
        io_wait: Duration,
        place_wait: Duration,
    ) -> Result<Self, BrowserError> {
        if cancel.is_cancelled() {
            return Err(BrowserError::new(ErrorKind::Other, "Cancelled"));
        }
        let mode = recv_mode_field(replace, &opts)?;
        let ch = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return Err(BrowserError::new(ErrorKind::Other, "Cancelled"));
            }
            res = tokio::time::timeout(io_wait, t.open_exec(AGENT_CMD)) => {
                match res {
                    Ok(inner) => inner?,
                    Err(_) => {
                        return Err(BrowserError::new(
                            ErrorKind::Unreachable,
                            "timed out opening the remote copy helper",
                        ));
                    }
                }
            }
        };
        let stage_name = stage_dir_name(tag);
        let prefix = agent_stdin_prefix("recv", &[dst_dir, &stage_name, &mode])?;
        let mut sink = Self {
            ch,
            stage_name,
            opts,
            placed: false,
            placement_started: false,
            stdin_closed: false,
            cancel,
            io_wait,
            place_wait,
            last_progress_bytes: 0,
            acked_files: Vec::new(),
            nacked_files: Vec::new(),
        };
        // Finding #10 & #20, Audit Bug #39: bound prefix write with
        // deadline+cancel, and if the helper exited early (e.g. rc-9 "perl
        // here is too old") or cleanup fails/times out, collect its bounded
        // exit status/stderr and preserve destination_changed(true) + detail.
        if let Err(mut e) = sink.write_bounded(&prefix).await {
            if let Err(cleanup) = sink.remove().await {
                if let Some(rc) = cleanup.agent_rc {
                    e.agent_rc = Some(rc);
                    if is_perl_too_old(&cleanup) {
                        e.kind = ErrorKind::Unsupported;
                    }
                }
                e.destination_changed = Some(true);
                if !e.message.contains("cleanup") && !e.message.contains("retained") {
                    e.message = format!("{} (staging cleanup incomplete: {})", e.message, cleanup);
                }
            }
            return Err(e);
        }
        Ok(sink)
    }

    /// v2: send an `M` runtime option record on an open `recv` stream.
    #[allow(dead_code)]
    pub async fn send_mode_option(&mut self, option: &str) -> Result<(), BrowserError> {
        let rec = m_record(option)?;
        self.write_bounded(&rec).await
    }

    /// v2: begin resuming a staged file at byte `offset` with expected SHA-256
    /// `prefix_sha256` over `[0..offset)`. The caller then streams the remaining
    /// `meta.size - offset` bytes via `file_chunk`, then `file_end` (and
    /// optionally `file_verify_sha256`).
    #[allow(dead_code)]
    pub async fn file_resume_begin(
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
        let remaining = meta.size - offset;
        let rec = r_record(rel, meta.mode, meta.mtime, offset, remaining, prefix_sha256)?;
        self.write_bounded(&rec).await
    }

    /// v2: send trailing `H <sha256_hex>\0` verification record immediately
    /// after `file_end`. When `opts.stream_acks` is enabled, also awaits the
    /// agent's inline `O`/`N` ACK/NACK frame before returning.
    #[allow(dead_code)]
    pub async fn file_verify_sha256(&mut self, sha256_hex: &str) -> Result<(), BrowserError> {
        let rec = h_record(sha256_hex)?;
        self.write_bounded(&rec).await?;
        if self.opts.stream_acks {
            let mut reader = ReplyReader::new();
            let cancel = self.cancel.clone();
            let io_wait = self.io_wait;
            loop {
                let next = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        return Err(BrowserError::new(ErrorKind::Other, "Cancelled")
                            .with_destination_changed(self.may_have_changed_destination()));
                    }
                    res = tokio::time::timeout(io_wait, reader.next(self.ch.as_mut())) => {
                        match res {
                            Ok(inner) => inner?,
                            Err(_) => {
                                return Err(BrowserError::new(
                                    ErrorKind::Unreachable,
                                    "timed out waiting for remote helper file verification ACK",
                                ));
                            }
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
                        let _ = self.close_stdin().await;
                        let rc = self.ch.wait_exit(CLEANUP_WAIT).await;
                        let stderr = self.ch.stderr_tail();
                        let mut err = if rc.is_some_and(|c| c != 0) || !stderr.trim().is_empty() {
                            classify_agent_failure(rc, &stderr)
                        } else {
                            BrowserError::other(format!("{rel}: {msg}"))
                                .with_agent_rc(AGENT_RC_CHECKSUM_MISMATCH)
                        };
                        if err.agent_rc.is_none() {
                            err = err.with_agent_rc(AGENT_RC_CHECKSUM_MISMATCH);
                        }
                        return Err(err);
                    }
                    None => {
                        let _ = self.close_stdin().await;
                        let rc = self.ch.wait_exit(CLEANUP_WAIT).await;
                        return Err(self.agent_failure(rc));
                    }
                    Some(other) => {
                        return Err(BrowserError::other(format!(
                            "unexpected reply while awaiting file verification ACK: {other:?}"
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    /// v2: explicitly cancel the transfer (sends `X` + closes stdin + waits
    /// exit), ensuring even a resumable stage is cleanly deleted on user cancel.
    #[allow(dead_code)]
    pub async fn cancel_explicit(&mut self) -> Result<(), BrowserError> {
        if !self.stdin_closed {
            let _ = tokio::time::timeout(Duration::from_secs(2), self.ch.write_all(b"X")).await;
        }
        let eof_res = self.close_stdin().await;
        if !self.placed {
            match self.ch.wait_exit(CLEANUP_WAIT).await {
                Some(7) => return Err(self.cleanup_failed_error()),
                Some(_) => {
                    self.placed = true;
                }
                None => {
                    return Err(BrowserError::new(
                        ErrorKind::Unreachable,
                        format!(
                            "remote copy helper did not exit within {}s of explicit cancel (stage '{}' may remain)",
                            CLEANUP_WAIT.as_secs(),
                            self.stage_name
                        ),
                    )
                    .with_destination_changed(true));
                }
            }
        }
        eof_res
    }

    /// v2: close stdin WITHOUT sending `X` and wait bounded for the helper to
    /// flush open handles and exit while preserving a resumable stage.
    #[allow(dead_code)]
    pub async fn disconnect_preserve_stage(&mut self) -> Result<(), BrowserError> {
        let eof_res = self.close_stdin().await;
        if !self.placed {
            let _ = self.ch.wait_exit(CLEANUP_WAIT).await;
        }
        eof_res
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

    fn cleanup_failed_error(&self) -> BrowserError {
        let stderr = self.ch.stderr_tail();
        let detail = stderr
            .lines()
            .rfind(|l| !l.trim().is_empty())
            .unwrap_or("")
            .trim();
        let msg = if detail.is_empty() {
            format!(
                "remote staging cleanup failed; stage '{}' may remain",
                self.stage_name
            )
        } else if detail.contains(&self.stage_name) {
            detail.to_string()
        } else {
            format!(
                "remote staging cleanup failed (stage '{}'): {detail}",
                self.stage_name
            )
        };
        BrowserError::new(ErrorKind::Other, msg)
            .with_agent_rc(7)
            .with_destination_changed(true)
    }

    async fn close_stdin(&mut self) -> Result<(), BrowserError> {
        if self.stdin_closed {
            return Ok(());
        }
        self.stdin_closed = true;
        match tokio::time::timeout(CLEANUP_WAIT, self.ch.close_stdin()).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => {
                log::debug!("browser agent: stdin close reported: {e}");
                Err(e)
            }
            Err(_) => Err(BrowserError::new(
                ErrorKind::Unreachable,
                "timed out closing remote copy helper input",
            )),
        }
    }

    /// Write bytes to the helper under `self.io_wait` and `self.cancel`
    /// (Finding #10). On transport write failure (e.g. EPIPE because the
    /// helper bailed mid-stream with rc-9), closes stdin and collects bounded
    /// exit status/stderr so typed `agent_rc` is preserved (Finding #20).
    async fn write_bounded(&mut self, data: &[u8]) -> Result<(), BrowserError> {
        if self.cancel.is_cancelled() {
            return Err(BrowserError::new(ErrorKind::Other, "Cancelled")
                .with_destination_changed(self.may_have_changed_destination()));
        }
        let write_res = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => {
                return Err(BrowserError::new(ErrorKind::Other, "Cancelled")
                    .with_destination_changed(self.may_have_changed_destination()));
            }
            res = tokio::time::timeout(self.io_wait, self.ch.write_all(data)) => {
                match res {
                    Ok(inner) => inner,
                    Err(_) => {
                        return Err(BrowserError::new(
                            ErrorKind::Unreachable,
                            "timed out sending data to the remote copy helper",
                        )
                        .with_destination_changed(self.may_have_changed_destination()));
                    }
                }
            }
        };
        match write_res {
            Ok(()) => Ok(()),
            Err(orig) => {
                // Finding #20: close stdin and collect bounded helper exit
                // status/stderr so rc-9 (or any real bail reason) is never
                // lost behind a generic Broken pipe error.
                let _ = self.close_stdin().await;
                let rc = self.ch.wait_exit(CLEANUP_WAIT).await;
                let stderr = self.ch.stderr_tail();
                let mut err = if rc.is_some_and(|c| c != 0) || !stderr.trim().is_empty() {
                    classify_agent_failure(rc, &stderr)
                } else {
                    orig
                };
                if self.may_have_changed_destination() {
                    err = err.with_destination_changed(true);
                }
                Err(err)
            }
        }
    }

    /// Map a non-zero (or absent) agent exit into the typed taxonomy —
    /// thin wrapper over the pure `classify_agent_failure` (tested there).
    fn agent_failure(&self, rc: Option<u32>) -> BrowserError {
        classify_agent_failure(rc, &self.ch.stderr_tail())
    }
}

/// Pure classification of an agent bail: classify the stderr tail like the
/// plugin's `agent_fail` (bin/tailfiles:1282-1292 — `classify(err)`), keep
/// the exit code visible, and treat 9 ("perl here is too old") as
/// Unsupported. Exit-code contract of the vendored agent: 1 create/write
/// failed, 2 protocol/short input, 3 can't open the destination, 6 identity
/// changed mid-copy, 9 perl too old, 130 HUP/TERM, 141 SIGPIPE.
pub fn classify_agent_failure(rc: Option<u32>, stderr: &str) -> BrowserError {
    let tail: String = stderr
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim()
        .chars()
        .take(300)
        .collect();
    let rc_text = match rc {
        Some(n) => format!("exit {n}"),
        None => "no exit code".to_string(),
    };
    let message = if tail.is_empty() {
        format!("the copy helper on the other machine stopped early ({rc_text})")
    } else {
        format!("{tail} ({rc_text})")
    };
    let kind = match rc {
        Some(9) => ErrorKind::Unsupported, // "perl here is too old"
        _ => classify_message(stderr),
    };
    let e = BrowserError::new(kind, message);
    match rc {
        // S-1: the exit code rides along as a TYPED marker (never
        // text-sniffed) — rc 9 is the one failure that self-heals the
        // capability cache (see `is_perl_too_old`).
        Some(n) => e.with_agent_rc(n),
        None => e,
    }
}

/// S-1 marker (Codie M2b review): is this error the remote helper's rc-9
/// "perl here is too old" typed Unsupported? Identified by the exit-code
/// marker, never by message text. This is the ONLY agent failure that
/// self-heals the capability cache (`AgentCapCache::downgrade_on_perl_too_old`).
pub fn is_perl_too_old(e: &BrowserError) -> bool {
    e.kind == ErrorKind::Unsupported && e.agent_rc == Some(9)
}

/// Typed marker for v2 end-to-end SHA-256 verification failure (exit 11).
#[allow(dead_code)]
pub fn is_checksum_mismatch(e: &BrowserError) -> bool {
    e.agent_rc == Some(AGENT_RC_CHECKSUM_MISMATCH)
}

/// Typed marker for v2 offset-resume `R` prefix verification failure (exit 12).
#[allow(dead_code)]
pub fn is_resume_mismatch(e: &BrowserError) -> bool {
    e.agent_rc == Some(AGENT_RC_RESUME_MISMATCH)
}

#[async_trait]
impl CopySink for AgentSink {
    async fn dir_begin(&mut self, rel: &str, mode: u32, mtime: i64) -> Result<(), BrowserError> {
        let rec = d_record(rel, mode & 0o7777, mtime)?;
        self.write_bounded(&rec).await
    }

    async fn dir_end(&mut self) -> Result<(), BrowserError> {
        // The agent applies mode/mtime through its held dir-fd when its own
        // stack closes the directory (recv's $close) — nothing to send.
        Ok(())
    }

    async fn file_begin(&mut self, rel: &str, meta: &FileMeta) -> Result<(), BrowserError> {
        let rec = f_record(rel, meta.mode, meta.mtime, meta.size)?;
        self.write_bounded(&rec).await
    }

    async fn file_chunk(&mut self, data: &[u8]) -> Result<(), BrowserError> {
        self.write_bounded(data).await
    }

    async fn file_end(&mut self, _mode: u32, _mtime: i64) -> Result<(), BrowserError> {
        // mode/mtime traveled in the F header; the agent chmod/utimes
        // through its held file handle before closing it.
        Ok(())
    }

    async fn symlink(&mut self, rel: &str, target: &str) -> Result<bool, BrowserError> {
        let rec = l_record(rel, target)?;
        self.write_bounded(&rec).await?;
        // A POSIX agent can always hold links (perl symlink(2)); a failure
        // bails the agent and surfaces at the next write or at place.
        Ok(true)
    }

    async fn symlink_bytes(&mut self, rel: &str, target: &[u8]) -> Result<bool, BrowserError> {
        // Finding #23: Perl's `L` record is NUL-delimited raw bytes, so valid
        // non-UTF-8 POSIX link targets travel verbatim without lossy decoding.
        if rel.as_bytes().contains(&0)
            || rel.len() > MAX_FIELD_BYTES
            || target.contains(&0)
            || target.len() > MAX_FIELD_BYTES
        {
            return Ok(false);
        }
        let mut rec = Vec::with_capacity(1 + rel.len() + 1 + target.len() + 1);
        rec.push(b'L');
        rec.extend_from_slice(rel.as_bytes());
        rec.push(0);
        rec.extend_from_slice(target);
        rec.push(0);
        self.write_bounded(&rec).await?;
        Ok(true)
    }

    fn may_have_changed_destination(&self) -> bool {
        self.placement_started || self.placed
    }

    async fn place_selective(
        &mut self,
        _top_names: &[String],
        _replace: bool,
        _replace_allow: Option<&[String]>,
        cancel: &CancellationToken,
    ) -> Result<(Vec<String>, Vec<(String, String)>), BrowserError> {
        // Holistic Finding #6: refuse to begin placement if already cancelled.
        if cancel.is_cancelled() || self.cancel.is_cancelled() {
            return Err(BrowserError::new(ErrorKind::Other, "Cancelled")
                .with_destination_changed(self.may_have_changed_destination()));
        }
        // Finding #10 + Holistic #6: bound the entire placement phase (Z write,
        // live stdin kept open for cooperative `X` cancel signalling, reply
        // stream reads, and exit wait) with an overall deadline, per-read idle
        // timeout, and cancellation selection.
        self.placement_started = true;
        let place_deadline = tokio::time::Instant::now() + self.place_wait;
        let io_wait = self.io_wait;
        let sink_cancel = self.cancel.clone();

        self.write_bounded(b"Z").await?;
        // Keep stdin open during placement so `agent.pl`'s `check_cancel` can
        // receive `X` (or EOF) cooperatively before every mutation.

        let mut errors = Vec::new();
        let result = async {
            let mut conflicts = Vec::new();
            let mut reader = ReplyReader::new();
            let mut done = false;
            let mut agent_cancelled = false;
            loop {
                let now = tokio::time::Instant::now();
                if now >= place_deadline {
                    let _ = self.close_stdin().await;
                    return Err(BrowserError::new(
                        ErrorKind::Unreachable,
                        "timed out waiting for the remote copy helper to finish placing files",
                    )
                    .with_destination_changed(true));
                }
                let step_wait = std::cmp::min(io_wait, place_deadline - now);
                let next_reply = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => None,
                    _ = sink_cancel.cancelled() => None,
                    res = tokio::time::timeout(step_wait, reader.next(self.ch.as_mut())) => {
                        match res {
                            Ok(inner) => Some(inner.map_err(|e| e.with_destination_changed(true))?),
                            Err(_) => {
                                let _ = self.close_stdin().await;
                                return Err(BrowserError::new(
                                    ErrorKind::Unreachable,
                                    "timed out reading placement status from the remote copy helper",
                                )
                                .with_destination_changed(true));
                            }
                        }
                    }
                };
                let Some(reply) = next_reply else {
                    // Cooperative cross-process cancellation (Holistic Finding #6):
                    // send `X` + EOF, await agent's `K`/settlement and clean exit.
                    if !self.stdin_closed {
                        let _ =
                            tokio::time::timeout(Duration::from_secs(2), self.ch.write_all(b"X")).await;
                    }
                    let _ = self.close_stdin().await;
                    let settle_deadline = tokio::time::Instant::now() + CLEANUP_WAIT;
                    let mut settled_reply = false;
                    while tokio::time::Instant::now() < settle_deadline {
                        let rem =
                            settle_deadline.saturating_duration_since(tokio::time::Instant::now());
                        match tokio::time::timeout(rem, reader.next(self.ch.as_mut())).await {
                            Ok(Ok(Some(AgentReply::Cancelled))) | Ok(Ok(Some(AgentReply::Done))) => {
                                settled_reply = true;
                                break;
                            }
                            Ok(Ok(Some(AgentReply::Progress(bytes)))) => {
                                self.last_progress_bytes = bytes;
                                continue;
                            }
                            Ok(Ok(Some(AgentReply::FileOk(rel)))) => {
                                self.acked_files.push(rel);
                                continue;
                            }
                            Ok(Ok(Some(AgentReply::FileNack(rel, msg)))) => {
                                self.nacked_files.push((rel.clone(), msg.clone()));
                                errors.push((rel, msg));
                                continue;
                            }
                            Ok(Ok(Some(AgentReply::Conflict(_)))) => continue,
                            Ok(Ok(Some(AgentReply::Error(rel)))) => errors.push((
                                rel,
                                "the other machine couldn't move it into place".to_string(),
                            )),
                            Ok(Ok(None)) | Ok(Err(_)) | Err(_) => break,
                        }
                    }
                    let rem = settle_deadline.saturating_duration_since(tokio::time::Instant::now());
                    let rc = self.ch.wait_exit(rem.max(Duration::from_millis(500))).await;
                    if rc.is_some() {
                        self.placed = true;
                    }
                    return match rc {
                        Some(0) if settled_reply => {
                            Err(BrowserError::new(ErrorKind::Other, "Cancelled")
                                .with_destination_changed(true))
                        }
                        Some(0) => Err(BrowserError::new(ErrorKind::Other, "Cancelled")
                            .with_destination_changed(true)),
                        Some(code) => {
                            let fail = self.agent_failure(Some(code));
                            Err(BrowserError::new(
                                fail.kind,
                                format!("Cancelled ({})", fail.message),
                            )
                            .with_destination_changed(true))
                        }
                        None => Err(BrowserError::new(
                            ErrorKind::Unreachable,
                            format!(
                                "Cancelled (remote copy helper did not exit within {}s of cancellation; stage '{}' may remain)",
                                CLEANUP_WAIT.as_secs(),
                                self.stage_name
                            ),
                        )
                        .with_destination_changed(true)),
                    };
                };
                match reply {
                    Some(AgentReply::Progress(bytes)) => {
                        self.last_progress_bytes = bytes;
                    }
                    Some(AgentReply::FileOk(rel)) => {
                        self.acked_files.push(rel);
                    }
                    Some(AgentReply::FileNack(rel, msg)) => {
                        self.nacked_files.push((rel.clone(), msg.clone()));
                        errors.push((rel, msg));
                    }
                    Some(AgentReply::Conflict(rel)) => conflicts.push(rel),
                    Some(AgentReply::Error(rel)) => errors.push((
                        rel,
                        "the other machine couldn't move it into place".to_string(),
                    )),
                    Some(AgentReply::Cancelled) => {
                        agent_cancelled = true;
                        break;
                    }
                    Some(AgentReply::Done) => {
                        done = true;
                        break;
                    }
                    None => break,
                }
            }
            let _ = self.close_stdin().await;
            let remaining = place_deadline.saturating_duration_since(tokio::time::Instant::now());
            let rc = self
                .ch
                .wait_exit(remaining.max(Duration::from_secs(1)))
                .await;
            if agent_cancelled {
                if rc.is_some() {
                    self.placed = true;
                }
                return match rc {
                    Some(0) => {
                        Err(BrowserError::new(ErrorKind::Other, "Cancelled")
                            .with_destination_changed(true))
                    }
                    other => {
                        let fail = self.agent_failure(other);
                        Err(
                            BrowserError::new(fail.kind, format!("Cancelled ({})", fail.message))
                                .with_destination_changed(true),
                        )
                    }
                };
            }
            if !done {
                return Err(self.agent_failure(rc).with_destination_changed(true));
            }
            match rc {
                Some(0) => {
                    self.placed = true;
                    Ok(conflicts)
                }
                other => Err(self.agent_failure(other).with_destination_changed(true)),
            }
        }
        .await;
        let conflicts =
            result.map_err(|err| crate::browser::transfer::with_placement_errors(err, &errors))?;
        Ok((conflicts, errors))
    }

    async fn remove(&mut self) -> Result<(), BrowserError> {
        // Cleanup = end the agent's input and wait, bounded. The agent
        // removes what it made through its OWN handles on EOF/failure
        // (drop_stage); nothing is ever removed by name from this side.
        // In v2 resumable mode, explicit cancellation sends `X` before EOF so
        // the stage is deleted, while a transient disconnect/error closes stdin
        // without `X` so staged data survives for resume.
        // Audit Bug #17: rc 7 signals `drop_stage` / `remove_at` cleanup
        // failure and discloses the retained stage path on stderr.
        if self.opts.resumable_txid.is_some()
            && !self.placed
            && !self.stdin_closed
            && self.cancel.is_cancelled()
        {
            let _ = tokio::time::timeout(Duration::from_secs(2), self.ch.write_all(b"X")).await;
        }
        let eof_res = self.close_stdin().await;
        if !self.placed {
            match self.ch.wait_exit(CLEANUP_WAIT).await {
                Some(9) => return Err(self.agent_failure(Some(9))),
                Some(7) => return Err(self.cleanup_failed_error()),
                Some(_) => {}
                None => {
                    let msg = format!(
                        "remote copy helper did not exit within {}s of cleanup (stage '{}' may remain)",
                        CLEANUP_WAIT.as_secs(),
                        self.stage_name
                    );
                    log::warn!("browser agent: {msg}");
                    return Err(BrowserError::new(ErrorKind::Unreachable, msg)
                        .with_destination_changed(true));
                }
            }
        }
        eof_res
    }
}

// ---------------------------------------------------------------------------
// Capability probe (once per host/account)
// ---------------------------------------------------------------------------

/// Known-answer stdout token printed by `PROBE_SCRIPT` on success (Audit Bug #35).
/// Using stdout token + exit `0` avoids colliding with `AGENT_CMD`'s own exit `2`
/// on immediate EOF or truncated read.
pub const PROBE_OK_TOKEN: &str = "TAILDROP_PERL_OK_V1";

/// Pure classification of the probe's exit code and stdout token (pinned by tests):
///   Some(0) + `PROBE_OK_TOKEN` → `PROBE_SCRIPT` ran and verified syscall + dirfd → PerlExec
///   any other code (including 2 = AGENT_CMD EOF/short read, 9 = incapable Perl,
///          127 = perl not found, 0 without token) → ExecNoPerl
///   None (timeout / no exit status) → SftpOnly
pub fn classify_probe_result(rc: Option<u32>, stdout: &str) -> AgentCap {
    match rc {
        Some(0) if stdout.trim() == PROBE_OK_TOKEN => AgentCap::PerlExec,
        Some(_) => AgentCap::ExecNoPerl,
        None => AgentCap::SftpOnly,
    }
}

/// Single-exec Perl capability probe script sent via `AGENT_CMD`'s exact
/// length-prefixed framing (Finding #21, Audit Bug #35): verifies
/// `Config{d_syscall} eq "define"`, supported OS/architecture syscall table,
/// and `fileno(DIRHANDLE)` (Perl ≥ 5.22). Prints `PROBE_OK_TOKEN` and exits 0
/// when all required capabilities are present, exits 9 otherwise.
const PROBE_SCRIPT: &str = r#"use Config;
my $ok = (($Config{d_syscall} // "") eq "define")
    && ($^O eq "darwin" || ($^O eq "linux" && ($Config{archname} // "") =~ /^(x86_64|aarch64|riscv64|loongarch64|arm|i[3-6]86|ppc64|powerpc64|s390x)/));
if ($ok && opendir(my $d, ".")) { $ok = defined fileno($d); closedir($d); } else { $ok = 0; }
if ($ok) { print STDOUT "TAILDROP_PERL_OK_V1\n"; exit 0; }
exit 9;
"#;

/// Run the probe: open the fixed AGENT_CMD once, send `PROBE_SCRIPT` over the
/// length-prefixed framing to verify required Perl syscall + dirfd support
/// (Finding #21, Audit Bug #35), close stdin, read the stdout token, and wait
/// bounded for the exit code. NEVER errors — a refused/failed/incapable probe
/// stays on the SFTP tier.
pub async fn probe_agent_cap(t: &dyn SftpTransport) -> AgentCap {
    let deadline = tokio::time::Instant::now() + PROBE_WAIT;
    let remaining = || deadline.saturating_duration_since(tokio::time::Instant::now());
    let mut ch = match tokio::time::timeout(remaining(), t.open_exec(AGENT_CMD)).await {
        Ok(Ok(ch)) => ch,
        Ok(Err(e)) => {
            log::info!("browser agent probe: exec refused ({e}) — SFTP tiers unchanged");
            return AgentCap::SftpOnly;
        }
        Err(_) => {
            log::info!("browser agent probe: exec open timed out — SFTP tiers unchanged");
            return AgentCap::SftpOnly;
        }
    };
    let framed = format!("{}\n{}", PROBE_SCRIPT.len(), PROBE_SCRIPT);
    let write_failed =
        match tokio::time::timeout(remaining(), ch.write_all(framed.as_bytes())).await {
            Ok(Ok(())) => false,
            Ok(Err(e)) => {
                // Missing `perl` (exit 127) or early channel close may abort
                // stdin before we finish writing; never classify a write
                // failure as PerlExec even if `AGENT_CMD` exited 2 on short read.
                log::debug!("browser agent probe: write failed ({e}) — checking exit code");
                true
            }
            Err(_) => {
                log::info!("browser agent probe: write timed out — SFTP tiers unchanged");
                return AgentCap::SftpOnly;
            }
        };
    if let Err(e) = tokio::time::timeout(remaining(), ch.close_stdin())
        .await
        .unwrap_or_else(|_| Err(BrowserError::other("timeout")))
    {
        log::debug!("browser agent probe: stdin close reported ({e})");
    }
    if write_failed {
        let rc = ch.wait_exit(remaining()).await;
        let cap = match rc {
            Some(_) => AgentCap::ExecNoPerl,
            None => AgentCap::SftpOnly,
        };
        log::info!("browser agent probe: write failed, rc={rc:?} → {cap:?}");
        return cap;
    }
    let mut stdout_bytes = Vec::new();
    let mut buf = [0u8; 256];
    while stdout_bytes.len() < 256 {
        let rem = remaining();
        if rem.is_zero() {
            log::info!("browser agent probe: stdout read timed out — SFTP tiers unchanged");
            return AgentCap::SftpOnly;
        }
        match tokio::time::timeout(rem, ch.read(&mut buf)).await {
            Ok(Ok(0)) => break,
            Ok(Ok(n)) => {
                let take = n.min(256 - stdout_bytes.len());
                stdout_bytes.extend_from_slice(&buf[..take]);
            }
            Ok(Err(e)) => {
                log::debug!("browser agent probe: stdout read failed ({e})");
                break;
            }
            Err(_) => {
                log::info!("browser agent probe: stdout read timed out — SFTP tiers unchanged");
                return AgentCap::SftpOnly;
            }
        }
    }
    let rc = ch.wait_exit(remaining()).await;
    let stdout = String::from_utf8_lossy(&stdout_bytes);
    let cap = classify_probe_result(rc, &stdout);
    log::info!("browser agent probe: rc={rc:?} → {cap:?}");
    cap
}

/// Probe results per host+account. Positive (`PerlExec`) and structural
/// (`ExecNoPerl`) capabilities stay cached until account change / forget-host
/// / `downgrade_on_perl_too_old`, while transient `SftpOnly` results expire
/// after `NEGATIVE_CAP_TTL` (60s) so a brief network/exec hiccup does not
/// permanently downgrade the session.
///
/// S-2 (Codie M2b review): entries are tokio `OnceCell`s, so concurrent first
/// opens of the same host+user coalesce into exactly ONE bounded probe.
struct CapEntry {
    cell: OnceCell<AgentCap>,
    probed_at: Mutex<Option<Instant>>,
}

impl CapEntry {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            cell: OnceCell::new(),
            probed_at: Mutex::new(None),
        })
    }

    fn resolved(cap: AgentCap) -> Arc<Self> {
        let cell = OnceCell::new();
        let _ = cell.set(cap);
        Arc::new(Self {
            cell,
            probed_at: Mutex::new(Some(Instant::now())),
        })
    }

    fn is_expired(&self, negative_ttl: Duration) -> bool {
        let Some(&cap) = self.cell.get() else {
            return false;
        };
        if cap != AgentCap::SftpOnly {
            return false;
        }
        let at = self.probed_at.lock().unwrap_or_else(|p| p.into_inner());
        at.is_some_and(|t| t.elapsed() >= negative_ttl)
    }
}

pub struct AgentCapCache {
    inner: Mutex<HashMap<String, Arc<CapEntry>>>,
    negative_ttl: Duration,
}

impl AgentCapCache {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
            negative_ttl: NEGATIVE_CAP_TTL,
        }
    }

    #[cfg(test)]
    pub fn with_negative_ttl(negative_ttl: Duration) -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
            negative_ttl,
        }
    }

    fn key(host: &str, user: &str) -> String {
        format!("{host}\u{0}{user}")
    }

    /// The cached capability. `None` when unprobed, expired (`SftpOnly` past
    /// `NEGATIVE_CAP_TTL`), OR while a probe is still in flight — callers that
    /// must not wait (the delete-path gate) read "no agent tier yet" and keep
    /// the SFTP path.
    #[allow(dead_code)] // Used by tests and diagnostics
    pub fn get(&self, host: &str, user: &str) -> Option<AgentCap> {
        let map = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = map.get(&Self::key(host, user))?;
        if entry.is_expired(self.negative_ttl) {
            return None;
        }
        entry.cell.get().copied()
    }

    /// Test seam: force a cache entry. Production fills the cache ONLY
    /// through `get_or_probe` (and the S-1 self-heal downgrade) — a forced
    /// `put` must never stand in for a real probe result in shipped code.
    #[cfg(test)]
    pub fn put(&self, host: &str, user: &str, cap: AgentCap) {
        let mut map = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        map.insert(Self::key(host, user), CapEntry::resolved(cap));
    }

    /// S-2 single-flight: the cached capability, probing ONCE per live entry
    /// (and re-probing after `NEGATIVE_CAP_TTL` if a previous probe transiently
    /// returned `SftpOnly`). The per-key cell is claimed under the short-lived
    /// map lock; the probe itself runs with NO lock held.
    pub async fn get_or_probe(&self, host: &str, user: &str, t: &dyn SftpTransport) -> AgentCap {
        let entry = {
            let mut map = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            let key = Self::key(host, user);
            let expired = map
                .get(&key)
                .is_some_and(|e| e.is_expired(self.negative_ttl));
            if expired {
                let fresh = CapEntry::new();
                map.insert(key, Arc::clone(&fresh));
                fresh
            } else {
                Arc::clone(map.entry(key).or_insert_with(CapEntry::new))
            }
        };
        let cap = *entry.cell.get_or_init(|| probe_agent_cap(t)).await;
        {
            let mut at = entry.probed_at.lock().unwrap_or_else(|p| p.into_inner());
            if at.is_none() {
                *at = Some(Instant::now());
            }
        }
        cap
    }

    /// S-1 self-heal (Codie M2b review): a host whose perl passes the
    /// bootstrap probe (exit 2 needs nothing modern) but fails copies with
    /// rc 9 ("perl here is too old") must not keep the agent tier pinned —
    /// every later transfer would re-fail instead of taking the SFTP tiers
    /// that work fine. On EXACTLY that typed failure (`is_perl_too_old`,
    /// matched by exit-code marker, never by text), downgrade this
    /// host+user's cached cap to `ExecNoPerl`.
    ///
    /// Downgrade — NOT invalidation: re-probing would just re-classify
    /// `PerlExec` (the bootstrap still passes), re-arming the failing tier.
    /// Monotonic: only `PerlExec` is downgraded; `ExecNoPerl`/`SftpOnly`/
    /// absent entries are untouched (this call never upgrades). Recovery is
    /// the EXISTING invalidation (forget-host / account change / restart) —
    /// e.g. after the host's perl is upgraded. No silent SFTP downgrade:
    /// the SFTP tiers are the documented fallback, unchanged.
    pub fn downgrade_on_perl_too_old(&self, host: &str, user: &str, e: &BrowserError) {
        if !is_perl_too_old(e) {
            return;
        }
        let mut map = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let key = Self::key(host, user);
        let pinned = matches!(
            map.get(&key).and_then(|entry| entry.cell.get()),
            Some(AgentCap::PerlExec)
        );
        if !pinned {
            return;
        }
        map.insert(key, CapEntry::resolved(AgentCap::ExecNoPerl));
        log::info!(
            "browser agent: perl on {host} is too old for the copy agent — \
             cached capability downgraded to ExecNoPerl (SFTP tiers, no re-probe)"
        );
    }

    /// Drop every cached capability for a host (account change / forget).
    pub fn invalidate_host(&self, host: &str) {
        let mut map = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        map.retain(|k, _| !k.starts_with(&format!("{host}\u{0}")));
    }
}

impl Default for AgentCapCache {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Physical delete re-check
// ---------------------------------------------------------------------------

/// S-3: does `stderr` carry the shell's COMMAND-NOT-FOUND shape for the
/// delete helper's command (`xargs`, the first word of `posix_delete_cmd`)?
/// The spelling varies by the remote's shell — all observed shapes, all
/// with rc 127:
///   bash (macOS /bin/sh): "xargs: No such file or directory"
///   dash (Linux /bin/sh): "xargs: not found"
///   zsh:                  "command not found: xargs"
/// Callers gate this on `rc == 127` (the shells' not-found exit code) AND
/// the helper mention below, so an rc 127 with unrelated stderr stays a
/// typed error — never a fallback. When this shape matches, the helper
/// NEVER RAN (exec failed before any path was touched), so taking the
/// documented SFTP-walk fallback cannot double-delete.
pub fn delete_helper_missing(stderr: &str) -> bool {
    let m = stderr.to_lowercase();
    let mentions_helper = m.contains("perl") || m.contains("xargs");
    mentions_helper && (m.contains("not found") || m.contains("no such file or directory"))
}

/// Pure mapping of the delete helper's failed exit (extracted from
/// `agent_delete` so every shape is unit-testable without a transport):
///   - refusal text ("Refusing to delete" / unresolvable home) → Denied,
///     NEVER a fallback (Codie's multi-path probe pinned no-double-delete:
///     a refusal means paths may already be deleted — the SFTP walk must
///     not re-walk them);
///   - S-3: rc 127 + the helper's command-not-found shape → Unsupported,
///     the documented SFTP-walk fallback arm (M2a behavior on hosts whose
///     perl exec lane works but that lack `xargs`);
///   - no exit code → Unreachable (bounded wait expired; nothing deleted);
///   - anything else → classified from the stderr text (typed error).
///
/// The message keeps the last non-empty stderr line (capped 300 chars) or
/// an honest "Delete failed (exit n)" when stderr is empty.
pub fn classify_delete_failure(rc: Option<u32>, stderr: &str) -> BrowserError {
    let tail: String = stderr
        .lines()
        .rfind(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim()
        .chars()
        .take(300)
        .collect();
    let Some(n) = rc else {
        // Holistic #12: the destructive helper had already started before its
        // status was lost or timed out, so we MUST NOT claim nothing was deleted.
        let message = if tail.is_empty() {
            "the remote delete helper timed out or lost its exit status — some items may already have been deleted"
                .to_string()
        } else {
            format!(
                "the remote delete helper timed out or lost its exit status (some items may already have been deleted): {tail}"
            )
        };
        return BrowserError::new(ErrorKind::Unreachable, message);
    };
    // The physical/handle-pinned re-check REFUSED (home-equivalent target at
    // delete time) or the home is unresolvable — fail closed, Denied.
    let refused = n == 5
        || stderr.contains("Refusing to delete")
        || stderr.contains("cannot resolve the home folder");
    let kind = if refused {
        ErrorKind::Denied
    } else if n == 9 && stderr.to_lowercase().contains("perl") {
        // Perl too old (< 5.22, no dirfd fileno) — typed Unsupported + rc 9
        // so AgentCapCache::downgrade_on_perl_too_old fires.
        ErrorKind::Unsupported
    } else if n == 127 && delete_helper_missing(stderr) {
        ErrorKind::Unsupported
    } else {
        classify_message(stderr)
    };
    let message = if tail.is_empty() {
        format!("Delete failed (exit {n})")
    } else {
        tail
    };
    BrowserError::new(kind, message).with_agent_rc(n)
}

/// Delete `paths` (absolute, parent-resolved by the caller's guards) through
/// `agent.pl`'s handle-pinned `delete` verb (Audit Bugs #2 & #3): collects
/// kernel `(dev, ino)` of `$HOME` and all ancestors up to `/`, validates every
/// target and descended directory non-followingly before removing anything
/// (refusing with exit 5 and zero deletions on any match), and removes contents
/// strictly through held directory handles.
pub async fn agent_delete(t: &dyn SftpTransport, paths: &[String]) -> Result<(), BrowserError> {
    agent_delete_with_timeout(t, paths, DELETE_WAIT).await
}

/// Delete `paths` with ONE overall deadline covering `open_exec`, `write_all`,
/// `close_stdin`, and `wait_exit`, followed by bounded cleanup on timeout
/// (Holistic Finding #11). Once the helper has started, timeouts always return
/// `ErrorKind::Unreachable` (never `Unsupported`).
pub(crate) async fn agent_delete_with_timeout(
    t: &dyn SftpTransport,
    paths: &[String],
    overall_wait: Duration,
) -> Result<(), BrowserError> {
    if paths.is_empty() {
        return Ok(());
    }
    let count_str = paths.len().to_string();
    let mut fields: Vec<&str> = Vec::with_capacity(paths.len() + 1);
    fields.push(&count_str);
    for p in paths {
        if !p.starts_with('/') {
            return Err(BrowserError::other(format!(
                "the delete re-check needs absolute paths (got {p:?})"
            )));
        }
        check_field(p)?;
        fields.push(p.as_str());
    }
    let payload = agent_stdin_prefix("delete", &fields)?;
    let deadline = tokio::time::Instant::now() + overall_wait;
    let remaining = || deadline.saturating_duration_since(tokio::time::Instant::now());

    let mut ch = match tokio::time::timeout(remaining(), t.open_exec(AGENT_CMD)).await {
        Ok(res) => res?,
        Err(_) => {
            return Err(BrowserError::new(
                ErrorKind::Unreachable,
                "timed out starting the remote delete helper",
            ));
        }
    };

    // Helper has now started — any write/EOF/exit error must collect bounded
    // exit status + stderr (Audit Bug #15: russh reports `"channel closed"` /
    // `SendError` rather than `"Broken pipe"`), and timeouts report unknown/
    // potentially partial deletion.
    let write_res = tokio::time::timeout(remaining(), ch.write_all(&payload)).await;
    let timed_out_io = match write_res {
        Ok(Ok(())) => match tokio::time::timeout(remaining(), ch.close_stdin()).await {
            Ok(Ok(())) => false,
            Ok(Err(e)) if is_broken_pipe(&e) => false,
            Ok(Err(orig)) => {
                let rc = ch.wait_exit(CLEANUP_WAIT).await;
                let stderr = ch.stderr_tail();
                if rc == Some(0) && stderr.trim().is_empty() {
                    return Ok(());
                }
                if rc.is_some_and(|c| c != 0) || !stderr.trim().is_empty() {
                    return Err(classify_delete_failure(rc, &stderr));
                }
                return Err(orig);
            }
            Err(_) => true,
        },
        Ok(Err(orig)) => {
            let _ = tokio::time::timeout(CLEANUP_WAIT, ch.close_stdin()).await;
            let rc = ch.wait_exit(CLEANUP_WAIT).await;
            let stderr = ch.stderr_tail();
            if rc.is_some_and(|c| c != 0) || !stderr.trim().is_empty() {
                return Err(classify_delete_failure(rc, &stderr));
            }
            return Err(orig);
        }
        Err(_) => true,
    };

    if timed_out_io {
        let _ = tokio::time::timeout(CLEANUP_WAIT, ch.close_stdin()).await;
        let rc = ch.wait_exit(CLEANUP_WAIT).await;
        let stderr = ch.stderr_tail();
        return Err(classify_delete_failure(
            if rc == Some(0) { None } else { rc },
            &stderr,
        ));
    }

    let rc = ch.wait_exit(remaining()).await;
    let stderr = ch.stderr_tail();
    match rc {
        Some(0) => Ok(()),
        other => Err(classify_delete_failure(other, &stderr)),
    }
}

/// Pure mapping of `agent.pl`'s `cmd_rename` exit status (Audit Bug #5):
///   - `Some(17)` -> `Exists` (`new_name` already exists, never replaced)
///   - `Some(22)` -> `Other` (filesystem lacks atomic no-replace rename; refused)
///   - `Some(9)`  -> `Unsupported` with `agent_rc = 9` (Perl < 5.22 -> cache downgrade)
///   - `Some(127)` with missing-helper stderr -> `Unsupported`
///   - `None`     -> `Unreachable`
pub fn classify_rename_failure(rc: Option<u32>, stderr: &str, new_name: &str) -> BrowserError {
    let tail: String = stderr
        .lines()
        .rfind(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim()
        .chars()
        .take(300)
        .collect();
    let Some(n) = rc else {
        let message = if tail.is_empty() {
            "timed out waiting for the remote rename helper".to_string()
        } else {
            format!("timed out waiting for the remote rename helper: {tail}")
        };
        return BrowserError::new(ErrorKind::Unreachable, message);
    };
    match n {
        17 => BrowserError::new(ErrorKind::Exists, format!("{new_name} already exists"))
            .with_agent_rc(17),
        22 => BrowserError::new(
            ErrorKind::Other,
            "this remote disk can't rename atomically without replacing — rename refused",
        )
        .with_agent_rc(22),
        9 => BrowserError::new(
            ErrorKind::Unsupported,
            if tail.is_empty() {
                "perl here is too old (needs 5.22 or newer)".to_string()
            } else {
                tail
            },
        )
        .with_agent_rc(9),
        127 if delete_helper_missing(stderr) => BrowserError::new(
            ErrorKind::Unsupported,
            if tail.is_empty() {
                "the remote perl rename helper is unavailable".to_string()
            } else {
                tail
            },
        )
        .with_agent_rc(127),
        _ => {
            let kind = classify_message(stderr);
            let message = if tail.is_empty() {
                format!("Rename failed (exit {n})")
            } else {
                tail
            };
            BrowserError::new(kind, message).with_agent_rc(n)
        }
    }
}

/// Atomic no-replace POSIX remote rename through `agent.pl`'s `rename` verb
/// (`renameat2(RENAME_NOREPLACE)` on Linux / `renameatx_np(RENAME_EXCL)` on macOS;
/// Audit Bug #5). Never replaces an existing target.
pub async fn agent_rename(
    t: &dyn SftpTransport,
    dir: &str,
    old_name: &str,
    new_name: &str,
) -> Result<(), BrowserError> {
    agent_rename_with_timeout(t, dir, old_name, new_name, STREAM_IO_WAIT).await
}

pub(crate) async fn agent_rename_with_timeout(
    t: &dyn SftpTransport,
    dir: &str,
    old_name: &str,
    new_name: &str,
    overall_wait: Duration,
) -> Result<(), BrowserError> {
    if !dir.starts_with('/') {
        return Err(BrowserError::other(format!(
            "the remote rename helper needs an absolute directory path (got {dir:?})"
        )));
    }
    let payload = agent_stdin_prefix("rename", &[dir, old_name, new_name])?;
    let deadline = tokio::time::Instant::now() + overall_wait;
    let remaining = || deadline.saturating_duration_since(tokio::time::Instant::now());

    let mut ch = match tokio::time::timeout(remaining(), t.open_exec(AGENT_CMD)).await {
        Ok(res) => res?,
        Err(_) => {
            return Err(BrowserError::new(
                ErrorKind::Unreachable,
                "timed out starting the remote rename helper",
            ));
        }
    };

    let write_res = tokio::time::timeout(remaining(), ch.write_all(&payload)).await;
    let timed_out_io = match write_res {
        Ok(Ok(())) => match tokio::time::timeout(remaining(), ch.close_stdin()).await {
            Ok(Ok(())) => false,
            Ok(Err(e)) if is_broken_pipe(&e) => false,
            Ok(Err(orig)) => {
                let rc = ch.wait_exit(CLEANUP_WAIT).await;
                let stderr = ch.stderr_tail();
                if rc == Some(0) && stderr.trim().is_empty() {
                    return Ok(());
                }
                if rc.is_some_and(|c| c != 0) || !stderr.trim().is_empty() {
                    return Err(classify_rename_failure(rc, &stderr, new_name));
                }
                return Err(orig);
            }
            Err(_) => true,
        },
        Ok(Err(orig)) => {
            let _ = tokio::time::timeout(CLEANUP_WAIT, ch.close_stdin()).await;
            let rc = ch.wait_exit(CLEANUP_WAIT).await;
            let stderr = ch.stderr_tail();
            if rc.is_some_and(|c| c != 0) || !stderr.trim().is_empty() {
                return Err(classify_rename_failure(rc, &stderr, new_name));
            }
            return Err(orig);
        }
        Err(_) => true,
    };

    if timed_out_io {
        let _ = tokio::time::timeout(CLEANUP_WAIT, ch.close_stdin()).await;
        let rc = ch.wait_exit(CLEANUP_WAIT).await;
        let stderr = ch.stderr_tail();
        return Err(classify_rename_failure(
            if rc == Some(0) { None } else { rc },
            &stderr,
            new_name,
        ));
    }

    let rc = ch.wait_exit(remaining()).await;
    let stderr = ch.stderr_tail();
    match rc {
        Some(0) => Ok(()),
        other => Err(classify_rename_failure(other, &stderr, new_name)),
    }
}

/// Parse the NUL-terminated `<avail>\0<total>\0` output of the `space` verb.
#[allow(dead_code)]
pub(crate) fn parse_space_reply(out: &[u8]) -> Result<AgentSpace, BrowserError> {
    let mut parts = out.split(|&b| b == 0);
    let avail_raw = parts
        .next()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| BrowserError::other("remote free-space reply was empty"))?;
    let total_raw = parts
        .next()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| BrowserError::other("remote free-space reply missed total bytes"))?;
    let available_bytes = std::str::from_utf8(avail_raw)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .ok_or_else(|| {
            BrowserError::other("remote free-space reply had invalid available bytes")
        })?;
    let total_bytes = std::str::from_utf8(total_raw)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .ok_or_else(|| BrowserError::other("remote free-space reply had invalid total bytes"))?;
    Ok(AgentSpace {
        available_bytes,
        total_bytes,
    })
}

/// v2: query available and total bytes on the filesystem containing `dir`
/// through `agent.pl`'s `space` verb.
#[allow(dead_code)]
pub async fn agent_space_info(
    t: &dyn SftpTransport,
    dir: &str,
) -> Result<AgentSpace, BrowserError> {
    agent_space_info_with_timeout(t, dir, PROBE_WAIT).await
}

/// v2: query available bytes on the filesystem containing `dir` through
/// `agent.pl`'s `space` verb (pre-flight helper for Wave 2 `p2-engine`).
#[allow(dead_code)]
pub async fn agent_free_space(t: &dyn SftpTransport, dir: &str) -> Result<u64, BrowserError> {
    Ok(agent_space_info(t, dir).await?.available_bytes)
}

#[allow(dead_code)]
pub(crate) async fn agent_space_info_with_timeout(
    t: &dyn SftpTransport,
    dir: &str,
    overall_wait: Duration,
) -> Result<AgentSpace, BrowserError> {
    if !dir.starts_with('/') {
        return Err(BrowserError::other(format!(
            "the remote free-space helper needs an absolute directory path (got {dir:?})"
        )));
    }
    let payload = agent_stdin_prefix("space", &[dir])?;
    let deadline = tokio::time::Instant::now() + overall_wait;
    let remaining = || deadline.saturating_duration_since(tokio::time::Instant::now());

    let mut ch = match tokio::time::timeout(remaining(), t.open_exec(AGENT_CMD)).await {
        Ok(res) => res?,
        Err(_) => {
            return Err(BrowserError::new(
                ErrorKind::Unreachable,
                "timed out starting the remote free-space helper",
            ));
        }
    };
    let write_res = tokio::time::timeout(remaining(), ch.write_all(&payload)).await;
    match write_res {
        Ok(Ok(())) => {
            if let Ok(Err(e)) = tokio::time::timeout(remaining(), ch.close_stdin()).await {
                if !is_broken_pipe(&e) {
                    let rc = ch.wait_exit(CLEANUP_WAIT).await;
                    let stderr = ch.stderr_tail();
                    if rc.is_some_and(|c| c != 0) || !stderr.trim().is_empty() {
                        return Err(classify_agent_failure(rc, &stderr));
                    }
                    return Err(e);
                }
            }
        }
        Ok(Err(orig)) => {
            let _ = tokio::time::timeout(CLEANUP_WAIT, ch.close_stdin()).await;
            let rc = ch.wait_exit(CLEANUP_WAIT).await;
            let stderr = ch.stderr_tail();
            if rc.is_some_and(|c| c != 0) || !stderr.trim().is_empty() {
                return Err(classify_agent_failure(rc, &stderr));
            }
            return Err(orig);
        }
        Err(_) => {
            let _ = tokio::time::timeout(CLEANUP_WAIT, ch.close_stdin()).await;
            let _ = ch.wait_exit(CLEANUP_WAIT).await;
            return Err(BrowserError::new(
                ErrorKind::Unreachable,
                "timed out writing to the remote free-space helper",
            ));
        }
    }
    let mut out = Vec::new();
    let mut buf = [0u8; 256];
    loop {
        let rem = remaining();
        if rem.is_zero() {
            return Err(BrowserError::new(
                ErrorKind::Unreachable,
                "timed out reading remote free-space reply",
            ));
        }
        match tokio::time::timeout(rem, ch.read(&mut buf)).await {
            Ok(Ok(0)) => break,
            Ok(Ok(n)) => {
                if out.len() + n > 256 {
                    return Err(BrowserError::other(
                        "remote free-space reply exceeded protocol cap",
                    ));
                }
                out.extend_from_slice(&buf[..n]);
            }
            Ok(Err(e)) => return Err(e),
            Err(_) => {
                return Err(BrowserError::new(
                    ErrorKind::Unreachable,
                    "timed out reading remote free-space reply",
                ));
            }
        }
    }
    let rc = ch.wait_exit(remaining().max(Duration::from_secs(1))).await;
    let stderr = ch.stderr_tail();
    match rc {
        Some(0) => parse_space_reply(&out),
        other => Err(classify_agent_failure(other, &stderr)),
    }
}

/// EPIPE / channel-close from an exec child's closed stdin. `ExecChannel`
/// flattens the io::Error into the message, so detect both unix EPIPE and
/// russh `ChannelTx`'s `"channel closed"` rendering (Audit Bug #15).
fn is_broken_pipe(e: &BrowserError) -> bool {
    e.message.contains("Broken pipe")
        || e.message.contains("os error 32")
        || e.message.contains("channel closed")
}

// ---------------------------------------------------------------------------
// Loopback harness (test-only): the vendored agent as a LOCAL child process
// with the exact same NUL-framed stdin/stdout protocol used over SSH. The
// protocol is the contract — this proves framing, placement, cleanup and
// the delete re-check against the real perl (dev-Mac perl v5.34.1) with no
// SSH server and no fleet host in sight.
// ---------------------------------------------------------------------------

#[cfg(all(test, unix))]
pub mod loopback {
    use super::*;
    use std::process::Stdio;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::process::{Child, ChildStdin, ChildStdout, Command};

    /// Safety bound on joining the stderr-drain task inside `wait_exit`.
    /// The child's exit EOFs the stderr pipe, so the drain always ends on
    /// its own; this only guards a pathological case (never observed).
    const STDERR_DRAIN_BOUND: Duration = Duration::from_secs(2);

    /// Loopback only: pick a perl whose build HAS `syscall` (Config
    /// `d_syscall=define`). Homebrew perl 5.44 (default on GitHub macos
    /// runners) is built without it; the system perl has it. Override with
    /// TAILDROP_LOOPBACK_PERL. Falls back to `perl` so a genuinely
    /// incapable machine surfaces the interpreter's real error.
    pub fn loopback_perl() -> String {
        if let Ok(p) = std::env::var("TAILDROP_LOOPBACK_PERL") {
            if !p.is_empty() {
                return p;
            }
        }
        for cand in ["/usr/bin/perl", "perl"] {
            let capable = std::process::Command::new(cand)
                .args([
                    "-MConfig",
                    "-e",
                    "exit(($Config{d_syscall}//q{}) eq 'define' ? 0 : 1)",
                ])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if capable {
                return cand.to_string();
            }
        }
        "perl".to_string()
    }

    /// Test-only channel wrapper: the payload write fails EPIPE immediately,
    /// everything else delegates to the real loopback child.
    struct WriteEpipeChannel(Box<dyn ExecChannel>);

    #[async_trait]
    impl ExecChannel for WriteEpipeChannel {
        async fn write_all(&mut self, _data: &[u8]) -> Result<(), BrowserError> {
            Err(BrowserError::other(
                "agent stream write: Broken pipe (os error 32)",
            ))
        }
        async fn read(&mut self, buf: &mut [u8]) -> Result<usize, BrowserError> {
            self.0.read(buf).await
        }
        async fn close_stdin(&mut self) -> Result<(), BrowserError> {
            self.0.close_stdin().await
        }
        async fn wait_exit(&mut self, timeout: Duration) -> Option<u32> {
            self.0.wait_exit(timeout).await
        }
        fn stderr_tail(&self) -> String {
            self.0.stderr_tail()
        }
    }

    /// An `ExecChannel` backed by a local `sh -c <cmd>` child. Same framing,
    /// same lifecycle: stdin writes, stdout replies, capped stderr drain,
    /// EOF-by-drop, bounded wait.
    pub struct LocalExecChannel {
        child: Child,
        stdin: Option<ChildStdin>,
        stdout: Option<ChildStdout>,
        stderr: Arc<Mutex<Vec<u8>>>,
        /// JoinHandle of the spawned stderr drain. `wait_exit` joins it
        /// before returning, so a `stderr_tail()` read after the wait can
        /// never race a still-running drain (F-1: flaky delete tests).
        stderr_drain: Option<tokio::task::JoinHandle<()>>,
        exit: Option<u32>,
    }

    impl LocalExecChannel {
        pub async fn spawn(cmd: &str) -> Result<Box<dyn ExecChannel>, BrowserError> {
            Self::spawn_opts(cmd, None, None).await
        }

        /// `path`: override the child's PATH (`Some("")` = perl-missing
        /// host simulation). `home`: override $HOME (the delete script
        /// guards against the PHYSICAL home).
        pub async fn spawn_opts(
            cmd: &str,
            path: Option<&str>,
            home: Option<&str>,
        ) -> Result<Box<dyn ExecChannel>, BrowserError> {
            // Loopback-only interpreter resolution. GitHub macos runners put
            // Homebrew perl 5.44 first in PATH, and that build has NO syscall
            // ("The syscall function is unimplemented") — the vendored
            // agent's renameat(2) syscall needs it. The system perl
            // (/usr/bin/perl) has it. Production AGENT_CMD is untouched;
            // this only picks the interpreter for the local test child.
            // `path: Some(_)` simulates a foreign PATH (perl-missing probe)
            // and must keep the literal command.
            let cmd_owned;
            let cmd = if path.is_none() && cmd.starts_with("perl ") {
                cmd_owned = format!("{}{}", loopback_perl(), &cmd["perl".len()..]);
                &cmd_owned[..]
            } else {
                cmd
            };
            let mut c = Command::new("/bin/sh");
            c.arg("-c").arg(cmd);
            c.stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            if let Some(p) = path {
                c.env("PATH", p);
            }
            if let Some(h) = home {
                c.env("HOME", h);
            }
            let mut child = c
                .spawn()
                .map_err(|e| BrowserError::unsupported(format!("exec spawn refused: {e}")))?;
            let stderr = Arc::new(Mutex::new(Vec::new()));
            let stderr_drain = {
                // Drain stderr concurrently (capped) so a chatty child can
                // never deadlock on a full pipe. `wait_exit` JOINS this task
                // before returning, so `stderr_tail()` read after the wait
                // always sees the complete tail (F-1).
                let mut es = child.stderr.take().expect("stderr piped");
                let sink = Arc::clone(&stderr);
                Some(tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    loop {
                        match es.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                let mut g = sink.lock().unwrap_or_else(|p| p.into_inner());
                                let room = STDERR_CAP.saturating_sub(g.len());
                                g.extend_from_slice(&buf[..n.min(room)]);
                                if room == 0 {
                                    break;
                                }
                            }
                        }
                    }
                }))
            };
            Ok(Box::new(Self {
                stdin: child.stdin.take(),
                stdout: child.stdout.take(),
                child,
                stderr,
                stderr_drain,
                exit: None,
            }))
        }
    }

    #[async_trait]
    impl ExecChannel for LocalExecChannel {
        async fn write_all(&mut self, data: &[u8]) -> Result<(), BrowserError> {
            let si = self.stdin.as_mut().ok_or_else(|| {
                BrowserError::other("the remote helper's input is already closed")
            })?;
            si.write_all(data)
                .await
                .map_err(|e| BrowserError::other(format!("agent stream write: {e}")))?;
            si.flush()
                .await
                .map_err(|e| BrowserError::other(format!("agent stream flush: {e}")))
        }
        async fn read(&mut self, buf: &mut [u8]) -> Result<usize, BrowserError> {
            match self.stdout.as_mut() {
                None => Ok(0),
                Some(so) => so
                    .read(buf)
                    .await
                    .map_err(|e| BrowserError::other(format!("agent reply read: {e}"))),
            }
        }
        async fn close_stdin(&mut self) -> Result<(), BrowserError> {
            self.stdin = None; // drop closes the pipe → the child sees EOF
            Ok(())
        }
        async fn wait_exit(&mut self, timeout: Duration) -> Option<u32> {
            if let Some(rc) = self.exit {
                return Some(rc);
            }
            let status = match tokio::time::timeout(timeout, self.child.wait()).await {
                Ok(Ok(st)) => {
                    // A signalled exit has no code; map it to 255 so callers
                    // still see "exited, not the success contract".
                    let rc = st.code().map(|c| c as u32).unwrap_or(255);
                    self.exit = Some(rc);
                    Some(rc)
                }
                Ok(Err(_)) => None,
                Err(_) => {
                    let _ = self.child.start_kill();
                    None
                }
            };
            // The child has exited (or was just killed): the stderr pipe
            // EOFs, so the drain task necessarily finishes. Join it BEFORE
            // returning so every `stderr_tail()` read after `wait_exit` is
            // deterministic (F-1: the spawned drain used to race the
            // assertions under parallel suite load). The bound is pure
            // safety; abort so a wedged drain can never hang the harness.
            if let Some(mut h) = self.stderr_drain.take() {
                if tokio::time::timeout(STDERR_DRAIN_BOUND, &mut h)
                    .await
                    .is_err()
                {
                    h.abort();
                }
            }
            status
        }
        fn stderr_tail(&self) -> String {
            self.stderr
                .lock()
                .map(|g| String::from_utf8_lossy(&g).into_owned())
                .unwrap_or_default()
        }
    }

    /// The transport double for loopback tests: only `open_exec` (and the
    /// cap) are real; every SFTP verb refuses — the agent lane must never
    /// touch SFTP for staging, placement or cleanup.
    pub struct LoopTransport {
        exts: std::collections::BTreeMap<String, String>,
        pub exec_opens: Arc<std::sync::atomic::AtomicU64>,
        pub refuse_exec: bool,
        pub path_override: Option<String>,
        pub home_override: Option<String>,
        /// Test-only: the payload write fails EPIPE immediately (the child
        /// already exited before consuming stdin — the ubuntu CI race).
        pub epipe_on_write: bool,
    }

    impl LoopTransport {
        pub fn new() -> Self {
            Self {
                exts: Default::default(),
                exec_opens: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                refuse_exec: false,
                path_override: None,
                home_override: None,
                epipe_on_write: false,
            }
        }
        pub fn exec_opens(&self) -> u64 {
            self.exec_opens.load(std::sync::atomic::Ordering::SeqCst)
        }
        fn no_sftp<T>() -> Result<T, BrowserError> {
            Err(BrowserError::unsupported(
                "the loopback agent lane never uses SFTP",
            ))
        }
    }

    impl Default for LoopTransport {
        fn default() -> Self {
            Self::new()
        }
    }

    #[async_trait]
    impl SftpTransport for LoopTransport {
        async fn realpath(&self, _path: &str) -> Result<String, BrowserError> {
            Self::no_sftp()
        }
        async fn read_dir(
            &self,
            _path: &str,
        ) -> Result<Vec<crate::browser::transport::RemoteNode>, BrowserError> {
            Self::no_sftp()
        }
        async fn stat(
            &self,
            _path: &str,
        ) -> Result<Option<crate::browser::transport::RemoteNode>, BrowserError> {
            Self::no_sftp()
        }
        async fn lstat(
            &self,
            _path: &str,
        ) -> Result<Option<crate::browser::transport::RemoteNode>, BrowserError> {
            Self::no_sftp()
        }
        async fn mkdir(&self, _path: &str, _perm: u32) -> Result<(), BrowserError> {
            Self::no_sftp()
        }
        async fn remove_file(&self, _path: &str) -> Result<(), BrowserError> {
            Self::no_sftp()
        }
        async fn remove_dir(&self, _path: &str) -> Result<(), BrowserError> {
            Self::no_sftp()
        }
        async fn rename(&self, _from: &str, _to: &str) -> Result<(), BrowserError> {
            Self::no_sftp()
        }
        async fn posix_rename(&self, _from: &str, _to: &str) -> Result<(), BrowserError> {
            Self::no_sftp()
        }
        async fn hardlink(&self, _from: &str, _to: &str) -> Result<(), BrowserError> {
            Self::no_sftp()
        }
        async fn symlink(&self, _target: &str, _path: &str) -> Result<(), BrowserError> {
            Self::no_sftp()
        }
        async fn read_link(&self, _path: &str) -> Result<String, BrowserError> {
            Self::no_sftp()
        }
        async fn open_read(
            &self,
            _path: &str,
        ) -> Result<Box<dyn crate::browser::transport::RemoteReader>, BrowserError> {
            Self::no_sftp()
        }
        async fn create_exclusive(
            &self,
            _path: &str,
            _perm: u32,
        ) -> Result<Box<dyn crate::browser::transport::RemoteWriter>, BrowserError> {
            Self::no_sftp()
        }
        async fn set_attrs(
            &self,
            _path: &str,
            _mode: Option<u32>,
            _mtime: Option<i64>,
        ) -> Result<(), BrowserError> {
            Self::no_sftp()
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
        fn agent_cap(&self) -> AgentCap {
            AgentCap::PerlExec
        }
        async fn open_exec(&self, cmd: &str) -> Result<Box<dyn ExecChannel>, BrowserError> {
            if self.refuse_exec {
                return Err(BrowserError::unsupported("exec refused (loopback)"));
            }
            self.exec_opens
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let ch = LocalExecChannel::spawn_opts(
                cmd,
                self.path_override.as_deref(),
                self.home_override.as_deref(),
            )
            .await?;
            if self.epipe_on_write {
                return Ok(Box::new(WriteEpipeChannel(ch)));
            }
            Ok(ch)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- pure protocol / framing -----------------------------------------

    #[test]
    fn agent_cmd_is_plugin_exact() {
        // Byte-identical to bin/tailfiles:1264-1265 (AGENT_CMD).
        assert_eq!(
            AGENT_CMD,
            "perl -e 'my $n = <STDIN>; defined $n or exit 2; read(STDIN, my $c, $n) == $n or exit 2; eval $c; die $@ if $@; exit 0'"
        );
    }

    #[test]
    fn stdin_prefix_matches_plugin_agent_input() {
        // Plugin agent_input (POSIX branch): str(len(code)) + "\n" + code +
        // each field NUL-terminated — measured on the code AS SENT.
        let fields = [
            "recv",
            "/dst dir",
            ".tailfiles-incoming-0123456789abcdef",
            "keep",
        ];
        let prefix = agent_stdin_prefix(fields[0], &fields[1..]).unwrap();
        let code = AGENT_PL.as_bytes();
        let header = format!("{}\n", code.len());
        assert!(prefix.starts_with(header.as_bytes()));
        let rest = &prefix[header.len()..];
        assert!(rest.starts_with(code));
        let after = &rest[code.len()..];
        let mut expected: Vec<u8> = Vec::new();
        for f in fields {
            expected.extend_from_slice(f.as_bytes());
            expected.push(0);
        }
        assert_eq!(after, expected.as_slice());
    }

    #[test]
    fn framing_refuses_nul_and_oversize_fields() {
        assert!(agent_stdin_prefix("recv", &["/ok", "bad\u{0}field"]).is_err());
        assert!(agent_stdin_prefix("recv", &["x".repeat(MAX_FIELD_BYTES + 1).as_str()]).is_err());
        assert!(d_record("a\u{0}b", 0o755, 0).is_err());
        assert!(f_record("ok", 0o644, 0, 1).is_ok());
        assert!(l_record("ok", "tar\u{0}get").is_err());
    }

    #[test]
    fn record_shapes_are_exact() {
        // Wire fields are DECIMAL ASCII (perl stringifies numbers as
        // decimal; the recv side re-masks with `& 0777`).
        assert_eq!(
            d_record("d", 0o755, 17).unwrap(),
            [b"Dd\0".as_slice(), b"493\0".as_slice(), b"17\0".as_slice()].concat(),
            "0o755 travels as decimal 493"
        );
        assert_eq!(
            f_record("f.txt", 0o1644, 18, 99).unwrap(),
            [
                b"Ff.txt\0".as_slice(),
                b"420\0".as_slice(),
                b"18\0".as_slice(),
                b"99\0".as_slice()
            ]
            .concat(),
            "F masks the mode to 0777 (W1: setuid/setgid/sticky never travel); 0o644 = 420"
        );
        assert_eq!(l_record("l", "t").unwrap(), b"Ll\0t\0".to_vec());
    }

    #[test]
    fn posix_delete_cmd_is_the_plugin_wrap() {
        let cmd = posix_delete_cmd();
        let script = POSIX_DELETE_SCRIPT.trim_end_matches('\n');
        assert!(cmd.starts_with("xargs -0 sh -c '"));
        assert!(cmd.ends_with("' sh"));
        assert!(!script.contains('\''), "the sh -c wrap needs no escaping");
        assert_eq!(
            cmd,
            format!("xargs -0 sh -c '{script}' sh"),
            "plugin POSIX_DELETE_CMD shape (bin/tailfiles:2573)"
        );
    }

    #[test]
    fn probe_exit_classification() {
        assert_eq!(
            classify_probe_result(Some(0), "TAILDROP_PERL_OK_V1\n"),
            AgentCap::PerlExec
        );
        assert_eq!(
            classify_probe_result(Some(0), "TAILDROP_PERL_OK_V1\r\n"),
            AgentCap::PerlExec
        );
        // Exit 2 (AGENT_CMD EOF/short read) must NEVER classify as PerlExec (Bug #35).
        assert_eq!(classify_probe_result(Some(2), ""), AgentCap::ExecNoPerl);
        assert_eq!(
            classify_probe_result(Some(2), "TAILDROP_PERL_OK_V1\n"),
            AgentCap::ExecNoPerl
        );
        assert_eq!(classify_probe_result(Some(127), ""), AgentCap::ExecNoPerl);
        assert_eq!(classify_probe_result(Some(0), ""), AgentCap::ExecNoPerl);
        assert_eq!(classify_probe_result(Some(9), ""), AgentCap::ExecNoPerl);
        assert_eq!(classify_probe_result(Some(126), ""), AgentCap::ExecNoPerl);
        assert_eq!(classify_probe_result(None, ""), AgentCap::SftpOnly);
    }

    #[test]
    fn agent_failure_classification() {
        // The plugin's agent_fail contract: classify the stderr text.
        let e = classify_agent_failure(Some(3), "Can't write to /dst (File exists)\n");
        assert_eq!(e.kind, ErrorKind::Exists, "{e:?}");
        assert!(e.message.contains("exit 3"), "{e:?}");
        let e = classify_agent_failure(Some(1), "Can't create x (Permission denied)\n");
        assert_eq!(e.kind, ErrorKind::Denied, "{e:?}");
        let e = classify_agent_failure(Some(9), "perl here is too old (needs 5.22 or newer)\n");
        assert_eq!(e.kind, ErrorKind::Unsupported, "{e:?}");
        let e = classify_agent_failure(Some(6), "docs/x changed while copying\n");
        assert_eq!(e.kind, ErrorKind::Other, "{e:?}");
        // No stderr, no exit code: honest generic message, never a guess.
        let e = classify_agent_failure(None, "");
        assert_eq!(e.kind, ErrorKind::Other);
        assert!(e.message.contains("stopped early"), "{e:?}");
        assert!(e.message.contains("no exit code"), "{e:?}");
        // Only the LAST non-empty stderr line rides along (capped 300 chars).
        let e = classify_agent_failure(Some(2), "noise\nshort input\n");
        assert!(e.message.starts_with("short input"), "{e:?}");
    }

    /// S-3: every delete-failure shape the brief pins — the command-not-found
    /// arm (all three real shell spellings), the rc-127-with-unrelated-stderr
    /// arm (typed error, NEVER a fallback), and the refusal arm (Denied,
    /// never a fallback — Codie's multi-path probe pinned no-double-delete).
    #[test]
    fn delete_failure_classification_shapes() {
        // rc 127 + the helper's not-found shape → Unsupported (SFTP-walk
        // fallback arm). Observed spellings per shell:
        for stderr in [
            "/bin/sh: xargs: No such file or directory\n", // bash-as-sh (macOS)
            "sh: 1: xargs: not found\n",                   // dash (Linux /bin/sh)
            "zsh:1: command not found: xargs\n",           // zsh
        ] {
            let e = classify_delete_failure(Some(127), stderr);
            assert_eq!(
                e.kind,
                ErrorKind::Unsupported,
                "{stderr:?} must map to the fallback arm: {e:?}"
            );
        }
        // rc 127 with UNRELATED stderr → typed error, never the fallback.
        let e = classify_delete_failure(Some(127), "the helper exploded weirdly\n");
        assert_eq!(e.kind, ErrorKind::Other, "{e:?}");
        // A not-found spelling WITHOUT the helper mention → not the shape.
        let e = classify_delete_failure(Some(127), "config.json: not found\n");
        assert_eq!(e.kind, ErrorKind::Notfound, "{e:?}");
        assert!(!delete_helper_missing("config.json: not found"));
        // The not-found shape WITHOUT rc 127 → stays a typed error.
        let e = classify_delete_failure(Some(1), "/bin/sh: xargs: No such file or directory\n");
        assert_eq!(e.kind, ErrorKind::Notfound, "{e:?}");
        // REFUSALS are never a fallback, whatever the rc (Codie probe pin):
        let e = classify_delete_failure(Some(5), "Refusing to delete /home/u/x (home inside)\n");
        assert_eq!(e.kind, ErrorKind::Denied, "{e:?}");
        let e = classify_delete_failure(Some(1), "Refusing to delete /private/tmp/home\n");
        assert_eq!(e.kind, ErrorKind::Denied, "{e:?}");
        // A refusal wins even in a bizarre rc-127 + not-found combination.
        let e = classify_delete_failure(
            Some(127),
            "Refusing to delete /home/u\nsh: xargs: not found\n",
        );
        assert_eq!(e.kind, ErrorKind::Denied, "{e:?}");
        // Unresolvable home → Denied (fail closed).
        let e = classify_delete_failure(Some(1), "cannot resolve the home folder\n");
        assert_eq!(e.kind, ErrorKind::Denied, "{e:?}");
        // Holistic #12: No exit code → Unreachable with honest unknown/partial
        // deletion wording (never falsely claiming "nothing was deleted") and
        // preserving useful stderr tail.
        let e = classify_delete_failure(None, "rm: removing child\n");
        assert_eq!(e.kind, ErrorKind::Unreachable, "{e:?}");
        assert!(e.message.contains("may already have been deleted"), "{e:?}");
        assert!(e.message.contains("rm: removing child"), "{e:?}");
        assert!(
            !e.message.contains("nothing was deleted"),
            "absent exit status after start must never claim nothing was deleted: {e:?}"
        );
        // Empty stderr keeps the exit code visible; a tail rides along.
        let e = classify_delete_failure(Some(127), "");
        assert_eq!(e.message, "Delete failed (exit 127)");
        let e = classify_delete_failure(Some(1), "noise\nrm: /x/y: Permission denied\n");
        assert_eq!(e.kind, ErrorKind::Denied, "{e:?}");
        assert_eq!(e.message, "rm: /x/y: Permission denied");
    }

    #[test]
    fn cap_cache_is_per_host_account_and_invalidates() {
        let c = AgentCapCache::new();
        assert_eq!(c.get("h", "alice"), None);
        c.put("h", "alice", AgentCap::PerlExec);
        c.put("h", "bob", AgentCap::ExecNoPerl);
        c.put("h2", "alice", AgentCap::SftpOnly);
        assert_eq!(c.get("h", "alice"), Some(AgentCap::PerlExec));
        assert_eq!(c.get("h", "bob"), Some(AgentCap::ExecNoPerl));
        c.invalidate_host("h");
        assert_eq!(c.get("h", "alice"), None);
        assert_eq!(c.get("h", "bob"), None);
        assert_eq!(
            c.get("h2", "alice"),
            Some(AgentCap::SftpOnly),
            "invalidate is host-scoped only"
        );
        // A host name can't prefix-collide into another host's entries.
        c.put("host", "u", AgentCap::PerlExec);
        c.invalidate_host("hos");
        assert_eq!(c.get("host", "u"), Some(AgentCap::PerlExec));
    }

    /// S-1: the rc-9 "perl too old" marker is exit-code typed (never
    /// text-sniffed), and the self-heal downgrade is scoped + monotonic.
    #[test]
    fn perl_too_old_marker_and_cache_self_heal() {
        // The rc-9 typed Unsupported carries the marker.
        let e9 = classify_agent_failure(Some(9), "perl here is too old (needs 5.22 or newer)\n");
        assert_eq!(e9.kind, ErrorKind::Unsupported);
        assert!(is_perl_too_old(&e9), "{e9:?}");
        // Nothing else does — same text, different/absent rc: not the marker.
        assert!(!is_perl_too_old(&classify_agent_failure(
            Some(3),
            "Can't open dst (File exists)\n"
        )));
        assert!(!is_perl_too_old(&classify_agent_failure(
            Some(1),
            "perl here is too old\n"
        )));
        assert!(!is_perl_too_old(&classify_agent_failure(
            None,
            "perl here is too old\n"
        )));
        assert!(!is_perl_too_old(&BrowserError::unsupported(
            "perl here is too old (needs 5.22 or newer)"
        )));
        // Delete failures carry their exit code too (the marker needs BOTH
        // rc 9 AND the Unsupported kind — a random rc-9 delete stays out).
        let d9 = classify_delete_failure(Some(9), "whatever happened\n");
        assert_eq!(d9.agent_rc, Some(9));
        assert!(!is_perl_too_old(&d9), "{d9:?}");

        // The downgrade: PerlExec → ExecNoPerl, scoped to host+account.
        let c = AgentCapCache::new();
        c.put("h", "alice", AgentCap::PerlExec);
        c.put("h", "bob", AgentCap::PerlExec);
        c.put("h2", "alice", AgentCap::PerlExec);
        c.downgrade_on_perl_too_old("h", "alice", &e9);
        assert_eq!(
            c.get("h", "alice"),
            Some(AgentCap::ExecNoPerl),
            "the failing host+account drops to the SFTP tiers"
        );
        assert_eq!(
            c.get("h", "bob"),
            Some(AgentCap::PerlExec),
            "other accounts untouched"
        );
        assert_eq!(
            c.get("h2", "alice"),
            Some(AgentCap::PerlExec),
            "other hosts untouched"
        );
        // Non-rc-9 agent failures never downgrade (real failures stay
        // visible; the agent tier is still the right choice next time).
        let e3 = classify_agent_failure(Some(3), "Can't open dst (File exists)\n");
        c.downgrade_on_perl_too_old("h", "bob", &e3);
        assert_eq!(c.get("h", "bob"), Some(AgentCap::PerlExec));
        // Monotonic: never upgrades, never touches SftpOnly or absent
        // entries (a re-probe would just re-classify PerlExec anyway).
        c.put("h3", "u", AgentCap::SftpOnly);
        c.downgrade_on_perl_too_old("h3", "u", &e9);
        assert_eq!(c.get("h3", "u"), Some(AgentCap::SftpOnly));
        c.downgrade_on_perl_too_old("h4", "u", &e9);
        assert_eq!(c.get("h4", "u"), None);
        // Idempotent: a second rc-9 on the downgraded entry changes nothing.
        c.downgrade_on_perl_too_old("h", "alice", &e9);
        assert_eq!(c.get("h", "alice"), Some(AgentCap::ExecNoPerl));
        // Recovery is the EXISTING invalidation (forget-host / set-user).
        c.invalidate_host("h");
        assert_eq!(c.get("h", "alice"), None);
    }

    // ---- vendoring integrity (sha256 pins from THIRD_PARTY.md) -----------

    #[test]
    fn vendored_agent_body_matches_pin() {
        use sha2::{Digest, Sha256};
        // The body = every line from "use strict; use warnings;" to EOF. The
        // attribution header QUOTES that marker inside a comment, so anchor
        // on the line-start occurrence (the last one). The plugin's AGENT_PL
        // raw string begins with a newline; the vendored file's header ends
        // at that boundary, so "\n" + body reconstitutes the plugin bytes
        // exactly — that reconstituted form is what the pin covers.
        let marker = "\nuse strict; use warnings;\n";
        let idx = AGENT_PL.rfind(marker).expect("body marker present") + 1;
        let body = &AGENT_PL[idx..];
        let plugin_form = format!("\n{body}");
        let hash = Sha256::digest(plugin_form.as_bytes());
        let hex: String = hash.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex, "ce4daf1f8cdf91701d6a98c015b2f8a90ae34da9a8f2d5f05600c9579e26555d",
            "the vendored body must match the pinned patched AGENT_PL"
        );
        assert_eq!(plugin_form.len(), 36839);
        assert_eq!(
            body.lines().next().unwrap(),
            "use strict; use warnings;",
            "the body starts at the marker line"
        );
    }

    #[test]
    fn vendored_posix_delete_matches_pin() {
        use sha2::{Digest, Sha256};
        let script = POSIX_DELETE_SCRIPT.trim_end_matches('\n');
        let hash = Sha256::digest(script.as_bytes());
        let hex: String = hash.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "b00c22f6f55502cac13983a040bfb6bd82b5851e63cf500b397ab9b5f50798ff"
        );
        assert_eq!(script.len(), 633);
        assert_eq!(script.lines().count(), 1, "single line, as vendored");
    }

    // ---- reply reader (protocol caps) -------------------------------------

    /// An ExecChannel over a canned byte script (EOF after).
    struct CannedChannel {
        data: std::collections::VecDeque<u8>,
    }

    #[async_trait]
    impl ExecChannel for CannedChannel {
        async fn write_all(&mut self, _data: &[u8]) -> Result<(), BrowserError> {
            Ok(())
        }
        async fn read(&mut self, buf: &mut [u8]) -> Result<usize, BrowserError> {
            let n = buf.len().min(self.data.len());
            for (i, b) in self.data.drain(..n).enumerate() {
                buf[i] = b;
            }
            Ok(n)
        }
        async fn close_stdin(&mut self) -> Result<(), BrowserError> {
            Ok(())
        }
        async fn wait_exit(&mut self, _timeout: Duration) -> Option<u32> {
            Some(0)
        }
        fn stderr_tail(&self) -> String {
            String::new()
        }
    }

    #[tokio::test]
    async fn reply_reader_parses_c_e_z() {
        let mut ch = CannedChannel {
            data: b"Cx.txt\0Edir/bad\0Z".iter().copied().collect(),
        };
        let mut r = ReplyReader::new();
        assert_eq!(
            r.next(&mut ch).await.unwrap(),
            Some(AgentReply::Conflict("x.txt".into()))
        );
        assert_eq!(
            r.next(&mut ch).await.unwrap(),
            Some(AgentReply::Error("dir/bad".into()))
        );
        assert_eq!(r.next(&mut ch).await.unwrap(), Some(AgentReply::Done));
        // EOF after Z stays None (never a spurious extra record).
        assert_eq!(r.next(&mut ch).await.unwrap(), None);
    }

    #[tokio::test]
    async fn reply_reader_caps_and_refusals() {
        // Unknown record type.
        let mut ch = CannedChannel {
            data: b"Qx\0".iter().copied().collect(),
        };
        assert!(ReplyReader::new().next(&mut ch).await.is_err());
        // Field longer than the cap.
        let mut big = b"C".to_vec();
        big.extend_from_slice(&vec![b'x'; MAX_FIELD_BYTES + 1]);
        big.push(0);
        let mut ch = CannedChannel { data: big.into() };
        assert!(ReplyReader::new().next(&mut ch).await.is_err());
        // EOF mid-field.
        let mut ch = CannedChannel {
            data: b"Cpartial".iter().copied().collect(),
        };
        assert!(ReplyReader::new().next(&mut ch).await.is_err());
    }

    /// Helper transport for cross-platform exec channel unit tests.
    struct MockExecTransport<F: Fn() -> Box<dyn ExecChannel> + Send + Sync> {
        exts: std::collections::BTreeMap<String, String>,
        make: F,
    }

    #[async_trait]
    impl<F: Fn() -> Box<dyn ExecChannel> + Send + Sync> SftpTransport for MockExecTransport<F> {
        async fn realpath(&self, _: &str) -> Result<String, BrowserError> {
            Err(BrowserError::other("unused"))
        }
        async fn read_dir(
            &self,
            _: &str,
        ) -> Result<Vec<crate::browser::transport::RemoteNode>, BrowserError> {
            Err(BrowserError::other("unused"))
        }
        async fn stat(
            &self,
            _: &str,
        ) -> Result<Option<crate::browser::transport::RemoteNode>, BrowserError> {
            Err(BrowserError::other("unused"))
        }
        async fn lstat(
            &self,
            _: &str,
        ) -> Result<Option<crate::browser::transport::RemoteNode>, BrowserError> {
            Err(BrowserError::other("unused"))
        }
        async fn mkdir(&self, _: &str, _: u32) -> Result<(), BrowserError> {
            Err(BrowserError::other("unused"))
        }
        async fn remove_file(&self, _: &str) -> Result<(), BrowserError> {
            Err(BrowserError::other("unused"))
        }
        async fn remove_dir(&self, _: &str) -> Result<(), BrowserError> {
            Err(BrowserError::other("unused"))
        }
        async fn rename(&self, _: &str, _: &str) -> Result<(), BrowserError> {
            Err(BrowserError::other("unused"))
        }
        async fn posix_rename(&self, _: &str, _: &str) -> Result<(), BrowserError> {
            Err(BrowserError::other("unused"))
        }
        async fn hardlink(&self, _: &str, _: &str) -> Result<(), BrowserError> {
            Err(BrowserError::other("unused"))
        }
        async fn symlink(&self, _: &str, _: &str) -> Result<(), BrowserError> {
            Err(BrowserError::other("unused"))
        }
        async fn read_link(&self, _: &str) -> Result<String, BrowserError> {
            Err(BrowserError::other("unused"))
        }
        async fn open_read(
            &self,
            _: &str,
        ) -> Result<Box<dyn crate::browser::transport::RemoteReader>, BrowserError> {
            Err(BrowserError::other("unused"))
        }
        async fn create_exclusive(
            &self,
            _: &str,
            _: u32,
        ) -> Result<Box<dyn crate::browser::transport::RemoteWriter>, BrowserError> {
            Err(BrowserError::other("unused"))
        }
        async fn set_attrs(
            &self,
            _: &str,
            _: Option<u32>,
            _: Option<i64>,
        ) -> Result<(), BrowserError> {
            Err(BrowserError::other("unused"))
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
        async fn open_exec(&self, _cmd: &str) -> Result<Box<dyn ExecChannel>, BrowserError> {
            Ok((self.make)())
        }
        async fn close(self: Box<Self>) -> Result<(), BrowserError> {
            Ok(())
        }
    }

    /// Audit Bug #15: `is_broken_pipe` matches russh's `"channel closed"`, and
    /// `agent_delete` / `agent_rename` collect exit codes and stderr on ANY
    /// non-timeout write/close error (`channel closed`, `SendError`, etc.) so
    /// typed rc-9 / rc-127 / rc-5 / rc-17 / rc-22 classifications are preserved.
    #[tokio::test]
    async fn audit_bug15_channel_closed_preserves_exit_codes_and_stderr() {
        assert!(is_broken_pipe(&BrowserError::other(
            "agent stream write: channel closed"
        )));

        struct EarlyExitChannel {
            write_err: Option<&'static str>,
            close_err: Option<&'static str>,
            rc: Option<u32>,
            stderr: &'static str,
        }
        #[async_trait]
        impl ExecChannel for EarlyExitChannel {
            async fn write_all(&mut self, _data: &[u8]) -> Result<(), BrowserError> {
                match self.write_err {
                    Some(msg) => Err(BrowserError::other(msg)),
                    None => Ok(()),
                }
            }
            async fn read(&mut self, _buf: &mut [u8]) -> Result<usize, BrowserError> {
                Ok(0)
            }
            async fn close_stdin(&mut self) -> Result<(), BrowserError> {
                match self.close_err {
                    Some(msg) => Err(BrowserError::other(msg)),
                    None => Ok(()),
                }
            }
            async fn wait_exit(&mut self, _timeout: Duration) -> Option<u32> {
                self.rc
            }
            fn stderr_tail(&self) -> String {
                self.stderr.to_string()
            }
        }

        // 1. Delete: russh `"channel closed"` on write + rc 9 (old perl) -> Unsupported + rc 9
        let t_del_rc9 = MockExecTransport {
            exts: Default::default(),
            make: || {
                Box::new(EarlyExitChannel {
                    write_err: Some("agent stream write: channel closed"),
                    close_err: Some("agent stdin close: SendError"),
                    rc: Some(9),
                    stderr: "perl here is too old (needs 5.22 or newer)\n",
                }) as Box<dyn ExecChannel>
            },
        };
        let err = agent_delete(&t_del_rc9, &["/tmp/a".into()])
            .await
            .expect_err("rc 9 must surface");
        assert!(is_perl_too_old(&err), "{err:?}");

        // 2. Delete: non-EPIPE write error + rc 5 refusal -> Denied + rc 5
        let t_del_rc5 = MockExecTransport {
            exts: Default::default(),
            make: || {
                Box::new(EarlyExitChannel {
                    write_err: Some("agent stream write: SendError"),
                    close_err: None,
                    rc: Some(5),
                    stderr: "Refusing to delete /home/u (matches home folder)\n",
                }) as Box<dyn ExecChannel>
            },
        };
        let err = agent_delete(&t_del_rc5, &["/home/u".into()])
            .await
            .expect_err("rc 5 must surface");
        assert_eq!(err.kind, ErrorKind::Denied, "{err:?}");
        assert_eq!(err.agent_rc, Some(5), "{err:?}");

        // 3. Rename: `"channel closed"` on write + rc 17 -> Exists + rc 17
        let t_ren_rc17 = MockExecTransport {
            exts: Default::default(),
            make: || {
                Box::new(EarlyExitChannel {
                    write_err: Some("agent stream write: channel closed"),
                    close_err: Some("agent stdin close: SendError"),
                    rc: Some(17),
                    stderr: "exists\n",
                }) as Box<dyn ExecChannel>
            },
        };
        let err = agent_rename(&t_ren_rc17, "/tmp", "a", "b")
            .await
            .expect_err("rc 17 must surface");
        assert_eq!(err.kind, ErrorKind::Exists, "{err:?}");
        assert_eq!(err.agent_rc, Some(17), "{err:?}");

        // 4. Rename: `close_stdin` `SendError` + rc 22 -> unsafe FS + rc 22
        let t_ren_rc22 = MockExecTransport {
            exts: Default::default(),
            make: || {
                Box::new(EarlyExitChannel {
                    write_err: None,
                    close_err: Some("agent stdin close: SendError"),
                    rc: Some(22),
                    stderr: "unsafe\n",
                }) as Box<dyn ExecChannel>
            },
        };
        let err = agent_rename(&t_ren_rc22, "/tmp", "a", "b")
            .await
            .expect_err("rc 22 must surface");
        assert_eq!(err.agent_rc, Some(22), "{err:?}");
        assert!(err.message.contains("atomically"), "{err:?}");
    }

    /// Audit Bug #35: a failed/partial `write_all` where `AGENT_CMD` exits `2`
    /// (short read / EOF) MUST NOT be cached as `AgentCap::PerlExec`.
    #[tokio::test]
    async fn audit_bug35_probe_write_failure_exit_2_is_not_perl_exec() {
        struct ShortWriteExit2Channel;
        #[async_trait]
        impl ExecChannel for ShortWriteExit2Channel {
            async fn write_all(&mut self, _data: &[u8]) -> Result<(), BrowserError> {
                Err(BrowserError::other("agent stream write: channel closed"))
            }
            async fn read(&mut self, _buf: &mut [u8]) -> Result<usize, BrowserError> {
                Ok(0)
            }
            async fn close_stdin(&mut self) -> Result<(), BrowserError> {
                Ok(())
            }
            async fn wait_exit(&mut self, _timeout: Duration) -> Option<u32> {
                Some(2)
            }
            fn stderr_tail(&self) -> String {
                String::new()
            }
        }

        let t = MockExecTransport {
            exts: Default::default(),
            make: || Box::new(ShortWriteExit2Channel) as Box<dyn ExecChannel>,
        };
        assert_eq!(
            probe_agent_cap(&t).await,
            AgentCap::ExecNoPerl,
            "write failure + exit 2 must NOT classify as PerlExec"
        );
    }

    /// Audit Bug #39 (AgentSink): when startup prefix write fails and
    /// `sink.remove()` times out (or returns rc 7), `open_with_timeouts` MUST
    /// preserve `destination_changed == Some(true)` and surface cleanup detail.
    #[tokio::test]
    async fn audit_bug39_agent_sink_open_propagates_cleanup_timeout_and_rc7() {
        struct CleanupTimeoutChannel {
            cleanup_rc: Option<u32>,
            stderr: &'static str,
        }
        #[async_trait]
        impl ExecChannel for CleanupTimeoutChannel {
            async fn write_all(&mut self, _data: &[u8]) -> Result<(), BrowserError> {
                tokio::time::sleep(Duration::from_secs(30)).await;
                Ok(())
            }
            async fn read(&mut self, _buf: &mut [u8]) -> Result<usize, BrowserError> {
                Ok(0)
            }
            async fn close_stdin(&mut self) -> Result<(), BrowserError> {
                Ok(())
            }
            async fn wait_exit(&mut self, _timeout: Duration) -> Option<u32> {
                self.cleanup_rc
            }
            fn stderr_tail(&self) -> String {
                self.stderr.to_string()
            }
        }

        // Case 1: cleanup wait_exit returns None (timeout, agent_rc: None)
        let t_timeout = MockExecTransport {
            exts: Default::default(),
            make: || {
                Box::new(CleanupTimeoutChannel {
                    cleanup_rc: None,
                    stderr: "",
                }) as Box<dyn ExecChannel>
            },
        };
        let err = AgentSink::open_with_timeouts(
            &t_timeout,
            "/tmp",
            "0123456789abcdef",
            false,
            CancellationToken::new(),
            Duration::from_millis(30),
            Duration::from_millis(50),
        )
        .await
        .err()
        .expect("timed-out open must fail");
        assert_eq!(
            err.destination_changed,
            Some(true),
            "cleanup timeout must set destination_changed=true: {err:?}"
        );
        assert!(
            err.message.contains("0123456789abcdef") && err.message.contains("cleanup"),
            "cleanup timeout must disclose stage/cleanup detail: {err:?}"
        );

        // Case 2: cleanup wait_exit returns Some(7) (drop_stage failed)
        let t_rc7 = MockExecTransport {
            exts: Default::default(),
            make: || {
                Box::new(CleanupTimeoutChannel {
                    cleanup_rc: Some(7),
                    stderr: "staging cleanup failed; retained stage: /tmp/.tailfiles-incoming-0123456789abcdef\n",
                }) as Box<dyn ExecChannel>
            },
        };
        let err7 = AgentSink::open_with_timeouts(
            &t_rc7,
            "/tmp",
            "0123456789abcdef",
            false,
            CancellationToken::new(),
            Duration::from_millis(30),
            Duration::from_millis(50),
        )
        .await
        .err()
        .expect("rc-7 cleanup open must fail");
        assert_eq!(err7.agent_rc, Some(7), "{err7:?}");
        assert_eq!(
            err7.destination_changed,
            Some(true),
            "rc-7 cleanup must set destination_changed=true: {err7:?}"
        );
        assert!(
            err7.message.contains("0123456789abcdef"),
            "rc-7 cleanup must disclose retained stage: {err7:?}"
        );
    }

    // ---- Agent Protocol v2 unit tests ------------------------------------

    #[tokio::test]
    async fn v2_framing_and_reply_reader_parses_p_o_n_and_resumes_mid_record() {
        let default_opts = AgentRecvOptions::default();
        assert_eq!(recv_mode_field(false, &default_opts).unwrap(), "keep");
        assert_eq!(recv_mode_field(true, &default_opts).unwrap(), "replace");

        let v2_opts = AgentRecvOptions {
            v2: true,
            resumable_txid: Some("tx-resumable-0001".into()),
            stream_acks: true,
        };
        assert_eq!(
            recv_mode_field(true, &v2_opts).unwrap(),
            "replace:v2,ack,resumable=tx-resumable-0001"
        );
        assert!(validate_txid("short").is_err());
        assert!(validate_txid("bad/txid-1234").is_err());
        assert!(validate_sha256_hex("not-hex").is_err());

        let zero_sha = "0".repeat(64);
        assert_eq!(
            m_record("v2,resumable").unwrap(),
            b"Mv2,resumable\0".to_vec()
        );
        assert_eq!(
            r_record("sub/a.bin", 0o1644, 42, 1024, 512, &zero_sha).unwrap(),
            [
                b"Rsub/a.bin\x00420\x0042\x001024\x00512\0".as_slice(),
                zero_sha.as_bytes(),
                b"\0".as_slice(),
            ]
            .concat()
        );
        assert_eq!(
            h_record(&zero_sha.to_uppercase()).unwrap(),
            [b"H".as_slice(), zero_sha.as_bytes(), b"\0".as_slice()].concat()
        );

        let mut ch = CannedChannel {
            data: b"P4096\0Oa.txt\0Nb.txt\0sha256 mismatch\0Cc.txt\0Ed.txt\0Z"
                .iter()
                .copied()
                .collect(),
        };
        let mut r = ReplyReader::new();
        assert_eq!(
            r.next(&mut ch).await.unwrap(),
            Some(AgentReply::Progress(4096))
        );
        assert_eq!(
            r.next(&mut ch).await.unwrap(),
            Some(AgentReply::FileOk("a.txt".into()))
        );
        assert_eq!(
            r.next(&mut ch).await.unwrap(),
            Some(AgentReply::FileNack(
                "b.txt".into(),
                "sha256 mismatch".into()
            ))
        );
        assert_eq!(
            r.next(&mut ch).await.unwrap(),
            Some(AgentReply::Conflict("c.txt".into()))
        );
        assert_eq!(
            r.next(&mut ch).await.unwrap(),
            Some(AgentReply::Error("d.txt".into()))
        );
        assert_eq!(r.next(&mut ch).await.unwrap(), Some(AgentReply::Done));

        // Invalid progress integer must be refused.
        let mut bad_p = CannedChannel {
            data: b"Pnotanumber\0".iter().copied().collect(),
        };
        assert!(ReplyReader::new().next(&mut bad_p).await.is_err());

        // Space parser checks.
        let sp = parse_space_reply(b"123456\0987654\0").unwrap();
        assert_eq!(
            sp,
            AgentSpace {
                available_bytes: 123_456,
                total_bytes: 987_654,
            }
        );
        assert!(parse_space_reply(b"").is_err());
        assert!(parse_space_reply(b"123\0").is_err());
        assert!(parse_space_reply(b"abc\x00123\0").is_err());
    }

    #[tokio::test]
    async fn v2_cap_cache_negative_ttl_expires_sftponly_only() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        struct FlakyProbeChannel {
            stdout: Vec<u8>,
            pos: usize,
            rc: Option<u32>,
        }
        #[async_trait]
        impl ExecChannel for FlakyProbeChannel {
            async fn write_all(&mut self, _: &[u8]) -> Result<(), BrowserError> {
                Ok(())
            }
            async fn read(&mut self, buf: &mut [u8]) -> Result<usize, BrowserError> {
                let n = buf.len().min(self.stdout.len() - self.pos);
                buf[..n].copy_from_slice(&self.stdout[self.pos..self.pos + n]);
                self.pos += n;
                Ok(n)
            }
            async fn close_stdin(&mut self) -> Result<(), BrowserError> {
                Ok(())
            }
            async fn wait_exit(&mut self, _: Duration) -> Option<u32> {
                self.rc
            }
            fn stderr_tail(&self) -> String {
                String::new()
            }
        }

        let healthy = Arc::new(AtomicBool::new(false));
        let probes = Arc::new(AtomicUsize::new(0));
        let h_flag = Arc::clone(&healthy);
        let p_cnt = Arc::clone(&probes);
        let t = MockExecTransport {
            exts: Default::default(),
            make: move || {
                p_cnt.fetch_add(1, Ordering::SeqCst);
                if h_flag.load(Ordering::SeqCst) {
                    Box::new(FlakyProbeChannel {
                        stdout: format!("{PROBE_OK_TOKEN}\n").into_bytes(),
                        pos: 0,
                        rc: Some(0),
                    }) as Box<dyn ExecChannel>
                } else {
                    Box::new(FlakyProbeChannel {
                        stdout: Vec::new(),
                        pos: 0,
                        rc: None,
                    }) as Box<dyn ExecChannel>
                }
            },
        };

        let cache = AgentCapCache::with_negative_ttl(Duration::from_millis(35));
        assert_eq!(
            cache.get_or_probe("h1", "alice", &t).await,
            AgentCap::SftpOnly
        );
        assert_eq!(probes.load(Ordering::SeqCst), 1);
        // Cached immediately within TTL.
        assert_eq!(cache.get("h1", "alice"), Some(AgentCap::SftpOnly));
        assert_eq!(
            cache.get_or_probe("h1", "alice", &t).await,
            AgentCap::SftpOnly
        );
        assert_eq!(probes.load(Ordering::SeqCst), 1);

        // Positive and ExecNoPerl entries must NOT expire after negative_ttl.
        cache.put("h2", "alice", AgentCap::PerlExec);
        cache.put("h3", "alice", AgentCap::ExecNoPerl);

        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            cache.get("h1", "alice"),
            None,
            "SftpOnly must expire after negative TTL"
        );
        assert_eq!(cache.get("h2", "alice"), Some(AgentCap::PerlExec));
        assert_eq!(cache.get("h3", "alice"), Some(AgentCap::ExecNoPerl));

        // Now the remote recovers: get_or_probe re-probes and promotes to PerlExec.
        healthy.store(true, Ordering::SeqCst);
        assert_eq!(
            cache.get_or_probe("h1", "alice", &t).await,
            AgentCap::PerlExec
        );
        assert_eq!(probes.load(Ordering::SeqCst), 2);
        assert_eq!(cache.get("h1", "alice"), Some(AgentCap::PerlExec));
    }

    #[tokio::test]
    async fn v2_placement_heartbeats_reset_io_wait_while_silent_hang_still_fails() {
        struct HeartbeatChannel {
            steps: std::collections::VecDeque<(Duration, Vec<u8>)>,
            cur: Vec<u8>,
            pos: usize,
        }
        #[async_trait]
        impl ExecChannel for HeartbeatChannel {
            async fn write_all(&mut self, _: &[u8]) -> Result<(), BrowserError> {
                Ok(())
            }
            async fn read(&mut self, buf: &mut [u8]) -> Result<usize, BrowserError> {
                while self.pos >= self.cur.len() {
                    let Some((delay, chunk)) = self.steps.pop_front() else {
                        return Ok(0);
                    };
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                    self.cur = chunk;
                    self.pos = 0;
                }
                let n = buf.len().min(self.cur.len() - self.pos);
                buf[..n].copy_from_slice(&self.cur[self.pos..self.pos + n]);
                self.pos += n;
                Ok(n)
            }
            async fn close_stdin(&mut self) -> Result<(), BrowserError> {
                Ok(())
            }
            async fn wait_exit(&mut self, _: Duration) -> Option<u32> {
                Some(0)
            }
            fn stderr_tail(&self) -> String {
                String::new()
            }
        }

        // 1. Total placement time = 5 * 40ms = 200ms > io_wait (90ms), < place_wait (600ms).
        // Each P/O frame resets io_wait so placement succeeds cleanly!
        let hb_ch = Box::new(HeartbeatChannel {
            steps: vec![
                (Duration::from_millis(40), b"P1024\0".to_vec()),
                (Duration::from_millis(40), b"Ofile1.bin\0".to_vec()),
                (Duration::from_millis(40), b"P2048\0".to_vec()),
                (Duration::from_millis(40), b"Ofile2.bin\0".to_vec()),
                (Duration::from_millis(40), b"Z".to_vec()),
            ]
            .into(),
            cur: Vec::new(),
            pos: 0,
        });
        let mut sink = AgentSink {
            ch: hb_ch,
            stage_name: stage_dir_name("0123456789abcdef"),
            opts: AgentRecvOptions {
                v2: true,
                resumable_txid: None,
                stream_acks: false,
            },
            placed: false,
            placement_started: false,
            stdin_closed: false,
            cancel: CancellationToken::new(),
            io_wait: Duration::from_millis(90),
            place_wait: Duration::from_millis(600),
            last_progress_bytes: 0,
            acked_files: Vec::new(),
            nacked_files: Vec::new(),
        };
        let (conflicts, errors) = sink
            .place(&["file1.bin".into(), "file2.bin".into()], false)
            .await
            .expect("periodic heartbeats must keep placement alive past io_wait");
        assert!(conflicts.is_empty());
        assert!(errors.is_empty());
        assert_eq!(sink.last_progress_bytes(), 2048);
        assert_eq!(sink.acked_files(), &["file1.bin", "file2.bin"]);

        // 2. Truly silent/hung placement STILL fails at io_wait (90ms).
        let hang_ch = Box::new(HeartbeatChannel {
            steps: vec![(Duration::from_millis(250), b"Z".to_vec())].into(),
            cur: Vec::new(),
            pos: 0,
        });
        let mut hung_sink = AgentSink {
            ch: hang_ch,
            stage_name: stage_dir_name("0123456789abcdef"),
            opts: AgentRecvOptions::default(),
            placed: false,
            placement_started: false,
            stdin_closed: false,
            cancel: CancellationToken::new(),
            io_wait: Duration::from_millis(80),
            place_wait: Duration::from_millis(600),
            last_progress_bytes: 0,
            acked_files: Vec::new(),
            nacked_files: Vec::new(),
        };
        let err = hung_sink
            .place(&["stuck.bin".into()], false)
            .await
            .expect_err("silent placement past io_wait must still time out");
        assert_eq!(err.kind, ErrorKind::Unreachable);
        assert_eq!(err.destination_changed, Some(true));
    }
}

// ---------------------------------------------------------------------------
// Loopback integration: the REAL vendored perl agent as a local child
// (unix-only; perl v5.34.1 on the dev Mac — recorded per the brief).
// ---------------------------------------------------------------------------

#[cfg(all(test, unix))]
mod loopback_tests {
    use super::loopback::{LocalExecChannel, LoopTransport};
    use super::*;
    use crate::browser::fake::temp_root;
    use crate::browser::transfer::new_stage_tag;
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};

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

    fn meta(size: u64) -> FileMeta {
        FileMeta {
            size,
            mode: 0o644,
            mtime: 1_700_000_123,
        }
    }

    fn mtime_secs(path: &Path) -> u64 {
        std::fs::metadata(path)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    fn ino(path: &Path) -> u64 {
        std::fs::metadata(path).unwrap().ino()
    }

    /// The loopback interpreter resolution must land on a perl whose build
    /// has `syscall` (CI macos runners default to Homebrew perl 5.44, which
    /// lacks it; the system perl has it). Pins the CI fix itself.
    #[test]
    fn loopback_perl_resolution_supports_syscall() {
        let p = super::loopback::loopback_perl();
        let status = std::process::Command::new(&p)
            .args([
                "-MConfig",
                "-e",
                "exit(($Config{d_syscall}//q{}) eq 'define' ? 0 : 1)",
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("resolved perl runs");
        assert!(
            status.success(),
            "resolved loopback perl {p} must support syscall"
        );
    }

    /// The probe end-to-end over the loopback channel: real perl honors the
    /// bootstrap contract (immediate EOF → exit 2) → PerlExec.
    #[tokio::test]
    async fn loopback_probe_real_perl_is_perl_exec() {
        let t = LoopTransport::new();
        assert_eq!(probe_agent_cap(&t).await, AgentCap::PerlExec);
        assert_eq!(t.exec_opens(), 1, "exactly one probe exec");
    }

    /// perl-missing host: exec works, perl doesn't (PATH stripped → 127) →
    /// ExecNoPerl → the caller keeps the SFTP tiers (documented fallback).
    #[tokio::test]
    async fn loopback_probe_perl_missing_is_exec_no_perl() {
        let mut t = LoopTransport::new();
        t.path_override = Some(String::new());
        assert_eq!(probe_agent_cap(&t).await, AgentCap::ExecNoPerl);
    }

    /// exec refused by the server → SftpOnly, never an error.
    #[tokio::test]
    async fn loopback_probe_exec_refused_is_sftp_only() {
        let mut t = LoopTransport::new();
        t.refuse_exec = true;
        assert_eq!(probe_agent_cap(&t).await, AgentCap::SftpOnly);
        assert_eq!(t.exec_opens(), 0);
    }

    /// S-2 over the loopback harness: two concurrent first opens of the same
    /// host+user share ONE real perl probe (exactly one exec open; the
    /// waiter receives the winner's PerlExec), and a later call is a pure
    /// cache hit — never a second probe.
    #[tokio::test]
    async fn loopback_get_or_probe_single_flight_one_exec() {
        let cache = AgentCapCache::new();
        let t = LoopTransport::new();
        let (a, b) = tokio::join!(
            cache.get_or_probe("h", "u", &t),
            cache.get_or_probe("h", "u", &t),
        );
        assert_eq!(a, AgentCap::PerlExec);
        assert_eq!(b, AgentCap::PerlExec);
        assert_eq!(t.exec_opens(), 1, "concurrent first opens share one probe");
        assert_eq!(cache.get_or_probe("h", "u", &t).await, AgentCap::PerlExec);
        assert_eq!(t.exec_opens(), 1, "a cache hit never re-probes");
        assert_eq!(cache.get("h", "u"), Some(AgentCap::PerlExec));
    }

    /// Full recv roundtrip through the production AgentSink: a folder with
    /// mode/mtime, a file spanning the record reader, and a symlink —
    /// placed atomically, stage gone, no SFTP ever touched.
    #[tokio::test]
    async fn loopback_agent_sink_places_tree_and_cleans_stage() {
        let dst = temp_root("agent-place");
        let t = LoopTransport::new();
        let tag = new_stage_tag();
        let mut sink = AgentSink::open(&t, dst.to_str().unwrap(), &tag, false)
            .await
            .expect("agent opens");
        sink.dir_begin("docs", 0o750, 1_700_000_001).await.unwrap();
        let payload = b"inner bytes";
        sink.file_begin("docs/in.txt", &meta(payload.len() as u64))
            .await
            .unwrap();
        sink.file_chunk(payload).await.unwrap();
        sink.file_end(0o644, 1_700_000_123).await.unwrap();
        sink.symlink("docs/link", "in.txt").await.unwrap();
        sink.dir_end().await.unwrap();
        let top = b"top file";
        sink.file_begin("top.txt", &meta(top.len() as u64))
            .await
            .unwrap();
        sink.file_chunk(top).await.unwrap();
        sink.file_end(0o644, 1_700_000_123).await.unwrap();
        let (conflicts, errors) = sink.place(&[], false).await.expect("place ok");
        assert!(conflicts.is_empty(), "{conflicts:?}");
        assert!(errors.is_empty(), "{errors:?}");
        sink.remove().await.unwrap();

        assert_eq!(std::fs::read(dst.join("docs/in.txt")).unwrap(), payload);
        assert_eq!(std::fs::read(dst.join("top.txt")).unwrap(), top);
        let link = std::fs::read_link(dst.join("docs/link")).unwrap();
        assert_eq!(link, PathBuf::from("in.txt"));
        assert_eq!(mtime_secs(&dst.join("docs/in.txt")), 1_700_000_123);
        let dmeta = std::fs::metadata(dst.join("docs")).unwrap();
        assert_eq!(dmeta.mode() & 0o777, 0o750, "dir mode travels");
        assert_eq!(
            mtime_secs(&dst.join("docs")),
            1_700_000_001,
            "dir mtime travels"
        );
        assert!(stage_leftovers(&dst).is_empty(), "agent dropped its stage");
        assert_eq!(t.exec_opens(), 1);
        let _ = std::fs::remove_dir_all(&dst);
    }

    /// TOCTOU class CLOSED: the destination name appears AFTER the listing
    /// (here: after streaming started) — the agent's atomic no-replace
    /// rename still refuses it, the planted bytes are untouched, and the
    /// item is reported as a conflict (never overwritten, never half-placed).
    #[tokio::test]
    async fn loopback_toctou_no_replace_refuses_late_collision() {
        let dst = temp_root("agent-toctou");
        let t = LoopTransport::new();
        let mut sink = AgentSink::open(&t, dst.to_str().unwrap(), &new_stage_tag(), false)
            .await
            .unwrap();
        let payload = b"our new bytes";
        sink.file_begin("x.txt", &meta(payload.len() as u64))
            .await
            .unwrap();
        // The collision appears AFTER any listing could have seen it.
        std::fs::write(dst.join("x.txt"), b"PLANTED").unwrap();
        sink.file_chunk(payload).await.unwrap();
        sink.file_end(0o644, 1_700_000_123).await.unwrap();
        let (conflicts, errors) = sink.place(&[], false).await.expect("place reports");
        assert_eq!(conflicts, vec!["x.txt".to_string()]);
        assert!(errors.is_empty(), "{errors:?}");
        sink.remove().await.unwrap();
        assert_eq!(
            std::fs::read(dst.join("x.txt")).unwrap(),
            b"PLANTED",
            "the late-planted file is untouched"
        );
        assert!(stage_leftovers(&dst).is_empty());
        let _ = std::fs::remove_dir_all(&dst);
    }

    /// Consented Replace is ATOMIC: the old inode is swapped for the staged
    /// one by a single replacing rename (inode changes, bytes exact).
    #[tokio::test]
    async fn loopback_replace_is_atomic() {
        let dst = temp_root("agent-replace");
        std::fs::write(dst.join("x.txt"), b"OLD").unwrap();
        let old_ino = ino(&dst.join("x.txt"));
        let t = LoopTransport::new();
        let mut sink = AgentSink::open(&t, dst.to_str().unwrap(), &new_stage_tag(), true)
            .await
            .unwrap();
        let payload = b"NEW BYTES";
        sink.file_begin(
            "x.txt",
            &FileMeta {
                size: payload.len() as u64,
                mode: 0o644,
                mtime: 1_700_000_456,
            },
        )
        .await
        .unwrap();
        sink.file_chunk(payload).await.unwrap();
        sink.file_end(0o644, 1_700_000_456).await.unwrap();
        let (conflicts, errors) = sink.place(&[], true).await.unwrap();
        assert!(conflicts.is_empty() && errors.is_empty());
        sink.remove().await.unwrap();
        assert_eq!(std::fs::read(dst.join("x.txt")).unwrap(), payload);
        assert_ne!(ino(&dst.join("x.txt")), old_ino, "replaced by rename");
        assert_eq!(mtime_secs(&dst.join("x.txt")), 1_700_000_456);
        assert!(stage_leftovers(&dst).is_empty());
        let _ = std::fs::remove_dir_all(&dst);
    }

    /// Mid-stream EOF (cancel/timeout/failure class): stdin closes without
    /// `Z`, the agent bails "short input" and removes ITS stage through its
    /// held handles — nothing lands, nothing is left.
    #[tokio::test]
    async fn loopback_eof_midstream_cleans_stage() {
        let dst = temp_root("agent-eof");
        let t = LoopTransport::new();
        let mut sink = AgentSink::open(&t, dst.to_str().unwrap(), &new_stage_tag(), false)
            .await
            .unwrap();
        sink.file_begin("big.bin", &meta(100)).await.unwrap();
        sink.file_chunk(&[7u8; 50]).await.unwrap(); // half the declared size
        sink.remove().await.unwrap(); // EOF without Z — the cancel path
        let entries: Vec<String> = std::fs::read_dir(&dst)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert!(
            entries.is_empty(),
            "the agent removed its stage and placed nothing: {entries:?}"
        );
        let _ = std::fs::remove_dir_all(&dst);
    }

    /// A planted lookalike stage (same prefix, different tag, with content)
    /// is NEVER touched by the agent's cleanup — it removes only what it
    /// created, through its own handles.
    #[tokio::test]
    async fn loopback_planted_lookalike_stage_untouched() {
        let dst = temp_root("agent-lookalike");
        let planted_name = format!("{}deadbeefcafebabe", crate::browser::STAGE_PREFIX);
        let planted = dst.join(&planted_name);
        std::fs::create_dir_all(planted.join("inner")).unwrap();
        std::fs::write(planted.join("inner/keep.txt"), b"KEEP ME").unwrap();
        let t = LoopTransport::new();
        let mut sink = AgentSink::open(&t, dst.to_str().unwrap(), &new_stage_tag(), false)
            .await
            .unwrap();
        sink.file_begin("f.bin", &meta(40)).await.unwrap();
        sink.file_chunk(&[1u8; 10]).await.unwrap();
        sink.remove().await.unwrap(); // EOF cleanup with a lookalike present
        assert_eq!(
            std::fs::read(planted.join("inner/keep.txt")).unwrap(),
            b"KEEP ME",
            "the planted stage is byte-identical"
        );
        let left = stage_leftovers(&dst);
        assert_eq!(left, vec![planted_name], "only the planted stage remains");
        let _ = std::fs::remove_dir_all(&dst);
    }

    /// A stage-name collision at open (planted at OUR exact random tag)
    /// makes the agent bail (its exclusive mkdir fails, exit 3 with "File
    /// exists") — the copy errors and the planted folder is untouched.
    #[tokio::test]
    async fn loopback_stage_collision_at_open_refuses() {
        let dst = temp_root("agent-collide");
        let tag = new_stage_tag();
        let planted = dst.join(stage_dir_name(&tag));
        std::fs::create_dir_all(&planted).unwrap();
        std::fs::write(planted.join("mine.txt"), b"MINE").unwrap();
        let t = LoopTransport::new();
        // The agent bails right after reading the recv fields; depending on
        // scheduling the refusal surfaces at open (dead pipe), at a stream
        // write, or at place (EOF without the final Z + a non-zero exit).
        // Every path is an error — none of them places or removes anything.
        match AgentSink::open(&t, dst.to_str().unwrap(), &tag, false).await {
            Err(_) => {}
            Ok(mut sink) => {
                let mut result = sink.file_begin("f.txt", &meta(3)).await;
                if result.is_ok() {
                    result = sink.file_chunk(b"abc").await;
                }
                if result.is_ok() {
                    result = sink.file_end(0o644, 0).await;
                }
                if result.is_ok() {
                    result = sink.place(&[], false).await.map(|_| ());
                }
                assert!(
                    result.is_err(),
                    "a taken stage name must fail the copy: {result:?}"
                );
                sink.remove().await.unwrap();
            }
        }
        assert!(
            !dst.join("f.txt").exists(),
            "nothing was placed next to the planted stage"
        );
        assert_eq!(
            std::fs::read(planted.join("mine.txt")).unwrap(),
            b"MINE",
            "the planted folder at our tag is untouched"
        );
        let _ = std::fs::remove_dir_all(&dst);
    }

    // ---- physical delete re-check -----------------------------------------

    fn delete_home_setup(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        // base/home (HOME, with a secret), base/work (the confirmed victim)
        let base = temp_root(tag);
        let home = base.join("home");
        let work = base.join("work");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join("secret.txt"), b"HOME SECRET").unwrap();
        std::fs::create_dir_all(work.join("nested")).unwrap();
        std::fs::write(work.join("item.txt"), b"victim item").unwrap();
        std::fs::write(work.join("nested/deep.txt"), b"deep").unwrap();
        (base, home, work)
    }

    /// Happy path: the agent deletes the confirmed tree (rm -rf via held
    /// physical resolution), exit 0, home untouched.
    #[tokio::test]
    async fn loopback_delete_removes_confirmed_tree() {
        let (base, home, work) = delete_home_setup("agent-del-ok");
        let mut t = LoopTransport::new();
        t.home_override = Some(home.to_str().unwrap().to_string());
        agent_delete(&t, &[work.to_str().unwrap().to_string()])
            .await
            .expect("delete succeeds");
        assert!(!work.exists(), "the confirmed tree is gone");
        assert_eq!(
            std::fs::read(home.join("secret.txt")).unwrap(),
            b"HOME SECRET"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The identity-change class CLOSED: between confirm and delete, the
    /// home folder is MOVED UNDER the confirmed path — the physical re-check
    /// sees that deleting the target would take the home with it and
    /// REFUSES (exit 5 → Denied). Victim and home both intact.
    #[tokio::test]
    async fn loopback_delete_recheck_refuses_identity_change() {
        let (base, home, work) = delete_home_setup("agent-del-swap");
        // "Confirm" happened here: `work` was a plain dir with item.txt.
        // Attacker (or admin move): home now lives UNDER work.
        std::fs::rename(&home, work.join("home")).unwrap();
        let moved_home = work.join("home");
        let mut t = LoopTransport::new();
        t.home_override = Some(moved_home.to_str().unwrap().to_string());
        let e = agent_delete(&t, &[work.to_str().unwrap().to_string()])
            .await
            .expect_err("the physical re-check must refuse");
        assert_eq!(e.kind, ErrorKind::Denied, "{e:?}");
        assert!(work.exists(), "the target was NOT deleted");
        assert_eq!(
            std::fs::read(moved_home.join("secret.txt")).unwrap(),
            b"HOME SECRET",
            "home intact"
        );
        assert_eq!(
            std::fs::read(work.join("item.txt")).unwrap(),
            b"victim item"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Deleting the home folder itself is refused by the physical guard.
    #[tokio::test]
    async fn loopback_delete_refuses_home_itself() {
        let (base, home, work) = delete_home_setup("agent-del-home");
        let mut t = LoopTransport::new();
        t.home_override = Some(home.to_str().unwrap().to_string());
        let e = agent_delete(&t, &[home.to_str().unwrap().to_string()])
            .await
            .expect_err("home is never deletable");
        assert_eq!(e.kind, ErrorKind::Denied);
        assert_eq!(
            std::fs::read(home.join("secret.txt")).unwrap(),
            b"HOME SECRET"
        );
        assert!(work.exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Relative paths never reach the shell — the Rust gate refuses first.
    #[tokio::test]
    async fn delete_refuses_relative_paths_before_exec() {
        let t = LoopTransport::new();
        let e = agent_delete(&t, &["relative/path".to_string()])
            .await
            .expect_err("relative refused");
        assert_eq!(e.kind, ErrorKind::Other);
        assert_eq!(t.exec_opens(), 0, "no exec for a malformed path");
        // NUL inside a path is refused too (framing integrity).
        let e = agent_delete(&t, &["/ok\u{0}/bad".to_string()])
            .await
            .expect_err("NUL refused");
        assert_eq!(e.kind, ErrorKind::Other);
        assert_eq!(t.exec_opens(), 0);
        // Empty input is a no-op, not an exec.
        agent_delete(&t, &[]).await.unwrap();
        assert_eq!(t.exec_opens(), 0);
    }

    /// The raw script's own exit-code contract (0/3/4/5), invoked WITHOUT
    /// the xargs wrapper so the codes arrive unmangled — the production
    /// path goes through xargs, which flattens non-zero codes (BSD → 1,
    /// GNU → 123) and leaves stderr as the meaning carrier (agent_delete
    /// reads it that way, exactly like the plugin).
    #[tokio::test]
    async fn loopback_delete_script_raw_exit_codes() {
        let (base, home, work) = delete_home_setup("agent-del-rc");
        let script = POSIX_DELETE_SCRIPT.trim_end_matches('\n');
        let home_s = home.to_str().unwrap();

        // rc 3: HOME can't be resolved → fail closed before any rm.
        let cmd = format!("sh -c '{script}' sh {}", work.display());
        let mut ch = LocalExecChannel::spawn_opts(&cmd, None, Some("/nonexistent-home-xyz/home"))
            .await
            .unwrap();
        ch.close_stdin().await.unwrap();
        assert_eq!(ch.wait_exit(DELETE_WAIT).await, Some(3));
        assert!(ch.stderr_tail().contains("cannot resolve the home folder"));

        // rc 4: a relative path never reaches rm.
        let cmd = format!("sh -c '{script}' sh relative/thing");
        let mut ch = LocalExecChannel::spawn_opts(&cmd, None, Some(home_s))
            .await
            .unwrap();
        ch.close_stdin().await.unwrap();
        assert_eq!(ch.wait_exit(DELETE_WAIT).await, Some(4));
        assert!(ch.stderr_tail().contains("not absolute"));

        // rc 5: the target IS the home folder → refused, nothing removed.
        let cmd = format!("sh -c '{script}' sh {home_s}");
        let mut ch = LocalExecChannel::spawn_opts(&cmd, None, Some(home_s))
            .await
            .unwrap();
        ch.close_stdin().await.unwrap();
        assert_eq!(ch.wait_exit(DELETE_WAIT).await, Some(5));
        assert!(ch.stderr_tail().contains("Refusing to delete"));
        assert!(home.join("secret.txt").exists());

        // rc 0: a plain confirmed victim deletes cleanly.
        let cmd = format!("sh -c '{script}' sh {}", work.display());
        let mut ch = LocalExecChannel::spawn_opts(&cmd, None, Some(home_s))
            .await
            .unwrap();
        ch.close_stdin().await.unwrap();
        assert_eq!(ch.wait_exit(DELETE_WAIT).await, Some(0));
        assert!(!work.exists());
        assert_eq!(
            std::fs::read(home.join("secret.txt")).unwrap(),
            b"HOME SECRET"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// S-3 race pinned deterministically (ubuntu CI 44957791846): a helper
    /// that exits before consuming stdin EPIPEs the payload write. The
    /// write error must NOT be the reported failure — the child's rc 127 +
    /// not-found stderr classifies to the SFTP-fallback arm.
    #[tokio::test]
    async fn delete_epipe_on_write_still_classifies_command_not_found() {
        let (base, home, work) = delete_home_setup("agent-del-epipe");
        let mut t = LoopTransport::new();
        t.home_override = Some(home.to_str().unwrap().to_string());
        t.path_override = Some(String::new());
        t.epipe_on_write = true;
        let e = agent_delete(&t, &[work.to_str().unwrap().to_string()])
            .await
            .expect_err("a missing xargs must fail the delete helper");
        assert_eq!(
            e.kind,
            ErrorKind::Unsupported,
            "EPIPE on the payload write must not mask the rc-127 classification: {e:?}"
        );
        assert!(work.exists(), "the failed helper deleted nothing");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// S-3 (Codie M2b review): a perl host WITHOUT `xargs` — the delete
    /// helper's command-not-found shape (rc 127 + "not found" stderr) must
    /// map to Unsupported so browser_delete takes the documented SFTP-walk
    /// fallback (M2a behavior preserved). The failed helper deletes nothing.
    #[tokio::test]
    async fn loopback_delete_xargs_missing_is_unsupported_fallback() {
        let (base, home, work) = delete_home_setup("agent-del-noxargs");
        let mut t = LoopTransport::new();
        t.home_override = Some(home.to_str().unwrap().to_string());
        // PATH without xargs: the shell itself still runs (spawned by
        // absolute path), but it can't FIND `xargs` → rc 127 with the
        // shell's own not-found spelling (bash-as-sh on macOS: "xargs: No
        // such file or directory"; dash: "xargs: not found"; zsh: "command
        // not found: xargs" — delete_helper_missing covers all three).
        t.path_override = Some(String::new());
        let e = agent_delete(&t, &[work.to_str().unwrap().to_string()])
            .await
            .expect_err("a missing xargs must fail the delete helper");
        assert_eq!(
            e.kind,
            ErrorKind::Unsupported,
            "command-not-found must map to the SFTP-fallback arm: {e:?}"
        );
        assert!(
            work.exists(),
            "the failed helper deleted nothing (fail closed before fallback)"
        );
        assert_eq!(t.exec_opens(), 1, "one helper exec, then the typed error");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The production (xargs-wrapped) shape: a refusal arrives as a
    /// NON-ZERO rc with the meaning on stderr — platform-independent, since
    /// BSD xargs maps child failures to 1 and GNU xargs to 123.
    #[tokio::test]
    async fn loopback_delete_wrapped_refusal_shape() {
        let (base, home, _work) = delete_home_setup("agent-del-wrap");
        let mut t = LoopTransport::new();
        t.home_override = Some(home.to_str().unwrap().to_string());
        let e = agent_delete(&t, &[home.to_str().unwrap().to_string()])
            .await
            .expect_err("home refusal through the production wrapper");
        assert_eq!(e.kind, ErrorKind::Denied, "{e:?}");
        assert!(e.message.contains("Refusing to delete"), "{e:?}");
        assert_eq!(
            std::fs::read(home.join("secret.txt")).unwrap(),
            b"HOME SECRET"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    // ------------------------------------------------------------------
    // U2 planned integration tests (#2, #10, #20, #21)
    // ------------------------------------------------------------------

    /// Finding #2 (P0): under RLIMIT_FSIZE=3 (exact oracle proof), `agent.pl`
    /// looping `syswrite` + checking `stat($f)` length MUST fail non-zero,
    /// preserve existing destination `OLD`, and clean up its staging dir.
    #[tokio::test]
    async fn u2_f2_perl_agent_short_write_under_rlimit_fsize_fails_and_preserves_target() {
        use std::process::Stdio;
        use tokio::io::AsyncWriteExt;

        let dir = std::env::temp_dir().join(format!(
            "taildrop-u2-f2-{}",
            crate::browser::transfer::new_stage_tag()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("file.txt");
        std::fs::write(&target, b"OLD").unwrap();

        let stage =
            crate::browser::transfer::stage_dir_name(&crate::browser::transfer::new_stage_tag());
        let mut stdin_bytes =
            agent_stdin_prefix("recv", &[dir.to_str().unwrap(), &stage, "replace"]).unwrap();
        stdin_bytes.extend_from_slice(&f_record("file.txt", 0o644, 1_700_000_000, 6).unwrap());
        stdin_bytes.extend_from_slice(b"ABCDEF");
        stdin_bytes.push(b'Z');

        let perl = loopback::loopback_perl();
        let mut cmd = tokio::process::Command::new(&perl);
        cmd.arg("-e")
            .arg("my $n = <STDIN>; defined $n or exit 2; read(STDIN, my $c, $n) == $n or exit 2; eval $c; die $@ if $@; exit 0")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        unsafe {
            cmd.pre_exec(|| {
                // Audit Bug #18: explicitly use SIG_DFL (inherited default
                // disposition) so we prove `agent.pl` itself ignores SIGXFSZ
                // and routes EFBIG into checked stage cleanup.
                libc::signal(libc::SIGXFSZ, libc::SIG_DFL);
                let rl = libc::rlimit {
                    rlim_cur: 3,
                    rlim_max: 3,
                };
                if libc::setrlimit(libc::RLIMIT_FSIZE, &rl) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = cmd.spawn().expect("spawn perl with RLIMIT_FSIZE=3");
        {
            let mut stdin = child.stdin.take().unwrap();
            let _ = stdin.write_all(&stdin_bytes).await;
            let _ = stdin.shutdown().await;
        }
        let out = child.wait_with_output().await.unwrap();
        assert!(
            !out.status.success(),
            "short write under RLIMIT_FSIZE=3 must fail non-zero, stdout={:?} stderr={:?}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            std::fs::read(&target).unwrap(),
            b"OLD",
            "existing destination must remain intact when short write fails"
        );
        assert!(
            !dir.join(&stage).exists(),
            "failed agent must clean up its staging dir"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Findings #10 & #20: `AgentSink` bounds stalled writes/reads with
    /// deadlines and captures typed `agent_rc` (including rc-9) on EPIPE writes.
    #[tokio::test]
    async fn u2_f10_f20_agent_sink_deadlines_and_write_epipe_rc9_capture() {
        struct StallingExecChannel {
            rc: u32,
        }
        #[async_trait]
        impl ExecChannel for StallingExecChannel {
            async fn write_all(&mut self, _data: &[u8]) -> Result<(), BrowserError> {
                tokio::time::sleep(Duration::from_secs(30)).await;
                Ok(())
            }
            async fn close_stdin(&mut self) -> Result<(), BrowserError> {
                Ok(())
            }
            async fn read(&mut self, _buf: &mut [u8]) -> Result<usize, BrowserError> {
                tokio::time::sleep(Duration::from_secs(30)).await;
                Ok(0)
            }
            async fn wait_exit(&mut self, _timeout: Duration) -> Option<u32> {
                Some(self.rc)
            }
            fn stderr_tail(&self) -> String {
                String::new()
            }
        }

        struct EpipeRc9Channel;
        #[async_trait]
        impl ExecChannel for EpipeRc9Channel {
            async fn write_all(&mut self, _data: &[u8]) -> Result<(), BrowserError> {
                Err(BrowserError::other(
                    "agent stream write: Broken pipe (os error 32)",
                ))
            }
            async fn close_stdin(&mut self) -> Result<(), BrowserError> {
                Ok(())
            }
            async fn read(&mut self, _buf: &mut [u8]) -> Result<usize, BrowserError> {
                Ok(0)
            }
            async fn wait_exit(&mut self, _timeout: Duration) -> Option<u32> {
                Some(9)
            }
            fn stderr_tail(&self) -> String {
                "perl here is too old (needs 5.22 or newer)\n".to_string()
            }
        }

        struct CustomExecTransport<F: Fn() -> Box<dyn ExecChannel> + Send + Sync> {
            exts: std::collections::BTreeMap<String, String>,
            make: F,
        }
        #[async_trait]
        impl SftpTransport for CustomExecTransport<fn() -> Box<dyn ExecChannel>> {
            async fn realpath(&self, _: &str) -> Result<String, BrowserError> {
                Err(BrowserError::other("no"))
            }
            async fn read_dir(
                &self,
                _: &str,
            ) -> Result<Vec<crate::browser::transport::RemoteNode>, BrowserError> {
                Err(BrowserError::other("no"))
            }
            async fn stat(
                &self,
                _: &str,
            ) -> Result<Option<crate::browser::transport::RemoteNode>, BrowserError> {
                Err(BrowserError::other("no"))
            }
            async fn lstat(
                &self,
                _: &str,
            ) -> Result<Option<crate::browser::transport::RemoteNode>, BrowserError> {
                Err(BrowserError::other("no"))
            }
            async fn mkdir(&self, _: &str, _: u32) -> Result<(), BrowserError> {
                Err(BrowserError::other("no"))
            }
            async fn remove_file(&self, _: &str) -> Result<(), BrowserError> {
                Err(BrowserError::other("no"))
            }
            async fn remove_dir(&self, _: &str) -> Result<(), BrowserError> {
                Err(BrowserError::other("no"))
            }
            async fn rename(&self, _: &str, _: &str) -> Result<(), BrowserError> {
                Err(BrowserError::other("no"))
            }
            async fn posix_rename(&self, _: &str, _: &str) -> Result<(), BrowserError> {
                Err(BrowserError::other("no"))
            }
            async fn hardlink(&self, _: &str, _: &str) -> Result<(), BrowserError> {
                Err(BrowserError::other("no"))
            }
            async fn symlink(&self, _: &str, _: &str) -> Result<(), BrowserError> {
                Err(BrowserError::other("no"))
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
                Err(BrowserError::other("no"))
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
            async fn open_exec(&self, _cmd: &str) -> Result<Box<dyn ExecChannel>, BrowserError> {
                Ok((self.make)())
            }
            async fn close(self: Box<Self>) -> Result<(), BrowserError> {
                Ok(())
            }
        }

        // #10: stalled write times out promptly at io_wait.
        let stall_t = CustomExecTransport {
            exts: Default::default(),
            make: (|| Box::new(StallingExecChannel { rc: 1 }) as Box<dyn ExecChannel>)
                as fn() -> Box<dyn ExecChannel>,
        };
        let err_timeout = AgentSink::open_with_timeouts(
            &stall_t,
            "/tmp",
            "0123456789abcdef",
            false,
            CancellationToken::new(),
            Duration::from_millis(80),
            Duration::from_millis(200),
        )
        .await
        .err()
        .expect("stalled write must time out");
        assert_eq!(err_timeout.kind, ErrorKind::Unreachable, "{err_timeout:?}");

        let cleanup_rc9_t = CustomExecTransport {
            exts: Default::default(),
            make: (|| Box::new(StallingExecChannel { rc: 9 }) as Box<dyn ExecChannel>)
                as fn() -> Box<dyn ExecChannel>,
        };
        let err = AgentSink::open_with_timeouts(
            &cleanup_rc9_t,
            "/tmp",
            "0123456789abcdef",
            false,
            CancellationToken::new(),
            Duration::from_millis(20),
            Duration::from_millis(50),
        )
        .await
        .err()
        .expect("timed-out open must collect cleanup status");
        assert!(
            is_perl_too_old(&err),
            "cleanup rc-9 must retain downgrade marker: {err:?}"
        );

        // #20: write EPIPE collects rc-9 so `is_perl_too_old` fires for cache self-heal.
        let rc9_t = CustomExecTransport {
            exts: Default::default(),
            make: (|| Box::new(EpipeRc9Channel) as Box<dyn ExecChannel>)
                as fn() -> Box<dyn ExecChannel>,
        };
        let err_rc9 = AgentSink::open_with_timeouts(
            &rc9_t,
            "/tmp",
            "0123456789abcdef",
            false,
            CancellationToken::new(),
            Duration::from_secs(2),
            Duration::from_secs(2),
        )
        .await
        .err()
        .expect("EPIPE rc-9 helper must fail");
        assert!(
            is_perl_too_old(&err_rc9),
            "write-phase EPIPE must preserve typed agent_rc=9: {err_rc9:?}"
        );
    }

    /// Finding #21: `probe_agent_cap` rejects a Perl interpreter lacking
    /// `Config{d_syscall}` (returning `ExecNoPerl` instead of `PerlExec`), and
    /// `agent.pl`'s `END` block cleans up `$UNDO` even on an unexpected `die`.
    #[tokio::test]
    async fn u2_f21_probe_rejects_no_syscall_perl_and_end_cleans_stage_on_die() {
        use std::os::unix::fs::PermissionsExt;

        let bin_dir = std::env::temp_dir().join(format!(
            "taildrop-u2-f21-bin-{}",
            crate::browser::transfer::new_stage_tag()
        ));
        std::fs::create_dir_all(&bin_dir).unwrap();
        let fake_perl = bin_dir.join("perl");
        // Emulate a Perl build whose Config{d_syscall} is unset: override
        // %Config before delegating to real perl.
        let real_perl = loopback::loopback_perl();
        std::fs::write(
            &fake_perl,
            format!(
                "#!/bin/sh\nexec \"{real_perl}\" -MConfig -e 'BEGIN {{ $Config{{d_syscall}} = undef }} ' \"$@\"\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_perl, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Wait: passing `-e` twice runs both! Better: wrap via a tiny fake perl
        // that reads stdin and evals after undefining $Config{d_syscall}.
        std::fs::write(
            &fake_perl,
            format!(
                "#!/bin/sh\nexec \"{real_perl}\" -e 'use Config; my $n = <STDIN>; defined $n or exit 2; read(STDIN, my $c, $n) == $n or exit 2; $c =~ s/use Config;/use Config; local \\$Config{{d_syscall}} = undef;/; eval $c; die $@ if $@; exit 0'\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_perl, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut t = LoopTransport::new();
        t.path_override = Some(format!("{}:/usr/bin:/bin", bin_dir.display()));
        assert_eq!(
            probe_agent_cap(&t).await,
            AgentCap::ExecNoPerl,
            "Perl without Config::d_syscall must NOT be cached as PerlExec"
        );

        // Verify END block cleans owned stage on unexpected Perl `die`.
        let work = std::env::temp_dir().join(format!(
            "taildrop-u2-f21-die-{}",
            crate::browser::transfer::new_stage_tag()
        ));
        std::fs::create_dir_all(&work).unwrap();
        let stage =
            crate::browser::transfer::stage_dir_name(&crate::browser::transfer::new_stage_tag());
        // Inject a `die` inside `place_in` in an in-memory copy of AGENT_PL to
        // prove the shipped `END { drop_stage(@$UNDO) if $UNDO }` cleans stage.
        let mutated = AGENT_PL.replace(
            "sub place_in {\n",
            "sub place_in {\n    die \"simulated syscall exception\";\n",
        );
        assert!(mutated.contains("simulated syscall exception"));
        let mut payload = format!("{}\n{}", mutated.len(), mutated).into_bytes();
        payload.extend_from_slice(b"recv\0");
        payload.extend_from_slice(work.to_str().unwrap().as_bytes());
        payload.push(0);
        payload.extend_from_slice(stage.as_bytes());
        payload.push(0);
        payload.extend_from_slice(b"keep\0");
        payload.extend_from_slice(&f_record("a.txt", 0o644, 1_700_000_000, 3).unwrap());
        payload.extend_from_slice(b"abcZ");

        let mut child = tokio::process::Command::new(&real_perl)
            .arg("-e")
            .arg("my $n = <STDIN>; defined $n or exit 2; read(STDIN, my $c, $n) == $n or exit 2; eval $c; die $@ if $@; exit 0")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        {
            use tokio::io::AsyncWriteExt;
            let mut stdin = child.stdin.take().unwrap();
            let _ = stdin.write_all(&payload).await;
            let _ = stdin.shutdown().await;
        }
        let out = child.wait_with_output().await.unwrap();
        assert!(!out.status.success());
        assert!(
            !work.join(&stage).exists(),
            "END block must clean up owned staging dir even when Perl dies unexpectedly"
        );
        let _ = std::fs::remove_dir_all(&bin_dir);
        let _ = std::fs::remove_dir_all(&work);
    }

    /// Holistic U2 (#11 & #12): `agent_delete_with_timeout` bounds `write_all`
    /// and `close_stdin` under ONE overall deadline and returns Unreachable
    /// with an honest potentially-partial deletion message (never `Unsupported`
    /// so callers never retry through SFTP).
    #[tokio::test]
    async fn holistic_u2_f11_f12_delete_bounds_payload_write_and_reports_unknown_partial() {
        struct BlockedWriteChannel;
        #[async_trait]
        impl ExecChannel for BlockedWriteChannel {
            async fn write_all(&mut self, _data: &[u8]) -> Result<(), BrowserError> {
                tokio::time::sleep(Duration::from_secs(30)).await;
                Ok(())
            }
            async fn close_stdin(&mut self) -> Result<(), BrowserError> {
                Ok(())
            }
            async fn read(&mut self, _buf: &mut [u8]) -> Result<usize, BrowserError> {
                Ok(0)
            }
            async fn wait_exit(&mut self, _wait: Duration) -> Option<u32> {
                None
            }
            fn stderr_tail(&self) -> String {
                "rm: started deleting /tmp/a\n".into()
            }
        }
        struct BlockedWriteTransport {
            exts: std::collections::BTreeMap<String, String>,
        }
        #[async_trait]
        impl SftpTransport for BlockedWriteTransport {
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
                Ok(String::new())
            }
            async fn open_read(
                &self,
                _: &str,
            ) -> Result<Box<dyn crate::browser::transport::RemoteReader>, BrowserError>
            {
                Err(BrowserError::unsupported("unused"))
            }
            async fn create_exclusive(
                &self,
                _: &str,
                _: u32,
            ) -> Result<Box<dyn crate::browser::transport::RemoteWriter>, BrowserError>
            {
                Err(BrowserError::unsupported("unused"))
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
            async fn open_exec(&self, _cmd: &str) -> Result<Box<dyn ExecChannel>, BrowserError> {
                Ok(Box::new(BlockedWriteChannel))
            }
            async fn close(self: Box<Self>) -> Result<(), BrowserError> {
                Ok(())
            }
        }

        let t = BlockedWriteTransport {
            exts: Default::default(),
        };
        let start = tokio::time::Instant::now();
        let err = agent_delete_with_timeout(&t, &["/tmp/a".to_string()], Duration::from_millis(80))
            .await
            .expect_err("blocked write_all must time out under overall delete deadline");
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "delete hung past deadline"
        );
        assert_eq!(
            err.kind,
            ErrorKind::Unreachable,
            "must never return Unsupported/SFTP retry: {err:?}"
        );
        assert!(
            err.message.contains("may already have been deleted"),
            "{err:?}"
        );
        assert!(
            err.message.contains("rm: started deleting /tmp/a"),
            "{err:?}"
        );
    }

    /// A cancel record coalesced with Z may already be in PerlIO's buffer.
    /// Keep stdin open to distinguish the X signal from a later EOF.
    #[cfg(unix)]
    #[tokio::test]
    async fn perl_agent_observes_buffered_cancel_before_placement() {
        let tmp = std::env::temp_dir().join(format!(
            "taildrop-perl-buffered-cancel-{}-{}",
            std::process::id(),
            crate::browser::transfer::new_stage_tag()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let tag = crate::browser::transfer::new_stage_tag();
        let stage = stage_dir_name(&tag);
        let mut ch = LocalExecChannel::spawn(AGENT_CMD).await.unwrap();
        let mut input =
            agent_stdin_prefix("recv", &[tmp.to_str().unwrap(), &stage, "keep"]).unwrap();
        input.extend(f_record("one.txt", 0o644, 1_700_000_000, 3).unwrap());
        input.extend_from_slice(b"abcZX");
        ch.write_all(&input).await.unwrap();
        let mut reply = [0u8; 1];
        let result = tokio::time::timeout(Duration::from_secs(5), ch.read(&mut reply)).await;
        // Always settle the child before checking assertions.
        let _ = ch.close_stdin().await;
        let rc = ch.wait_exit(Duration::from_secs(5)).await;
        let placed = tmp.join("one.txt").exists();
        let stage_left = tmp.join(&stage).exists();
        let _ = std::fs::remove_dir_all(&tmp);
        assert_eq!(result.unwrap().unwrap(), 1);
        assert_eq!(rc, Some(0), "stderr={}", ch.stderr_tail());
        assert_eq!(reply[0], b'K', "buffered X must cancel before placement");
        assert!(!placed, "no destination file may be placed after X");
        assert!(!stage_left, "cancel must clean the owned stage");
    }

    /// Holistic U3 (#6): cooperative cross-process cancellation during
    /// `agent.pl` placement stops subsequent mutations, emits `K`, drops
    /// remaining staged entries, and reports `Cancelled` with
    /// `destination_changed = true`.
    #[cfg(unix)]
    #[tokio::test]
    async fn holistic_u3_f6_perl_agent_mid_placement_cancel_emits_k_and_cleans_stage() {
        // 1. Deterministic AgentSink protocol check: cancel during placement
        // writes `X`, closes stdin, awaits `K` + exit 0, and returns Cancelled.
        struct CancelReplyChannel {
            written: Arc<Mutex<Vec<u8>>>,
            stdin_closed: Arc<std::sync::atomic::AtomicBool>,
            cancel: CancellationToken,
            reply: Vec<u8>,
            pos: usize,
            cancel_at: usize,
            signalled: bool,
        }
        #[async_trait]
        impl ExecChannel for CancelReplyChannel {
            async fn write_all(&mut self, data: &[u8]) -> Result<(), BrowserError> {
                self.written.lock().unwrap().extend_from_slice(data);
                Ok(())
            }
            async fn read(&mut self, buf: &mut [u8]) -> Result<usize, BrowserError> {
                if !self.signalled && self.pos == self.cancel_at {
                    self.signalled = true;
                    self.cancel.cancel();
                    std::future::pending::<()>().await;
                }
                if self.pos >= self.reply.len() {
                    return Ok(0);
                }
                let n = buf.len().min(self.reply.len() - self.pos);
                buf[..n].copy_from_slice(&self.reply[self.pos..self.pos + n]);
                self.pos += n;
                Ok(n)
            }
            async fn close_stdin(&mut self) -> Result<(), BrowserError> {
                self.stdin_closed
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            }
            async fn wait_exit(&mut self, _: Duration) -> Option<u32> {
                Some(0)
            }
            fn stderr_tail(&self) -> String {
                String::new()
            }
        }

        // Exercise cancellation between records and halfway through a field.
        for cancel_at in [3, b"Eitem0\0".len()] {
            let written = Arc::new(Mutex::new(Vec::new()));
            let stdin_closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let cancel = CancellationToken::new();
            let ch = Box::new(CancelReplyChannel {
                written: Arc::clone(&written),
                stdin_closed: Arc::clone(&stdin_closed),
                cancel: cancel.clone(),
                reply: b"Eitem0\0Eitem1\0K".to_vec(),
                pos: 0,
                cancel_at,
                signalled: false,
            });
            let mut sink = AgentSink {
                ch,
                stage_name: stage_dir_name("0123456789abcdef"),
                opts: AgentRecvOptions::default(),
                stdin_closed: false,
                placement_started: false,
                placed: false,
                io_wait: Duration::from_secs(5),
                place_wait: Duration::from_secs(5),
                cancel: cancel.clone(),
                last_progress_bytes: 0,
                acked_files: Vec::new(),
                nacked_files: Vec::new(),
            };
            let err = sink
                .place_selective(&["item0".into(), "item1".into()], false, None, &cancel)
                .await
                .expect_err("mid-placement cancel must return Cancelled");
            assert!(crate::browser::transfer::is_cancelled(&err), "{err:?}");
            assert_eq!(err.destination_changed, Some(true));
            assert!(
                err.message.contains("item0"),
                "must preserve earlier placement errors: {err:?}"
            );
            assert!(
                err.message.contains("item1"),
                "must preserve errors read while settling: {err:?}"
            );
            assert!(stdin_closed.load(std::sync::atomic::Ordering::SeqCst));
            {
                let bytes = written.lock().unwrap();
                assert!(
                    bytes.ends_with(b"ZX"),
                    "AgentSink must send Z then X on post-Z cancel (tail={:?})",
                    &bytes[bytes.len().saturating_sub(4)..]
                );
            }
        }

        // 2. Real loopback `perl` execution of vendored `agent.pl`: stage a
        // batch of files, start placement (`Z`), deliver `X` + EOF, and verify
        // real `agent.pl` exits 0, cleans its staging folder, and emits `K` or `Z`.
        let tmp = std::env::temp_dir().join(format!(
            "taildrop-u3-perl-cancel-{}-{}",
            std::process::id(),
            crate::browser::transfer::new_stage_tag()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        // Pre-create conflicts on the first 40 entries so agent.pl writes flushed
        // `C` records immediately, giving our cancel hook a reliable trigger
        // before all later entries (`z_000..z_199`) finish placing.
        for i in 0..40 {
            std::fs::write(tmp.join(format!("a_{i:03}.txt")), b"existing").unwrap();
        }
        let mut real_ch = LocalExecChannel::spawn(AGENT_CMD).await.unwrap();
        let tag = crate::browser::transfer::new_stage_tag();
        let stage_name = stage_dir_name(&tag);
        let prefix =
            agent_stdin_prefix("recv", &[tmp.to_str().unwrap(), &stage_name, "keep"]).unwrap();
        real_ch.write_all(&prefix).await.unwrap();
        for i in 0..40 {
            let name = format!("a_{i:03}.txt");
            real_ch
                .write_all(&f_record(&name, 0o644, 1_700_000_000, 1).unwrap())
                .await
                .unwrap();
            real_ch.write_all(b"x").await.unwrap();
        }
        for i in 0..200 {
            let name = format!("z_{i:03}.txt");
            real_ch
                .write_all(&f_record(&name, 0o644, 1_700_000_000, 1).unwrap())
                .await
                .unwrap();
            real_ch.write_all(b"y").await.unwrap();
        }
        // Send Z, immediately wait for first flushed C record, then send X + EOF.
        real_ch.write_all(b"Z").await.unwrap();
        let mut one = [0u8; 1];
        let n = tokio::time::timeout(Duration::from_secs(5), real_ch.read(&mut one))
            .await
            .expect("agent.pl must flush conflict output promptly")
            .unwrap();
        assert_eq!(n, 1);
        assert_eq!(one[0], b'C');
        let _ = real_ch.write_all(b"X").await;
        real_ch.close_stdin().await.unwrap();
        let mut rest = Vec::new();
        let mut buf = [0u8; 1024];
        loop {
            let k = tokio::time::timeout(Duration::from_secs(5), real_ch.read(&mut buf))
                .await
                .expect("agent.pl reply drain")
                .unwrap();
            if k == 0 {
                break;
            }
            rest.extend_from_slice(&buf[..k]);
        }
        let rc = real_ch.wait_exit(Duration::from_secs(5)).await;
        assert_eq!(rc, Some(0), "stderr={}", real_ch.stderr_tail());
        assert!(
            matches!(rest.last().copied(), Some(b'K') | Some(b'Z')),
            "expected final K or Z marker, got tail {:?}",
            &rest[rest.len().saturating_sub(8)..]
        );
        assert!(
            !tmp.join(&stage_name).exists(),
            "agent.pl must drop its stage dir on cancel"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// Audit Bugs #2 & #3: `agent.pl` `cmd_delete` protects `$HOME` and all
    /// ancestors by kernel `(dev, ino)` identity, refuses a batch containing a
    /// non-canonical alias of `$HOME` (or an ancestor) with exit 5 and ZERO
    /// deletions of earlier batch targets, and unlinks symlinks without
    /// following them into `$HOME`.
    #[tokio::test]
    async fn u2_audit_bug2_bug3_agent_delete_refuses_home_alias_with_zero_deletions() {
        let (base, home, work) = delete_home_setup("u2-bug2-bug3-del");
        // Create an alternate path spelling pointing to the same directory
        // inode as `$HOME` via a symlinked parent (`alias_parent -> base`).
        let alias_parent = base.join("alias_parent");
        std::os::unix::fs::symlink(&base, &alias_parent).unwrap();
        let home_alias = alias_parent.join("home");
        // Also create a symlink INSIDE `work` pointing to `$HOME`: deleting
        // `work` must unlink the symlink itself without touching `$HOME`.
        let link_to_home = work.join("link-to-home");
        std::os::unix::fs::symlink(&home, &link_to_home).unwrap();

        let mut t = LoopTransport::new();
        t.home_override = Some(home.to_str().unwrap().to_string());

        // 1. Batch [work, home_alias]: pre-validation MUST reject the entire
        //    batch (exit 5 -> Denied) BEFORE deleting `work`.
        let err = agent_delete(
            &t,
            &[
                work.to_str().unwrap().to_string(),
                home_alias.to_str().unwrap().to_string(),
            ],
        )
        .await
        .expect_err("batch containing home (dev, ino) alias must be refused");
        assert_eq!(err.kind, ErrorKind::Denied, "{err:?}");
        assert_eq!(err.agent_rc, Some(5), "{err:?}");
        assert!(
            work.join("item.txt").exists(),
            "batch refusal must perform ZERO deletions on earlier targets"
        );
        assert_eq!(
            std::fs::read(home.join("secret.txt")).unwrap(),
            b"HOME SECRET"
        );

        // 2. Ancestor of `$HOME` (`base`) is also refused by (dev, ino).
        let err_anc = agent_delete(&t, &[base.to_str().unwrap().to_string()])
            .await
            .expect_err("ancestor of HOME must be refused");
        assert_eq!(err_anc.kind, ErrorKind::Denied, "{err_anc:?}");
        assert!(work.join("item.txt").exists());

        // 3. Confirmed `work` (which contains a symlink to `$HOME`) deletes
        //    cleanly through held handles without following the symlink.
        agent_delete(&t, &[work.to_str().unwrap().to_string()])
            .await
            .expect("confirmed tree with symlink to home must delete safely");
        assert!(!work.exists());
        assert_eq!(
            std::fs::read(home.join("secret.txt")).unwrap(),
            b"HOME SECRET",
            "symlink target ($HOME) must remain completely untouched"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Audit Bug #5: `agent_rename` uses `agent.pl`'s atomic no-replace
    /// `cmd_rename`, renaming cleanly when the destination is absent and
    /// returning `ErrorKind::Exists` WITHOUT replacing when it already exists.
    #[tokio::test]
    async fn u2_audit_bug5_agent_rename_atomic_no_replace() {
        let base = std::env::temp_dir().join(format!(
            "taildrop-u2-bug5-rename-{}",
            crate::browser::transfer::new_stage_tag()
        ));
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join("a.txt"), b"from-a").unwrap();
        std::fs::write(base.join("existing.txt"), b"keep-existing").unwrap();

        let t = LoopTransport::new();
        let dir = base.to_str().unwrap();

        // Collision: must fail with Exists and preserve both files untouched.
        let err = agent_rename(&t, dir, "a.txt", "existing.txt")
            .await
            .expect_err("existing destination must never be replaced");
        assert_eq!(err.kind, ErrorKind::Exists, "{err:?}");
        assert_eq!(err.agent_rc, Some(17), "{err:?}");
        assert_eq!(std::fs::read(base.join("a.txt")).unwrap(), b"from-a");
        assert_eq!(
            std::fs::read(base.join("existing.txt")).unwrap(),
            b"keep-existing"
        );

        // Non-colliding rename succeeds.
        agent_rename(&t, dir, "a.txt", "b.txt")
            .await
            .expect("atomic no-replace rename must succeed");
        assert!(!base.join("a.txt").exists());
        assert_eq!(std::fs::read(base.join("b.txt")).unwrap(), b"from-a");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Audit Bug #16: `agent.pl`'s `check_stage` evaluates `names_in($S)` in
    /// list context (`@e == 0`), rejecting a non-empty 0700 stage directory
    /// instead of treating scalar-context `sort` (`undef`) as empty.
    #[tokio::test]
    async fn u3_audit_bug16_perl_check_stage_rejects_nonempty_stage() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Stdio;
        use tokio::io::AsyncWriteExt;

        let dir = std::env::temp_dir().join(format!(
            "taildrop-u3-bug16-{}",
            crate::browser::transfer::new_stage_tag()
        ));
        let nonempty = dir.join("stage-nonempty");
        let empty = dir.join("stage-empty");
        std::fs::create_dir_all(&nonempty).unwrap();
        std::fs::create_dir_all(&empty).unwrap();
        std::fs::set_permissions(&nonempty, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&empty, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(nonempty.join("planted.txt"), b"x").unwrap();

        // Replace only the top-level dispatch of AGENT_PL with direct calls to
        // `check_stage` on both an empty and a non-empty 0700 stage directory.
        let harness = AGENT_PL.replace(
            "my $cmd = field();",
            "opendir(my $e1, $ARGV[0]) or die $!;\n\
             opendir(my $e2, $ARGV[1]) or die $!;\n\
             print((check_stage($e1) ? \"1\" : \"0\") . \":\" . (check_stage($e2) ? \"1\" : \"0\") . \"\\n\");\n\
             exit 0;\n\
             my $cmd = field();",
        );
        let perl = loopback::loopback_perl();
        let mut child = tokio::process::Command::new(&perl)
            .arg("-e")
            .arg("my $n = <STDIN>; defined $n or exit 2; read(STDIN, my $c, $n) == $n or exit 2; eval $c; die $@ if $@; exit 0")
            .arg(nonempty.to_str().unwrap())
            .arg(empty.to_str().unwrap())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        {
            let mut stdin = child.stdin.take().unwrap();
            let payload = format!("{}\n{}", harness.len(), harness);
            stdin.write_all(payload.as_bytes()).await.unwrap();
            stdin.shutdown().await.unwrap();
        }
        let out = child.wait_with_output().await.unwrap();
        assert!(
            out.status.success(),
            "harness failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(
            stdout.trim(),
            "0:1",
            "check_stage MUST return false (0) on non-empty stage and true (1) on empty stage"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Audit Bug #17: when `agent.pl`'s `drop_stage` fails to remove the stage
    /// directory (e.g. parent becomes unwritable before cleanup), `agent.pl`
    /// discloses the retained stage path on stderr and exits with distinct
    /// status `7`, and `AgentSink::remove` propagates a `BrowserError` with
    /// `destination_changed == Some(true)` and stage-path disclosure.
    #[tokio::test]
    async fn u3_audit_bug17_perl_drop_stage_failure_propagates_rc7_and_stage_path() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "taildrop-u3-bug17-{}",
            crate::browser::transfer::new_stage_tag()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let tag = crate::browser::transfer::new_stage_tag();
        let stage_name = crate::browser::transfer::stage_dir_name(&tag);
        let t = LoopTransport::new();
        let mut sink = AgentSink::open(&t, dir.to_str().unwrap(), &tag, false)
            .await
            .expect("AgentSink::open");
        sink.file_begin(
            "a.txt",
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

        // Wait briefly until `agent.pl` has created the staged file, then lock
        // `dir` read-only (0500) so `rmdir($stage)` fails with EACCES during
        // `drop_stage` on EOF cleanup.
        let stage_path = dir.join(&stage_name);
        for _ in 0..50 {
            if stage_path.join("a.txt").exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            stage_path.exists(),
            "stage must exist before locking parent"
        );
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();

        let err = sink
            .remove()
            .await
            .expect_err("failed drop_stage MUST propagate cleanup error instead of Ok(())");
        // Restore permissions immediately for cleanup.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        assert_eq!(err.agent_rc, Some(7), "expected distinct rc 7: {err:?}");
        assert_eq!(
            err.destination_changed,
            Some(true),
            "retained stage must set destination_changed=true: {err:?}"
        );
        assert!(
            err.message.contains(&stage_name),
            "cleanup error must disclose retained stage path: {err:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Audit Bug #19 (Perl side): an exception in the window between
    /// `mkdir($stage, 0700)` and `$UNDO = ...` still removes the newly created
    /// empty stage directory via `$UNDO_RAW`.
    #[tokio::test]
    async fn u3_audit_bug19_perl_agent_cleans_stage_between_mkdir_and_undo() {
        use std::process::Stdio;
        use tokio::io::AsyncWriteExt;

        let dir = std::env::temp_dir().join(format!(
            "taildrop-u3-bug19-pl-{}",
            crate::browser::transfer::new_stage_tag()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let stage =
            crate::browser::transfer::stage_dir_name(&crate::browser::transfer::new_stage_tag());
        let mutated = AGENT_PL.replace(
            "my $S = open_dir_at($D, $stage)",
            "die \"simulated post-mkdir failure\"; my $S = open_dir_at($D, $stage)",
        );
        assert!(mutated.contains("simulated post-mkdir failure"));
        let mut payload = format!("{}\n{}", mutated.len(), mutated).into_bytes();
        payload.extend_from_slice(b"recv\0");
        payload.extend_from_slice(dir.to_str().unwrap().as_bytes());
        payload.push(0);
        payload.extend_from_slice(stage.as_bytes());
        payload.push(0);
        payload.extend_from_slice(b"keep\0");

        let perl = loopback::loopback_perl();
        let mut child = tokio::process::Command::new(&perl)
            .arg("-e")
            .arg("my $n = <STDIN>; defined $n or exit 2; read(STDIN, my $c, $n) == $n or exit 2; eval $c; die $@ if $@; exit 0")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        {
            let mut stdin = child.stdin.take().unwrap();
            let _ = stdin.write_all(&payload).await;
            let _ = stdin.shutdown().await;
        }
        let out = child.wait_with_output().await.unwrap();
        assert!(!out.status.success());
        assert!(
            !dir.join(&stage).exists(),
            "provisional $UNDO_RAW must remove stage created before $UNDO assignment"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn oracle_perl_provisional_changed_stage_is_disclosed() {
        let dir = std::env::temp_dir().join(format!(
            "taildrop-oracle-stage-{}",
            crate::browser::transfer::new_stage_tag()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let stage =
            crate::browser::transfer::stage_dir_name(&crate::browser::transfer::new_stage_tag());
        let harness = AGENT_PL.replace(
            "my $S = open_dir_at($D, $stage)",
            "chmod(0500, $stage) or die $!; bail(\"post-mkdir failure\", 6); my $S = open_dir_at($D, $stage)",
        );
        let mut payload = format!("{}\n{}", harness.len(), harness).into_bytes();
        for field in ["recv", dir.to_str().unwrap(), &stage, "keep"] {
            payload.extend_from_slice(field.as_bytes());
            payload.push(0);
        }
        use tokio::io::AsyncWriteExt;
        let mut child = tokio::process::Command::new(loopback::loopback_perl())
            .arg("-e").arg("my $n = <STDIN>; defined $n or exit 2; read(STDIN, my $c, $n) == $n or exit 2; eval $c; die $@ if $@; exit 0")
            .stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped())
            .kill_on_drop(true).spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(&payload).await.unwrap();
        drop(stdin);
        let output = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(7), "{stderr}");
        assert!(
            stderr.contains(dir.join(&stage).to_str().unwrap()),
            "{stderr}"
        );
        assert!(dir.join(&stage).exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Audit Bug #12: `check_stage` and `drop_raw_stage` accept inherited
    /// `S_ISGID` (`02700`) on setgid destination directories while still
    /// rejecting `S_ISUID` (`04700`), `S_ISVTX` (`01700`), and group/other
    /// permissions (`02750`).
    #[tokio::test]
    async fn audit_bug12_perl_stage_checks_allow_inherited_setgid_only() {
        use std::process::Stdio;
        use tokio::io::AsyncWriteExt;

        let dir = std::env::temp_dir().join(format!(
            "taildrop-bug12-sgid-{}",
            crate::browser::transfer::new_stage_tag()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let harness = AGENT_PL.replace(
            "my $cmd = field();",
            r#"my $base = $ARGV[0];
my $gid = $( + 0;
my @results;
for my $spec (["sgid", 02700], ["suid", 04700], ["sticky", 01700], ["gperm", 02750]) {
    my ($name, $mode) = @$spec;
    my $p = "$base/$name";
    mkdir($p, 0700) or die "mkdir $p: $!";
    chown(-1, $gid, $p);
    chmod($mode, $p) or die "chmod $name: $!";
    opendir(my $h, $p) or die "opendir $p: $!";
    my $ok = check_stage($h) ? 1 : 0;
    closedir($h);
    push @results, "$name=$ok";
}
# Also verify drop_raw_stage removes a 02700 stage cleanly without setting CLEANUP_FAILED
my $D = open_top($base);
my $raw_ok = drop_raw_stage($D, "sgid", $base) ? 1 : 0;
my $raw_exists = -e "$base/sgid" ? 1 : 0;
closedir($D);
print join(",", @results), ",raw_ok=$raw_ok,raw_exists=$raw_exists,cf=$CLEANUP_FAILED\n";
exit 0;
my $cmd = field();"#,
        );
        let payload = format!("{}\n{}", harness.len(), harness);
        let mut child = tokio::process::Command::new(loopback::loopback_perl())
            .arg("-e")
            .arg("my $n = <STDIN>; defined $n or exit 2; read(STDIN, my $c, $n) == $n or exit 2; eval $c; die $@ if $@; exit 0")
            .arg(dir.to_str().unwrap())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        {
            let mut stdin = child.stdin.take().unwrap();
            stdin.write_all(payload.as_bytes()).await.unwrap();
            stdin.shutdown().await.unwrap();
        }
        let out = child.wait_with_output().await.unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(out.status.success(), "stderr={stderr}");
        assert_eq!(
            stdout.trim(),
            "sgid=1,suid=0,sticky=0,gperm=0,raw_ok=1,raw_exists=0,cf=0",
            "expected setgid 02700 accepted and removed, suid/sticky/gperm rejected"
        );
    }

    /// Audit Bug #63: `agent.pl:cmd_delete` deduplicates parent dirfds and
    /// closes target dirfds after `scan_protected` so deleting many sibling
    /// directories succeeds even under a tight `RLIMIT_NOFILE = 64`.
    #[tokio::test]
    async fn audit_bug63_perl_cmd_delete_many_dirs_under_low_nofile() {
        use std::process::Stdio;
        use tokio::io::AsyncWriteExt;

        let base = std::env::temp_dir().join(format!(
            "taildrop-bug63-nofile-{}",
            crate::browser::transfer::new_stage_tag()
        ));
        let home = base.join("home");
        let work = base.join("work");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        let mut paths = Vec::with_capacity(80);
        for i in 0..80 {
            let d = work.join(format!("dir_{i:03}"));
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("f.txt"), b"x").unwrap();
            paths.push(d.to_str().unwrap().to_string());
        }
        let count_s = paths.len().to_string();
        let mut fields: Vec<&str> = Vec::with_capacity(paths.len() + 1);
        fields.push(&count_s);
        for p in &paths {
            fields.push(p.as_str());
        }
        let payload = agent_stdin_prefix("delete", &fields).unwrap();

        let mut cmd = tokio::process::Command::new(loopback::loopback_perl());
        cmd.arg("-e")
            .arg("my $n = <STDIN>; defined $n or exit 2; read(STDIN, my $c, $n) == $n or exit 2; eval $c; die $@ if $@; exit 0")
            .env("HOME", home.to_str().unwrap())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        unsafe {
            cmd.pre_exec(|| {
                // 80 sibling dirs would previously hold 160 dirfds (> 64) and
                // fail with EMFILE. With deduplicated parent + closed scan fds,
                // peak open fds stay tiny and all 80 delete cleanly.
                let mut cur = libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                };
                if libc::getrlimit(libc::RLIMIT_NOFILE, &mut cur) == 0 {
                    let lim = libc::rlimit {
                        rlim_cur: 64.min(cur.rlim_max),
                        rlim_max: cur.rlim_max,
                    };
                    let _ = libc::setrlimit(libc::RLIMIT_NOFILE, &lim);
                }
                Ok(())
            });
        }
        let mut child = cmd.spawn().expect("spawn perl under low RLIMIT_NOFILE");
        {
            let mut stdin = child.stdin.take().unwrap();
            stdin.write_all(&payload).await.unwrap();
            stdin.shutdown().await.unwrap();
        }
        let out = child.wait_with_output().await.unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        let remaining = std::fs::read_dir(&work).unwrap().count();
        let _ = std::fs::remove_dir_all(&base);
        assert!(
            out.status.success(),
            "deleting 80 dirs under RLIMIT_NOFILE=64 must succeed: rc={:?} stderr={stderr}",
            out.status.code()
        );
        assert_eq!(remaining, 0, "all 80 sibling dirs must be deleted");
    }

    /// Audit Bug #64: `agent.pl:unsafe_fs()` recognizes `EOPNOTSUPP` and
    /// `ENOTSUP` so `cmd_rename` exits with status `22` on non-atomic disks.
    #[tokio::test]
    async fn audit_bug64_perl_unsafe_fs_recognizes_eopnotsupp_and_enotsup() {
        use std::process::Stdio;
        use tokio::io::AsyncWriteExt;

        let harness = AGENT_PL.replace(
            "my $cmd = field();",
            r#"my @res;
for my $name (qw(EINVAL ENOSYS EOPNOTSUPP ENOTSUP EEXIST)) {
    my $val = eval "Errno::$name()";
    if (defined $val) {
        $! = $val;
        push @res, "$name=" . (unsafe_fs() ? 1 : 0);
    }
}
print join(",", @res), "\n";
exit 0;
my $cmd = field();"#,
        );
        let payload = format!("{}\n{}", harness.len(), harness);
        let mut child = tokio::process::Command::new(loopback::loopback_perl())
            .arg("-e")
            .arg("my $n = <STDIN>; defined $n or exit 2; read(STDIN, my $c, $n) == $n or exit 2; eval $c; die $@ if $@; exit 0")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        {
            let mut stdin = child.stdin.take().unwrap();
            stdin.write_all(payload.as_bytes()).await.unwrap();
            stdin.shutdown().await.unwrap();
        }
        let out = child.wait_with_output().await.unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "stderr={stderr}");
        let trimmed = stdout.trim();
        assert!(trimmed.contains("EINVAL=1"), "{trimmed}");
        assert!(trimmed.contains("ENOSYS=1"), "{trimmed}");
        assert!(trimmed.contains("EOPNOTSUPP=1"), "{trimmed}");
        assert!(trimmed.contains("ENOTSUP=1"), "{trimmed}");
        assert!(trimmed.contains("EEXIST=0"), "{trimmed}");
    }

    // ---- Agent Protocol v2 loopback integration tests (real Perl) ---------

    fn sha256_hex(data: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        format!("{:x}", Sha256::digest(data))
    }

    #[tokio::test]
    async fn v2_loopback_resumable_stage_reuses_resumes_at_offset_and_cleans_on_explicit_x() {
        use std::os::unix::fs::PermissionsExt;

        let dst = temp_root("v2-resumable");
        let tag = new_stage_tag();
        let stage_path = dst.join(stage_dir_name(&tag));
        let txid = "tx-v2-resumable-0001";
        let t = LoopTransport::new();

        let done_data = b"already finished file content\n";
        let mut big_data = vec![0u8; 64 * 1024];
        for (i, b) in big_data.iter_mut().enumerate() {
            *b = ((i * 31 + 7) & 0xff) as u8;
        }
        let split = 32 * 1024;

        // 1. Initial resumable run: finish `done.txt` with verified H, stream
        //    only the first 32 KiB of `sub/big.bin`, then simulate transient
        //    disconnect (EOF without `X`).
        let opts = AgentRecvOptions {
            v2: true,
            resumable_txid: Some(txid.to_string()),
            stream_acks: true,
        };
        let mut sink1 = AgentSink::open_v2(
            &t,
            dst.to_str().unwrap(),
            &tag,
            false,
            opts.clone(),
            CancellationToken::new(),
        )
        .await
        .expect("open_v2 resumable");
        sink1
            .file_begin(
                "done.txt",
                &FileMeta {
                    size: done_data.len() as u64,
                    mode: 0o644,
                    mtime: 1_700_000_001,
                },
            )
            .await
            .unwrap();
        sink1.file_chunk(done_data).await.unwrap();
        sink1.file_end(0o644, 1_700_000_001).await.unwrap();
        sink1
            .file_verify_sha256(&sha256_hex(done_data))
            .await
            .unwrap();
        assert_eq!(sink1.acked_files(), &["done.txt"]);

        sink1.dir_begin("sub", 0o755, 1_700_000_002).await.unwrap();
        sink1
            .file_begin(
                "sub/big.bin",
                &FileMeta {
                    size: big_data.len() as u64,
                    mode: 0o644,
                    mtime: 1_700_000_003,
                },
            )
            .await
            .unwrap();
        sink1.file_chunk(&big_data[..split]).await.unwrap();
        // Transient disconnect (NO `X` cancel byte): stage must survive!
        sink1.disconnect_preserve_stage().await.unwrap();

        assert!(
            stage_path.is_dir(),
            "resumable stage must survive unexpected EOF"
        );
        assert_eq!(
            std::fs::read_to_string(stage_path.join(".tailfiles-txid"))
                .unwrap()
                .trim(),
            txid
        );
        assert_eq!(
            std::fs::read(stage_path.join("done.txt")).unwrap(),
            done_data
        );
        assert_eq!(
            std::fs::read(stage_path.join("sub/big.bin")).unwrap(),
            &big_data[..split]
        );
        assert!(!dst.join("done.txt").exists(), "not placed yet");

        // 2. Security: reopening with wrong txid must fail closed WITHOUT deleting stage!
        let bad_opts = AgentRecvOptions {
            v2: true,
            resumable_txid: Some("tx-wrong-99999999".to_string()),
            stream_acks: false,
        };
        let wrong_res = async {
            let mut s = AgentSink::open_v2(
                &t,
                dst.to_str().unwrap(),
                &tag,
                false,
                bad_opts,
                CancellationToken::new(),
            )
            .await?;
            s.place(&[], false).await.map(|_| ())
        }
        .await;
        assert!(wrong_res.is_err(), "wrong txid must refuse reopen");
        assert!(
            stage_path.join("done.txt").exists(),
            "refused reopen must NEVER delete existing stage"
        );

        // 3. Security: widened stage permissions (0755) must refuse reopen!
        std::fs::set_permissions(&stage_path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let perm_res = async {
            let mut s = AgentSink::open_v2(
                &t,
                dst.to_str().unwrap(),
                &tag,
                false,
                opts.clone(),
                CancellationToken::new(),
            )
            .await?;
            s.place(&[], false).await.map(|_| ())
        }
        .await;
        assert!(perm_res.is_err(), "0755 stage must refuse reopen");
        std::fs::set_permissions(&stage_path, std::fs::Permissions::from_mode(0o700)).unwrap();

        // 4. Resume with matching txid: verify [0..32KiB) prefix SHA-256 via `R`,
        //    append remaining 32 KiB, verify full 64 KiB via `H`, and place!
        let mut sink2 = AgentSink::open_v2(
            &t,
            dst.to_str().unwrap(),
            &tag,
            false,
            opts.clone(),
            CancellationToken::new(),
        )
        .await
        .expect("reopen resumable stage");
        sink2.dir_begin("sub", 0o755, 1_700_000_002).await.unwrap();
        sink2
            .file_resume_begin(
                "sub/big.bin",
                &FileMeta {
                    size: big_data.len() as u64,
                    mode: 0o644,
                    mtime: 1_700_000_003,
                },
                split as u64,
                &sha256_hex(&big_data[..split]),
            )
            .await
            .unwrap();
        sink2.file_chunk(&big_data[split..]).await.unwrap();
        sink2.file_end(0o644, 1_700_000_003).await.unwrap();
        sink2
            .file_verify_sha256(&sha256_hex(&big_data))
            .await
            .unwrap();
        sink2.dir_end().await.unwrap();
        let (conflicts, errors) = sink2
            .place(&["done.txt".into(), "sub".into()], false)
            .await
            .unwrap();
        assert!(conflicts.is_empty(), "{conflicts:?}");
        assert!(errors.is_empty(), "{errors:?}");
        sink2.remove().await.unwrap();

        assert_eq!(std::fs::read(dst.join("done.txt")).unwrap(), done_data);
        assert_eq!(std::fs::read(dst.join("sub/big.bin")).unwrap(), big_data);
        assert!(
            !dst.join(".tailfiles-txid").exists(),
            ".tailfiles-txid marker must never leak into destination"
        );
        assert!(
            stage_leftovers(&dst).is_empty(),
            "stage must be removed after placement"
        );

        // 5. Explicit `X` cancel on a resumable stage MUST delete the stage cleanly.
        let tag2 = new_stage_tag();
        let stage2 = dst.join(stage_dir_name(&tag2));
        let mut sink3 = AgentSink::open_v2(
            &t,
            dst.to_str().unwrap(),
            &tag2,
            false,
            AgentRecvOptions {
                v2: true,
                resumable_txid: Some("tx-v2-cancel-0002".into()),
                stream_acks: false,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        sink3
            .file_begin(
                "ephemeral.txt",
                &FileMeta {
                    size: 5,
                    mode: 0o644,
                    mtime: 1_700_000_000,
                },
            )
            .await
            .unwrap();
        sink3.file_chunk(b"hello").await.unwrap();
        sink3.file_end(0o644, 1_700_000_000).await.unwrap();
        sink3.cancel_explicit().await.unwrap();
        assert!(
            !stage2.exists(),
            "explicit X cancel must delete resumable stage"
        );
        assert!(!dst.join("ephemeral.txt").exists());
        let _ = std::fs::remove_dir_all(&dst);
    }

    #[tokio::test]
    async fn v2_loopback_resume_prefix_mismatch_fails_closed_with_rc12() {
        let dst = temp_root("v2-prefix-mismatch");
        let tag = new_stage_tag();
        let stage_path = dst.join(stage_dir_name(&tag));
        let txid = "tx-v2-prefix-0001";
        let t = LoopTransport::new();
        let opts = AgentRecvOptions {
            v2: true,
            resumable_txid: Some(txid.to_string()),
            stream_acks: true,
        };

        // Stage 16 bytes, then disconnect preserving stage.
        let mut s1 = AgentSink::open_v2(
            &t,
            dst.to_str().unwrap(),
            &tag,
            false,
            opts.clone(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        s1.file_begin(
            "part.bin",
            &FileMeta {
                size: 32,
                mode: 0o644,
                mtime: 1_700_000_000,
            },
        )
        .await
        .unwrap();
        s1.file_chunk(b"0123456789abcdef").await.unwrap();
        s1.disconnect_preserve_stage().await.unwrap();
        assert_eq!(
            std::fs::read(stage_path.join("part.bin")).unwrap(),
            b"0123456789abcdef"
        );

        // Resume at offset 16 with WRONG prefix SHA-256 -> fails with rc 12!
        let wrong_prefix = sha256_hex(b"WRONG_PREFIX_16!");
        let mut s2 = AgentSink::open_v2(
            &t,
            dst.to_str().unwrap(),
            &tag,
            false,
            opts,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let res = async {
            s2.file_resume_begin(
                "part.bin",
                &FileMeta {
                    size: 32,
                    mode: 0o644,
                    mtime: 1_700_000_000,
                },
                16,
                &wrong_prefix,
            )
            .await?;
            s2.file_chunk(b"ghijklmnopqrstuv").await?;
            s2.file_end(0o644, 1_700_000_000).await?;
            s2.file_verify_sha256(&sha256_hex(b"0123456789abcdefghijklmnopqrstuv"))
                .await
        }
        .await;
        let err = res.expect_err("prefix SHA-256 mismatch must fail closed");
        assert!(
            is_resume_mismatch(&err),
            "expected typed rc 12 resume mismatch, got: {err:?}"
        );
        // Existing staged prefix must not have been overwritten or placed.
        assert_eq!(
            std::fs::read(stage_path.join("part.bin")).unwrap(),
            b"0123456789abcdef"
        );
        assert!(!dst.join("part.bin").exists());
        let _ = std::fs::remove_dir_all(&dst);
    }

    #[tokio::test]
    async fn v2_loopback_sha256_corruption_rejected_with_rc11_before_placement() {
        let dst = temp_root("v2-sha-corrupt");
        let tag = new_stage_tag();
        let stage_path = dst.join(stage_dir_name(&tag));
        let t = LoopTransport::new();
        let opts = AgentRecvOptions {
            v2: true,
            resumable_txid: Some("tx-v2-corrupt-001".to_string()),
            stream_acks: true,
        };

        let mut sink = AgentSink::open_v2(
            &t,
            dst.to_str().unwrap(),
            &tag,
            false,
            opts,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        sink.file_begin(
            "good.txt",
            &FileMeta {
                size: 4,
                mode: 0o644,
                mtime: 1_700_000_000,
            },
        )
        .await
        .unwrap();
        sink.file_chunk(b"good").await.unwrap();
        sink.file_end(0o644, 1_700_000_000).await.unwrap();
        sink.file_verify_sha256(&sha256_hex(b"good")).await.unwrap();

        sink.file_begin(
            "corrupt.txt",
            &FileMeta {
                size: 7,
                mode: 0o644,
                mtime: 1_700_000_000,
            },
        )
        .await
        .unwrap();
        sink.file_chunk(b"corrupt").await.unwrap();
        sink.file_end(0o644, 1_700_000_000).await.unwrap();
        let err = sink
            .file_verify_sha256(&sha256_hex(b"different-bytes"))
            .await
            .expect_err("corrupt SHA-256 must be rejected before placement");
        assert!(
            is_checksum_mismatch(&err),
            "expected typed rc 11 checksum mismatch, got: {err:?}"
        );
        assert!(
            sink.nacked_files()
                .iter()
                .any(|(r, m)| r == "corrupt.txt" && m.contains("sha256")),
            "expected N NACK frame for corrupt.txt: {:?}",
            sink.nacked_files()
        );
        assert!(
            !stage_path.join("corrupt.txt").exists(),
            "corrupt staged file must be unlinked immediately"
        );
        assert!(
            stage_path.join("good.txt").exists(),
            "earlier verified file survives in resumable stage"
        );
        assert!(!dst.join("corrupt.txt").exists());
        assert!(!dst.join("good.txt").exists());
        let _ = std::fs::remove_dir_all(&dst);
    }

    #[tokio::test]
    async fn v2_loopback_agent_free_space_queries_filesystem_bytes() {
        let dir = temp_root("v2-space");
        let t = LoopTransport::new();
        let info = agent_space_info(&t, dir.to_str().unwrap())
            .await
            .expect("agent_space_info on temp dir");
        assert!(info.available_bytes > 0, "{info:?}");
        assert!(info.total_bytes >= info.available_bytes, "{info:?}");
        let free = agent_free_space(&t, dir.to_str().unwrap())
            .await
            .expect("agent_free_space on temp dir");
        assert!(free > 0);
        // Relative path refused client-side; nonexistent dir refused remote-side.
        assert!(agent_free_space(&t, "relative/path").await.is_err());
        assert!(
            agent_free_space(&t, &format!("{}/nonexistent-dir", dir.display()))
                .await
                .is_err()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
