//! russh + russh-sftp client — the M0-proven transport (GO decision).
//! Patterns ported from the M0 spike (`m0-spike/src/main.rs`): raw VERSION
//! extension capture on a dedicated channel, banner-based auth refusals,
//! per-flavor host-key pinning, bounded connect/auth/op timeouts.
//!
//! Auth is key-file + ssh-agent ONLY. There is no password and no
//! keyboard-interactive code path in this module, so an auth prompt can
//! never hang the UI (plugin BatchMode equivalent, invariant §4.6/§6.5).
//!
//! Shell-out fallback: NOT implemented in M1 (M0 verdict). The
//! `transport::SftpTransport` trait is the documented seam it would slot
//! into, with the exact non-interactive ssh options recorded in m0-report
//! §7 if it is ever needed.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use russh::keys::agent::client::{AgentClient, AgentStream};
use russh::keys::agent::AgentIdentity;
use russh::keys::{self, PrivateKeyWithHashAlg, PublicKeyOrCertificate};
use russh::{client, ChannelMsg, Disconnect};
use russh_sftp::client::error::Error as SftpClientError;
use russh_sftp::client::RawSftpSession;
use russh_sftp::protocol::{FileAttributes, FileType, OpenFlags, Packet, StatusCode};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch, Notify};

use crate::browser::transport::{
    classify_message, RemoteNode, RemoteReader, RemoteWriter, SftpTransport,
};
use crate::browser::trust::TrustStore;
use crate::browser::{BrowserError, ErrorKind, ServerFlavor};

/// Connect timeout for the SSH transport handshake (spike: 10 s).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Overall budget for the (multi-method, non-interactive) auth phase.
const AUTH_TIMEOUT: Duration = Duration::from_secs(25);
/// Per-operation SFTP timeout once the session is up.
const OP_TIMEOUT_SECS: u64 = 30;
/// Raw VERSION exchange timeout (spike: 8 s).
const RAW_TIMEOUT_SECS: u64 = 10;
/// Banner sniff read timeout.
const BANNER_TIMEOUT: Duration = Duration::from_secs(8);
/// Banner lines are ≤255 chars per RFC 4253; refuse longer ones.
const BANNER_MAX: usize = 256;
/// Max preliminary RFC 4253 informational lines before `SSH-` (Finding #35).
const BANNER_MAX_LINES: usize = 64;
/// Max total bytes read while scanning preliminary banner lines (Finding #35).
const BANNER_MAX_TOTAL_BYTES: usize = 8192;
/// Post-authentication SFTP channel/subsystem/init setup budget (Finding #26).
const SFTP_SETUP_TIMEOUT: Duration = Duration::from_secs(30);
/// Per-exec channel open + exec request budget (Finding #26).
const EXEC_OPEN_TIMEOUT: Duration = Duration::from_secs(20);
/// Process deadline for `ssh -G` config lookup (Finding #27).
const SSH_CONFIG_TIMEOUT: Duration = Duration::from_secs(5);
/// Bounded `fsync@openssh.com` timeout on close (slow HDD/NAS flush tolerance).
const FSYNC_TIMEOUT_SECS: u64 = 180;
const FSYNC_TIMEOUT: Duration = Duration::from_secs(FSYNC_TIMEOUT_SECS);
/// Bounded SSH disconnect teardown timeout so dead peers never stall close.
const DISCONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// Default liveness probe timeout for pooled sessions.
const SESSION_POOL_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// SSH channel receive window size (8 MiB) to sustain pipelined WAN/DERP transfers.
const SFTP_WINDOW_SIZE: u32 = 8 * 1024 * 1024;
/// Maximum single SSH packet payload size (safe russh upper bound).
const SFTP_MAX_PACKET_SIZE: u32 = 65535;
/// Soft backpressure threshold for queued exec stdout bytes before pausing
/// the background channel pump (well above russh's 100-packet buffer so
/// concurrent stdin writes + stdout/stderr replies never deadlock).
const EXEC_STDOUT_BACKPRESSURE_BYTES: usize = 16 * 1024 * 1024;

/// Everything needed to open one transport.
#[derive(Clone)]
pub struct ConnectParams {
    /// Canonical peer host / DNS name (also the `TrustStore` key).
    pub host: String,
    /// Optional direct dial address (e.g. Tailscale IP `100.x.y.z`). When set,
    /// tried first with automatic fallback to `host` while `TrustStore` remains
    /// keyed by `host`.
    pub dial_host: Option<String>,
    pub port: u16,
    pub user: String,
    pub flavor: ServerFlavor,
    pub trust: Arc<TrustStore>,
    /// `tailscale status` sshHostKeys for this peer (base64 key blobs).
    /// When non-empty and the flavor is tailscale-ssh, the negotiated key
    /// must match one of them (M0 cross-check) — fail closed on mismatch.
    pub tailscale_host_keys: Vec<String>,
    /// Private key files to try (unencrypted only). Empty = standard names
    /// under ~/.ssh (id_ed25519, id_ecdsa, id_rsa). RSA files are still
    /// DETECTED so auth can name them in a typed unsupported error (B7:
    /// the russh `rsa` feature is dropped per decisions.md #6), but they
    /// can no longer sign in-process.
    pub key_files: Vec<PathBuf>,
}

/// Build the production russh client configuration:
/// - `inactivity_timeout: None` (russh 0.65.2 does not reset inactivity_timer
///   on outbound keepalives; keepalive_interval + keepalive_max govern liveness)
/// - `keepalive_interval: Some(10s)`, `keepalive_max: 6` (60s stall tolerance)
/// - `window_size: 8 MiB`, `maximum_packet_size: 65535`, `nodelay: true`
pub(crate) fn build_ssh_client_config() -> client::Config {
    client::Config {
        inactivity_timeout: None,
        keepalive_interval: Some(Duration::from_secs(10)),
        keepalive_max: 6,
        window_size: SFTP_WINDOW_SIZE,
        maximum_packet_size: SFTP_MAX_PACKET_SIZE,
        nodelay: true,
        ..Default::default()
    }
}

/// Apply TCP_NODELAY, OS SO_KEEPALIVE, and Linux TCP_USER_TIMEOUT=60s via
/// `socket2` before handing the connected socket to russh.
pub(crate) fn configure_tcp_socket(stream: &TcpStream) {
    let _ = stream.set_nodelay(true);
    let sock = socket2::SockRef::from(stream);
    let _ = sock.set_nodelay(true);
    let _ = sock.set_keepalive(true);
    let ka = socket2::TcpKeepalive::new()
        .with_time(Duration::from_secs(15))
        .with_interval(Duration::from_secs(10));
    let _ = sock.set_tcp_keepalive(&ka);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::io::AsRawFd;
        let timeout_ms: libc::c_uint = 60_000;
        unsafe {
            let _ = libc::setsockopt(
                stream.as_raw_fd(),
                libc::IPPROTO_TCP,
                libc::TCP_USER_TIMEOUT,
                (&timeout_ms as *const libc::c_uint).cast::<libc::c_void>(),
                std::mem::size_of::<libc::c_uint>() as libc::socklen_t,
            );
        }
    }
}

fn is_tailscale_ipv4(ip: std::net::IpAddr) -> bool {
    matches!(
        ip,
        std::net::IpAddr::V4(v4) if v4.octets()[0] == 100 && (v4.octets()[1] & 0xc0) == 64
    )
}

async fn connect_tcp_target(
    target: &str,
    port: u16,
    budget: Duration,
) -> Result<TcpStream, BrowserError> {
    if let Ok(ip) = target.parse::<std::net::IpAddr>() {
        let addr = std::net::SocketAddr::new(ip, port);
        let stream = tokio::time::timeout(budget, TcpStream::connect(addr))
            .await
            .map_err(|_| {
                BrowserError::new(
                    ErrorKind::Unreachable,
                    format!("unreachable: {target}:{port} did not answer (TCP timeout)"),
                )
            })?
            .map_err(|e| {
                BrowserError::new(
                    ErrorKind::Unreachable,
                    format!("unreachable: {target}:{port}: {e}"),
                )
            })?;
        configure_tcp_socket(&stream);
        return Ok(stream);
    }

    let deadline = tokio::time::Instant::now() + budget;
    let mut addrs: Vec<std::net::SocketAddr> =
        tokio::time::timeout_at(deadline, tokio::net::lookup_host((target, port)))
            .await
            .map_err(|_| {
                BrowserError::new(
                    ErrorKind::Unreachable,
                    format!("unreachable: DNS lookup for {target}:{port} timed out"),
                )
            })?
            .map_err(|e| {
                BrowserError::new(
                    ErrorKind::Unreachable,
                    format!("unreachable: {target}:{port}: {e}"),
                )
            })?
            .collect();

    if addrs.is_empty() {
        return Err(BrowserError::new(
            ErrorKind::Unreachable,
            format!("unreachable: {target}:{port} resolved to no addresses"),
        ));
    }

    // Prefer Tailscale CGNAT IPv4 (100.64.0.0/10) first with automatic fallback
    // to any remaining resolved addresses.
    addrs.sort_by_key(|a| if is_tailscale_ipv4(a.ip()) { 0u8 } else { 1u8 });

    let mut last_err: Option<BrowserError> = None;
    for addr in addrs {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, TcpStream::connect(addr)).await {
            Ok(Ok(stream)) => {
                configure_tcp_socket(&stream);
                return Ok(stream);
            }
            Ok(Err(e)) => {
                last_err = Some(BrowserError::new(
                    ErrorKind::Unreachable,
                    format!("unreachable: {target}:{port} ({addr}): {e}"),
                ));
            }
            Err(_) => {
                last_err = Some(BrowserError::new(
                    ErrorKind::Unreachable,
                    format!("unreachable: {target}:{port} ({addr}) timed out"),
                ));
                break;
            }
        }
    }

    Err(last_err.unwrap_or_else(|| {
        BrowserError::new(
            ErrorKind::Unreachable,
            format!("unreachable: {target}:{port} did not answer (TCP timeout)"),
        )
    }))
}

async fn dial_tcp(
    host: &str,
    dial_host: Option<&str>,
    port: u16,
) -> Result<TcpStream, BrowserError> {
    if let Some(dh) = dial_host
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != host)
    {
        let primary_budget = CONNECT_TIMEOUT / 2;
        match connect_tcp_target(dh, port, primary_budget).await {
            Ok(stream) => return Ok(stream),
            Err(primary_err) => {
                log::debug!(
                    "browser session: dial IP {dh}:{port} failed ({primary_err}); falling back to {host}:{port}"
                );
            }
        }
    }
    connect_tcp_target(host, port, CONNECT_TIMEOUT).await
}

/// Async stream wrapper that replays the already-snooped SSH server banner
/// bytes before reading from the underlying `TcpStream`, allowing flavor
/// detection and SSH handshake on a single TCP connection (zero throwaway
/// `[preauth]` probe sockets).
pub(crate) struct PrefixedStream<S> {
    prefix: Vec<u8>,
    pos: usize,
    inner: S,
}

impl<S> PrefixedStream<S> {
    pub(crate) fn new(prefix: Vec<u8>, inner: S) -> Self {
        Self {
            prefix,
            pos: 0,
            inner,
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for PrefixedStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = &mut *self;
        if this.pos < this.prefix.len() {
            let avail = &this.prefix[this.pos..];
            let take = avail.len().min(buf.remaining());
            buf.put_slice(&avail[..take]);
            this.pos += take;
            if this.pos >= this.prefix.len() {
                this.prefix.clear();
                this.prefix.shrink_to_fit();
                this.pos = 0;
            }
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for PrefixedStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Parse an SSH identification banner from `rd`, returning `(flavor, banner,
/// raw_bytes_to_replay)` so the same TCP stream can be wrapped in a
/// [`PrefixedStream`] and handed straight to `russh::client::connect_stream`.
pub(crate) async fn snoop_ssh_banner<R: AsyncRead + Unpin>(
    rd: &mut R,
    host: &str,
    port: u16,
    timeout: Duration,
) -> Result<(ServerFlavor, String, Vec<u8>), BrowserError> {
    let read = async {
        let mut total_bytes = 0usize;
        let mut lines = 0usize;
        let mut last_line = String::new();
        let mut raw_all = Vec::new();
        let mut byte = [0u8; 1];

        loop {
            let mut line = Vec::new();
            loop {
                let n = rd.read(&mut byte).await?;
                if n == 0 {
                    break;
                }
                total_bytes += 1;
                if total_bytes > BANNER_MAX_TOTAL_BYTES {
                    return Ok::<Result<(String, Vec<u8>), String>, std::io::Error>(Err(
                        "banner exceeded total byte limit".to_string(),
                    ));
                }
                line.push(byte[0]);
                raw_all.push(byte[0]);
                if byte[0] == b'\n' {
                    break;
                }
                if line.len() > BANNER_MAX {
                    return Ok(Err("banner line exceeded 255 bytes".to_string()));
                }
            }
            if line.is_empty() {
                return Ok(Err(if last_line.is_empty() {
                    "connection closed before SSH banner".to_string()
                } else {
                    last_line
                }));
            }
            let text = String::from_utf8_lossy(&line)
                .trim_end_matches(&['\r', '\n'][..])
                .to_string();
            if text.starts_with("SSH-") {
                // russh's SshRead skips up to 20 preliminary lines; if the
                // server sent more (allowed up to BANNER_MAX_LINES here),
                // replay just the SSH- identification line itself.
                let replay = if lines > 20 { line } else { raw_all };
                return Ok(Ok((text, replay)));
            }
            last_line = text;
            lines += 1;
            if lines >= BANNER_MAX_LINES {
                return Ok(Err(
                    "too many preliminary lines before SSH banner".to_string()
                ));
            }
        }
    };

    let banner_res = tokio::time::timeout(timeout, read)
        .await
        .map_err(|_| {
            BrowserError::new(
                ErrorKind::Unreachable,
                format!("unreachable: {host}:{port} sent no SSH banner"),
            )
        })?
        .map_err(|e| {
            BrowserError::new(
                ErrorKind::Unreachable,
                format!("unreachable: banner read from {host}:{port} failed: {e}"),
            )
        })?;

    let (banner, replay) = match banner_res {
        Ok(pair) => pair,
        Err(detail) => {
            return Err(BrowserError::new(
                ErrorKind::Unsupported,
                format!("{host}:{port} is not an SSH server (banner: {detail:?})"),
            ));
        }
    };
    let flavor = ServerFlavor::from_banner(&banner).ok_or_else(|| {
        BrowserError::new(
            ErrorKind::Unsupported,
            format!("{host}:{port} is not an SSH server (banner: {banner:?})"),
        )
    })?;
    Ok((flavor, banner, replay))
}

/// Parse an SSH identification banner from `rd`, skipping RFC 4253 §4.2
/// preliminary informational lines until a valid `SSH-` line appears
/// (Finding #35), bounded by one overall deadline, line count, line length,
/// and total byte cap.
#[allow(dead_code)]
pub(crate) async fn read_ssh_banner<R: AsyncRead + Unpin>(
    rd: &mut R,
    host: &str,
    port: u16,
    timeout: Duration,
) -> Result<(ServerFlavor, String), BrowserError> {
    let (flavor, banner, _replay) = snoop_ssh_banner(rd, host, port, timeout).await?;
    Ok((flavor, banner))
}

/// Dial a single TCP socket (preferring `dial_host` / Tailscale IP with FQDN
/// fallback), configure socket options, snoop the SSH banner on that same
/// socket, and wrap it in a [`PrefixedStream`] ready for `russh::client::connect_stream`.
pub(crate) async fn dial_and_snoop_banner(
    host: &str,
    dial_host: Option<&str>,
    port: u16,
) -> Result<(ServerFlavor, String, PrefixedStream<TcpStream>), BrowserError> {
    let mut stream = dial_tcp(host, dial_host, port).await?;
    let (flavor, banner, replay) =
        snoop_ssh_banner(&mut stream, host, port, BANNER_TIMEOUT).await?;
    Ok((flavor, banner, PrefixedStream::new(replay, stream)))
}

#[allow(dead_code)]
pub async fn sniff_banner(host: &str, port: u16) -> Result<(ServerFlavor, String), BrowserError> {
    let mut stream = dial_tcp(host, None, port).await?;
    read_ssh_banner(&mut stream, host, port, BANNER_TIMEOUT).await
}

fn local_env_user() -> Option<String> {
    std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .ok()
        .filter(|u| !u.is_empty())
}

/// Async, process-bounded `ssh -G` account lookup (Finding #27): runs
/// asynchronously on `tokio::process::Command` with a strict deadline, kills
/// and reaps the child on timeout, checks exit status, and falls back to the
/// local `$USER` / `$USERNAME`.
pub(crate) async fn ssh_config_user_with_cmd(
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> Option<String> {
    let mut cmd = tokio::process::Command::new(program);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    if let Ok(mut child) = cmd.spawn() {
        let mut stdout_pipe = child.stdout.take();
        let read_out = async {
            let mut buf = Vec::new();
            if let Some(ref mut out) = stdout_pipe {
                let mut tmp = [0u8; 4096];
                loop {
                    match out.read(&mut tmp).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let take = n.min(65536usize.saturating_sub(buf.len()));
                            buf.extend_from_slice(&tmp[..take]);
                            if buf.len() >= 65536 {
                                break;
                            }
                        }
                    }
                }
            }
            let status = child.wait().await;
            (status, buf)
        };
        match tokio::time::timeout(timeout, read_out).await {
            Ok((Ok(status), stdout)) if status.success() => {
                let text = String::from_utf8_lossy(&stdout);
                for line in text.lines() {
                    if let Some(user) = line.strip_prefix("user ") {
                        if !user.is_empty() {
                            return Some(user.to_string());
                        }
                    }
                }
            }
            Ok(_) => {}
            Err(_) => {
                log::warn!(
                    "browser session: `{program}` timed out after {:?} — terminating child",
                    timeout
                );
                let _ = child.kill().await;
                let _ = child.wait().await;
            }
        }
    }
    local_env_user()
}

/// The account plain `ssh HOST` would use (~/.ssh/config, else the local
/// user). Port of ssh_config_user (bin/tailfiles:130-141): read-only,
/// non-interactive, bounded asynchronously (Finding #27).
pub async fn ssh_config_user(host: &str) -> Option<String> {
    ssh_config_user_with_cmd("ssh", &["-G", host], SSH_CONFIG_TIMEOUT).await
}

fn default_key_files() -> Vec<PathBuf> {
    let home = match dirs::home_dir() {
        Some(h) => h,
        None => return Vec::new(),
    };
    ["id_ed25519", "id_ecdsa", "id_rsa"]
        .iter()
        .map(|n| home.join(".ssh").join(n))
        .filter(|p| p.exists())
        .collect()
}

/// russh client callbacks: host-key pinning (per flavor) + banner-based
/// auth refusals. Typed failures are recorded in `failure` and surfaced
/// even though russh reports the abort as a generic connection error.
struct ClientHandler {
    host: String,
    flavor: ServerFlavor,
    trust: Arc<TrustStore>,
    tailscale_host_keys: Vec<String>,
    failure: Arc<Mutex<Option<String>>>,
}

impl ClientHandler {
    fn record(&self, message: String) {
        if let Ok(mut slot) = self.failure.lock() {
            if slot.is_none() {
                *slot = Some(message);
            }
        }
    }
}

impl client::Handler for ClientHandler {
    type Error = BrowserError;

    async fn check_server_key(
        &mut self,
        key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        // Certificate host keys are refused (spike behavior; no fleet host
        // presented one in M0).
        if key.certificate().is_some() {
            self.record("hostkey: certificate host keys are not supported".into());
            return Ok(false);
        }
        let pk = key.public_key();
        let openssh = pk.to_openssh().map_err(|e| {
            self.record(format!("hostkey: cannot encode offered key: {e}"));
            BrowserError::new(ErrorKind::Hostkey, format!("hostkey: {e}"))
        })?;
        let openssh = openssh.trim();
        // Holistic Finding #1 (P0): verify cross-flavor endpoint binding BEFORE
        // consulting the banner-selected flavor alone. If this host is already
        // pinned under another flavor (or has conflicting multi-flavor pins),
        // refuse before authentication — an unauthenticated banner must never
        // escape into another flavor's empty accept-new store.
        let bound = match self.trust.bound_flavor(&self.host) {
            Ok(b) => b,
            Err(e) => {
                self.record(format!("hostkey: {}", e.message));
                return Ok(false);
            }
        };
        if let Some((pinned_flavor, _)) = &bound {
            if *pinned_flavor != self.flavor {
                self.record(format!(
                    "hostkey: changed server flavor refused — {} is pinned as {} but presented {}. \
                     If this change is legitimate, remove the existing pin in Known Hosts and reconnect.",
                    self.host,
                    pinned_flavor.as_str(),
                    self.flavor.as_str()
                ));
                return Ok(false);
            }
        }
        // M0 cross-check: for Tailscale SSH (whether bound or newly offering
        // Tailscale SSH), the negotiated key must appear in `tailscale status`
        // sshHostKeys.
        let expect_tailscale = self.flavor == ServerFlavor::TailscaleSsh
            || matches!(bound, Some((ServerFlavor::TailscaleSsh, _)));
        if expect_tailscale && !self.tailscale_host_keys.is_empty() {
            // Real sshHostKeys entries are FULL LINES: "<algorithm> <base64>"
            // (M0 evidence/fleet.json; the spike's probe.py splits on
            // whitespace for the same reason). Compare (algorithm, blob)
            // PAIRS — a bare blob can never equal a full line, and a blob
            // published under a different algorithm must not pass either.
            let mut offered = openssh.split_whitespace();
            let alg = offered.next().unwrap_or("");
            let blob = offered.next().unwrap_or("");
            let matched = !alg.is_empty()
                && !blob.is_empty()
                && self.tailscale_host_keys.iter().any(|entry| {
                    let mut parts = entry.split_whitespace();
                    parts.next() == Some(alg) && parts.next() == Some(blob)
                });
            if !matched {
                self.record(
                    "hostkey: offered key does not match any tailscale status sshHostKeys entry"
                        .into(),
                );
                return Ok(false);
            }
        }
        match self
            .trust
            .check_and_record(self.flavor, &self.host, openssh)
        {
            Ok(is_new) => {
                log::info!(
                    "browser trust: {} {} policy={}",
                    self.flavor.as_str(),
                    self.host,
                    if is_new { "accept-new" } else { "pinned-match" }
                );
                Ok(true)
            }
            Err(e) => {
                self.record(format!("hostkey: {}", e.message));
                Ok(false)
            }
        }
    }

    async fn auth_banner(
        &mut self,
        banner: &str,
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        log::debug!("browser auth-banner ({}): {:?}", self.host, banner);
        // Port of the spike: recognize Tailscale check-mode / policy banners
        // and refuse them typed instead of hanging or opening a browser.
        let refusal = if banner.contains("https://login.tailscale.com/")
            || banner.contains("check mode")
        {
            Some(format!("auth: interactive Tailscale check required — open {banner:?} in a browser once, then retry"))
        } else if banner.contains("tailnet policy does not permit") {
            Some(format!("auth: {banner}"))
        } else {
            None
        };
        if let Some(message) = refusal {
            self.record(message);
            return Err(BrowserError::new(
                ErrorKind::Auth,
                "auth: refused by server banner",
            ));
        }
        Ok(())
    }
}

// Glue note: russh implements `Signer` for `AgentClient` directly (with
// `AgentAuthError`), so agent identities are passed to
// `authenticate_publickey_with` without a custom adapter.

/// Boxed agent client — russh's `dynamic()` erases the platform-specific
/// stream type so the auth flow below is shared across platforms.
type DynAgent = AgentClient<Box<dyn AgentStream + Send + Unpin>>;

/// Connect to the local ssh-agent. `None` when no agent is reachable —
/// auth then falls through to the typed no-credential error; an absent
/// agent is never reported as an agent success.
///
/// Unix: the `SSH_AUTH_SOCK` socket (russh `connect_env`).
#[cfg(unix)]
async fn agent_connect() -> Option<DynAgent> {
    match AgentClient::connect_env().await {
        Ok(a) => Some(a.dynamic()),
        Err(_) => None, // no SSH_AUTH_SOCK / no agent
    }
}

/// Windows: the Windows-OpenSSH ssh-agent service listens on this named
/// pipe (russh exposes `connect_named_pipe` for exactly this). The service
/// is manual-start; when it is not running the pipe is absent and agent
/// auth is honestly skipped — key-file and tailnet-identity auth are
/// unaffected.
#[cfg(windows)]
async fn agent_connect() -> Option<DynAgent> {
    // russh retries ERROR_PIPE_BUSY every 50 ms with no limit of its own;
    // bound named-pipe connect to 2 s so a busy/stalled service never burns
    // the entire 25 s AUTH_TIMEOUT budget.
    match tokio::time::timeout(
        Duration::from_secs(2),
        AgentClient::connect_named_pipe(r"\\.\pipe\openssh-ssh-agent"),
    )
    .await
    {
        Ok(Ok(a)) => Some(a.dynamic()),
        _ => None, // ssh-agent service not running / pipe busy
    }
}

/// Any other platform: no ssh-agent transport is known — skip agent auth
/// rather than pretending it succeeded.
#[cfg(not(any(unix, windows)))]
async fn agent_connect() -> Option<DynAgent> {
    None
}

enum AgentAuthOutcome {
    Authenticated(String),
    NotAuthenticated { tried_any: bool },
}

/// Try every ssh-agent identity (certificates skipped in M1). Reports whether
/// any identity was actually attempted so auth fallback doesn't misclassify a
/// rejected agent identity as an RSA-file-only failure (Bug #33), and bails
/// early when the server already recorded a banner/hostkey refusal (Bug #9).
async fn agent_auth(
    ssh: &mut client::Handle<ClientHandler>,
    user: &str,
    failure: &Arc<Mutex<Option<String>>>,
) -> Result<AgentAuthOutcome, russh::Error> {
    if recorded_failure(failure).is_some() {
        return Ok(AgentAuthOutcome::NotAuthenticated { tried_any: false });
    }
    let mut agent = match agent_connect().await {
        Some(a) => a,
        None => return Ok(AgentAuthOutcome::NotAuthenticated { tried_any: false }),
    };
    // OpenSSH agents want session-bind before exposing destination-
    // constrained identities; best effort (plain agents work without it).
    if let Some(binding) = ssh.agent_session_binding() {
        let _ = agent.bind_session(binding, false).await;
    }
    let identities = match agent.request_identities().await {
        Ok(ids) => ids,
        Err(_) => return Ok(AgentAuthOutcome::NotAuthenticated { tried_any: false }),
    };
    if identities.is_empty() {
        return Ok(AgentAuthOutcome::NotAuthenticated { tried_any: false });
    }
    let mut tried_any = false;
    for id in &identities {
        if recorded_failure(failure).is_some() {
            return Ok(AgentAuthOutcome::NotAuthenticated { tried_any });
        }
        let pubkey = match id {
            AgentIdentity::PublicKey { key, .. } => key.clone(),
            // Certificate client-auth: not in M1 (nothing in the fleet
            // presented one; keeps the trust story simple).
            AgentIdentity::Certificate { .. } => continue,
        };
        tried_any = true;
        let hash = ssh.best_supported_rsa_hash().await.ok().flatten().flatten();
        match ssh
            .authenticate_publickey_with(user, pubkey, hash, &mut agent)
            .await
        {
            Ok(r) if r.success() => {
                return Ok(AgentAuthOutcome::Authenticated(
                    "publickey-agent".to_string(),
                ))
            }
            Ok(_) => {
                if recorded_failure(failure).is_some() {
                    return Ok(AgentAuthOutcome::NotAuthenticated { tried_any });
                }
            }
            Err(e) => {
                // Per-identity failures fall through unless the server already
                // recorded a banner refusal (Bug #9) OR the underlying SSH
                // transport dropped (must classify as Unreachable, never Auth).
                log::debug!("browser auth: agent identity rejected: {e}");
                if recorded_failure(failure).is_some() {
                    return Ok(AgentAuthOutcome::NotAuthenticated { tried_any });
                }
                if matches!(e, russh::AgentAuthError::Send(_)) || ssh.is_closed() {
                    return Err(russh::Error::Disconnect);
                }
            }
        }
    }
    Ok(AgentAuthOutcome::NotAuthenticated { tried_any })
}

/// The live russh transport: one SSH connection, one SFTP session, plus the
/// raw VERSION extension map captured from the wire (M0: the high-level
/// session exposes only selected features; the raw map retains unknown
/// extension names too).
impl std::fmt::Debug for RusshTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RusshTransport")
            .field("user", &self.user)
            .field("flavor", &self.flavor)
            .finish_non_exhaustive()
    }
}

/// Negotiated SFTP packet/chunk limits (honoring `limits@openssh.com` when
/// advertised, else conservative defaults).
#[derive(Debug, Clone, Copy)]
struct SftpLimits {
    read_chunk: usize,
    write_chunk: usize,
}

impl Default for SftpLimits {
    fn default() -> Self {
        Self {
            read_chunk: SFTP_READ_CHUNK,
            write_chunk: SFTP_WRITE_CHUNK,
        }
    }
}

impl SftpLimits {
    fn from_extension(ext: &russh_sftp::extensions::LimitsExtension) -> Self {
        let max_payload = if ext.max_packet_len > 256 {
            usize::try_from(ext.max_packet_len - 256).unwrap_or(usize::MAX)
        } else {
            usize::MAX
        };
        let read_chunk = if ext.max_read_len > 0 {
            usize::try_from(ext.max_read_len)
                .unwrap_or(SFTP_READ_CHUNK)
                .min(max_payload)
                .clamp(4096, SFTP_READ_CHUNK)
        } else {
            SFTP_READ_CHUNK.min(max_payload).max(4096)
        };
        let write_chunk = if ext.max_write_len > 0 {
            usize::try_from(ext.max_write_len)
                .unwrap_or(SFTP_WRITE_CHUNK)
                .min(max_payload)
                .clamp(4096, 64 * 1024)
        } else {
            SFTP_WRITE_CHUNK.min(max_payload).max(4096)
        };
        Self {
            read_chunk,
            write_chunk,
        }
    }
}

pub struct RusshTransport {
    ssh: client::Handle<ClientHandler>,
    /// Single initialized raw SFTP session (Audit Bug #15): serves ALL SFTP
    /// operations on ONE SSH session channel so `MaxSessions=1` servers work.
    raw: Arc<RawSftpSession>,
    extensions: BTreeMap<String, String>,
    sftp_limits: SftpLimits,
    flavor: ServerFlavor,
    user: String,
    /// Saved connect parameters for opening a dedicated exec-only SSH
    /// connection when a `MaxSessions=1` server refuses a second session
    /// channel alongside SFTP (Bug #10).
    connect_params: ConnectParams,
    /// Set once a server refuses a second session channel on `self.ssh` so
    /// subsequent `open_exec` calls go straight to a dedicated exec connection.
    single_session: AtomicBool,
    /// Diagnostics surface: which auth method succeeded (probe detail, M2).
    #[allow(dead_code)]
    auth_method: String,
    /// M2b: probed exec-agent capability, set once by the commands layer
    /// after connect (`set_agent_cap`); read by the copy engine's tier
    /// selection. `None` = not probed = the SFTP-only default.
    agent_cap: Mutex<Option<crate::browser::agent::AgentCap>>,
    win_agent: Mutex<Option<crate::browser::win_agent::WinAgent>>,
}

impl RusshTransport {
    pub fn set_win_agent(&self, agent: Option<crate::browser::win_agent::WinAgent>) {
        *self.win_agent.lock().unwrap_or_else(|p| p.into_inner()) = agent;
    }
    pub fn flavor(&self) -> ServerFlavor {
        self.flavor
    }
    pub fn user(&self) -> &str {
        &self.user
    }
    #[allow(dead_code)]
    pub fn auth_method(&self) -> &str {
        &self.auth_method
    }
    /// M2b: record the probed exec-agent capability for this transport.
    pub fn set_agent_cap(&self, cap: crate::browser::agent::AgentCap) {
        if let Ok(mut slot) = self.agent_cap.lock() {
            *slot = Some(cap);
        }
    }
    /// Fast non-blocking check for whether the underlying SSH handle is already closed.
    #[allow(dead_code)]
    pub fn is_closed(&self) -> bool {
        self.ssh.is_closed()
    }
    /// Active liveness probe for `SessionPool`: verifies both the SSH session
    /// (via `send_ping`) and the SFTP subsystem (via `realpath(".")`) respond
    /// within `timeout`.
    #[allow(dead_code)]
    pub async fn check_alive(&self, timeout: Duration) -> bool {
        if self.ssh.is_closed() {
            return false;
        }
        let probe = async {
            self.ssh.send_ping().await.map_err(|_| ())?;
            if self.ssh.is_closed() {
                return Err(());
            }
            match self.raw.realpath(".").await {
                Ok(_) => Ok(()),
                Err(SftpClientError::Status(s))
                    if !matches!(
                        s.status_code,
                        StatusCode::NoConnection | StatusCode::ConnectionLost
                    ) =>
                {
                    Ok(())
                }
                Err(_) => Err(()),
            }
        };
        matches!(tokio::time::timeout(timeout, probe).await, Ok(Ok(())))
    }
    /// Best-effort bounded disconnect (for shared `Arc<RusshTransport>` teardown).
    #[allow(dead_code)]
    pub async fn disconnect(&self) {
        let _ = self.raw.close_session();
        let _ = tokio::time::timeout(
            DISCONNECT_TIMEOUT,
            self.ssh
                .disconnect(Disconnect::ByApplication, "browser session done", "en"),
        )
        .await;
    }
}

/// True when a `russh::Error` represents a dropped/timed-out transport rather
/// than an authentication, policy, or protocol capability refusal.
pub(crate) fn is_russh_transport_drop(e: &russh::Error) -> bool {
    matches!(
        e,
        russh::Error::Disconnect
            | russh::Error::HUP
            | russh::Error::ConnectionTimeout
            | russh::Error::KeepaliveTimeout
            | russh::Error::InactivityTimeout
            | russh::Error::SendError
            | russh::Error::RecvError
            | russh::Error::Elapsed(_)
            | russh::Error::IO(_)
    )
}

/// Classify a `russh::Error` returned while opening or invoking an exec channel:
/// explicit server refusals (`ChannelOpenFailure`, `RequestDenied`) map to
/// `Unsupported`, whereas transport drops map to `Unreachable` (never
/// `Unsupported` or `Other`).
pub(crate) fn classify_exec_open_err(stage: &str, e: russh::Error) -> BrowserError {
    match e {
        russh::Error::ChannelOpenFailure(_) | russh::Error::RequestDenied => {
            BrowserError::unsupported(format!("denied: {stage}: {e}"))
        }
        other => BrowserError::new(
            ErrorKind::Unreachable,
            format!("unreachable: {stage}: {other}"),
        ),
    }
}

async fn disconnect_bounded(ssh: &client::Handle<ClientHandler>, reason: &str) {
    let _ = tokio::time::timeout(
        DISCONNECT_TIMEOUT,
        ssh.disconnect(Disconnect::ByApplication, reason, "en"),
    )
    .await;
}

fn recorded_failure(failure: &Arc<Mutex<Option<String>>>) -> Option<BrowserError> {
    let slot = failure.lock().ok()?;
    let message = slot.as_ref()?;
    if message.starts_with("auth") || message.starts_with("hostkey") {
        let kind = classify_message(message);
        return Some(BrowserError {
            message: message.clone(),
            kind,
            names: None,
            sftp_status: None,
            agent_rc: None,
            destination_changed: None,
        });
    }
    None
}

fn typed_or_recorded<E: std::fmt::Display>(
    failure: &Arc<Mutex<Option<String>>>,
    e: E,
    context: &str,
) -> BrowserError {
    if let Ok(slot) = failure.lock() {
        if let Some(message) = slot.as_ref() {
            let kind = classify_message(message);
            return BrowserError {
                message: message.clone(),
                kind,
                names: None,
                sftp_status: None,
                agent_rc: None,
                destination_changed: None,
            };
        }
    }
    let message = format!("{context}: {e}");
    let kind = classify_message(&message);
    BrowserError {
        message,
        kind,
        names: None,
        sftp_status: None,
        agent_rc: None,
        destination_changed: None,
    }
}

/// Open an authenticated SSH handle over an already-connected stream
/// (either a fresh `TcpStream` or a `PrefixedStream<TcpStream>` carrying a
/// snooped SSH banner).
async fn connect_ssh_on_stream<S>(
    params: &ConnectParams,
    stream: S,
) -> Result<
    (
        client::Handle<ClientHandler>,
        String,
        Arc<Mutex<Option<String>>>,
    ),
    BrowserError,
>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let host = &params.host;
    let port = params.port;
    let user = &params.user;
    let flavor = params.flavor;
    let failure: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let cfg = Arc::new(build_ssh_client_config());
    let handler = ClientHandler {
        host: host.clone(),
        flavor,
        trust: Arc::clone(&params.trust),
        tailscale_host_keys: params.tailscale_host_keys.clone(),
        failure: failure.clone(),
    };
    let mut ssh = tokio::time::timeout(
        CONNECT_TIMEOUT,
        client::connect_stream(cfg, stream, handler),
    )
    .await
    .map_err(|_| {
        BrowserError::new(
            ErrorKind::Unreachable,
            format!("unreachable: SSH connect to {host}:{port} timed out"),
        )
    })?
    .map_err(|e| typed_or_recorded(&failure, e, "unreachable: SSH connect"))?;

    let key_files = if params.key_files.is_empty() {
        default_key_files()
    } else {
        params.key_files.clone()
    };

    // Auth phase, bounded overall. Each method is non-interactive; failures
    // fall through to the next method, and any recorded banner refusal wins
    // immediately and overrides fallback/timeout errors (Bug #9). Transport
    // drops classify as Unreachable (never Auth).
    let auth_res = tokio::time::timeout(AUTH_TIMEOUT, async {
        // 1. Tailscale SSH: tailnet identity via `none` (M0-proven).
        if flavor == ServerFlavor::TailscaleSsh {
            match ssh.authenticate_none(user.clone()).await {
                Ok(result) if result.success() => {
                    return Ok::<String, BrowserError>("tailnet-identity/none".to_string());
                }
                Ok(_) => {
                    if let Some(err) = recorded_failure(&failure) {
                        return Err(err);
                    }
                }
                Err(e) => {
                    if let Some(err) = recorded_failure(&failure) {
                        return Err(err);
                    }
                    if is_russh_transport_drop(&e) {
                        return Err(BrowserError::new(
                            ErrorKind::Unreachable,
                            format!("unreachable: connection dropped during auth: {e}"),
                        ));
                    }
                }
            }
        }
        // 2. Unencrypted key files. An encrypted file fails to load locally
        //    (no passphrase prompt exists by design) — skip to the agent.
        //    B7 (decisions.md #6): the russh `rsa` feature is dropped
        //    (RUSTSEC-2023-0071, Marvin timing side channel, no fixed
        //    upgrade), so RSA key FILES can no longer sign in-process.
        //    Detect them and produce a clear typed error below ONLY when no
        //    supported key file or ssh-agent identity was tried (Bug #33).
        let mut loaded_any = false;
        let mut rsa_skipped: Vec<String> = Vec::new();
        for path in &key_files {
            if let Some(err) = recorded_failure(&failure) {
                return Err(err);
            }
            let private = match keys::load_secret_key(path, None) {
                Ok(k) => k,
                Err(_) => continue, // encrypted or unreadable — agent's turn
            };
            if matches!(private.algorithm(), keys::Algorithm::Rsa { .. }) {
                rsa_skipped.push(
                    path.file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .to_string(),
                );
                continue;
            }
            loaded_any = true;
            let hash = ssh.best_supported_rsa_hash().await.ok().flatten().flatten();
            let pk = PrivateKeyWithHashAlg::new(Arc::new(private), hash);
            match ssh.authenticate_publickey(user.clone(), pk).await {
                Ok(r) if r.success() => {
                    return Ok::<String, BrowserError>(format!(
                        "publickey-file:{}",
                        path.file_name().unwrap_or_default().to_string_lossy()
                    ))
                }
                Ok(_) => {
                    if let Some(err) = recorded_failure(&failure) {
                        return Err(err);
                    }
                }
                Err(e) => {
                    if let Some(err) = recorded_failure(&failure) {
                        return Err(err);
                    }
                    if is_russh_transport_drop(&e) {
                        return Err(BrowserError::new(
                            ErrorKind::Unreachable,
                            format!("unreachable: connection dropped during publickey auth: {e}"),
                        ));
                    }
                    return Err(typed_or_recorded(
                        &failure,
                        e,
                        "auth: publickey attempt failed",
                    ));
                }
            }
        }
        // 3. ssh-agent identities (M0: not exercised — the agent was empty —
        //    but the key-file path proves the flow; agent signing is best
        //    effort and never blocks the key-file result).
        let agent_tried_any = match agent_auth(&mut ssh, user, &failure).await {
            Ok(AgentAuthOutcome::Authenticated(method)) => return Ok(method),
            Ok(AgentAuthOutcome::NotAuthenticated { tried_any }) => {
                if let Some(err) = recorded_failure(&failure) {
                    return Err(err);
                }
                tried_any
            }
            Err(e) => {
                if let Some(err) = recorded_failure(&failure) {
                    return Err(err);
                }
                if is_russh_transport_drop(&e) {
                    return Err(BrowserError::new(
                        ErrorKind::Unreachable,
                        format!("unreachable: connection dropped during agent auth: {e}"),
                    ));
                }
                return Err(typed_or_recorded(&failure, e, "auth: agent attempt failed"));
            }
        };
        // B7 + Bug #33: only surface the RSA-unsupported error when RSA key
        // files were the ONLY credentials found. If a supported Ed25519/ECDSA
        // file or ssh-agent identity was tried and rejected, classify as
        // `ErrorKind::Auth` so the UI still offers "Change user".
        Err(classify_exhausted_auth(
            user,
            host,
            loaded_any,
            agent_tried_any,
            &rsa_skipped,
        ))
    })
    .await;

    // Bug #9: A banner refusal recorded during auth ALWAYS wins — inspect
    // `failure` before returning any timeout or fallback auth error.
    if let Some(err) = recorded_failure(&failure) {
        disconnect_bounded(&ssh, "auth refused by banner").await;
        return Err(err);
    }

    let auth_method = match auth_res {
        Ok(Ok(method)) => method,
        Ok(Err(err)) => {
            disconnect_bounded(&ssh, "auth failed").await;
            return Err(err);
        }
        Err(_) => {
            disconnect_bounded(&ssh, "auth timed out").await;
            return Err(BrowserError::new(
                ErrorKind::Auth,
                "auth: timed out (possible Tailscale check-mode; see banner in debug log)",
            ));
        }
    };

    Ok((ssh, auth_method, failure))
}

/// Open an authenticated SSH handle (no SFTP subsystem yet). Used both by
/// `connect_with_setup_timeout` and by the `MaxSessions=1` exec fallback.
async fn connect_ssh_only(
    params: &ConnectParams,
) -> Result<
    (
        client::Handle<ClientHandler>,
        String,
        Arc<Mutex<Option<String>>>,
    ),
    BrowserError,
> {
    let stream = dial_tcp(&params.host, params.dial_host.as_deref(), params.port).await?;
    connect_ssh_on_stream(params, stream).await
}

/// Open an authenticated SFTP transport when the server flavor is already known.
/// Never prompts: tailscale-ssh tries `none` (tailnet identity) first, then
/// unencrypted key files, then ssh-agent identities.
#[allow(dead_code)]
pub async fn connect(params: ConnectParams) -> Result<RusshTransport, BrowserError> {
    connect_with_setup_timeout(params, SFTP_SETUP_TIMEOUT).await
}

/// Dial TCP once, snoop the server SSH banner on that same socket (eliminating
/// the throwaway `[preauth]` probe socket), classify `ServerFlavor`, and finish
/// the SSH + SFTP handshake on the exact same TCP connection.
pub async fn connect_with_banner_snoop(
    mut params: ConnectParams,
) -> Result<RusshTransport, BrowserError> {
    let (flavor, _banner, prefixed) =
        dial_and_snoop_banner(&params.host, params.dial_host.as_deref(), params.port).await?;
    params.flavor = flavor;
    connect_on_stream_with_setup_timeout(params, prefixed, SFTP_SETUP_TIMEOUT).await
}

#[allow(dead_code)]
async fn connect_with_setup_timeout(
    params: ConnectParams,
    setup_timeout: Duration,
) -> Result<RusshTransport, BrowserError> {
    let stream = dial_tcp(&params.host, params.dial_host.as_deref(), params.port).await?;
    connect_on_stream_with_setup_timeout(params, stream, setup_timeout).await
}

async fn connect_on_stream_with_setup_timeout<S>(
    params: ConnectParams,
    stream: S,
    setup_timeout: Duration,
) -> Result<RusshTransport, BrowserError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (ssh, auth_method, failure) = connect_ssh_on_stream(&params, stream).await?;
    let host = params.host.clone();
    let port = params.port;
    let user = params.user.clone();
    let flavor = params.flavor;

    // Findings #26, #34 & Audit Bug #15: open ONE SFTP session channel, perform
    // VERSION handshake to capture server extensions, query `limits@openssh.com`
    // if advertised, and reuse that single `RawSftpSession` for ALL operations
    // so `MaxSessions=1` servers work.
    let setup = tokio::time::timeout(setup_timeout, async {
        let mut channel = ssh.channel_open_session().await.map_err(|e| {
            if let Some(err) = recorded_failure(&failure) {
                return err;
            }
            if is_russh_transport_drop(&e) {
                return BrowserError::new(
                    ErrorKind::Unreachable,
                    format!("unreachable: channel open failed: {e}"),
                );
            }
            typed_or_recorded(&failure, e, "denied: channel open")
        })?;
        channel
            .request_subsystem(true, "sftp")
            .await
            .map_err(classify_subsystem_err)?;
        await_channel_confirmation(&mut channel, subsystem_refused(), "SFTP subsystem").await?;
        let mut raw = RawSftpSession::new(channel.into_stream());
        raw.set_timeout(RAW_TIMEOUT_SECS);
        let version = raw
            .init()
            .await
            .map_err(|e| classify_sftp_init_err("sftp version init", e))?;
        let mut extensions = BTreeMap::new();
        for (k, v) in version.extensions {
            extensions.insert(k, v);
        }
        let mut sftp_limits = SftpLimits::default();
        if extensions.contains_key("limits@openssh.com") {
            match raw.limits().await {
                Ok(ext) => {
                    sftp_limits = SftpLimits::from_extension(&ext);
                    raw.set_limits(ext.into());
                }
                Err(e) => {
                    log::debug!(
                        "browser session: limits@openssh.com query ignored ({e}); using defaults"
                    );
                }
            }
        }
        raw.set_timeout(OP_TIMEOUT_SECS);
        let raw = Arc::new(raw);
        Ok::<(Arc<RawSftpSession>, BTreeMap<String, String>, SftpLimits), BrowserError>((
            raw,
            extensions,
            sftp_limits,
        ))
    })
    .await;

    let (raw, extensions, sftp_limits) = match setup {
        Ok(Ok(parts)) => parts,
        Ok(Err(err)) => {
            disconnect_bounded(&ssh, "sftp setup failed").await;
            return Err(err);
        }
        Err(_) => {
            disconnect_bounded(&ssh, "sftp setup timed out").await;
            return Err(BrowserError::new(
                ErrorKind::Unreachable,
                format!("unreachable: SFTP setup on {host}:{port} timed out"),
            ));
        }
    };

    log::info!(
        "browser session: {user}@{host} flavor={} auth={auth_method} extensions={:?} chunks=({}/{})",
        flavor.as_str(),
        extensions.keys().collect::<Vec<_>>(),
        sftp_limits.read_chunk,
        sftp_limits.write_chunk,
    );

    Ok(RusshTransport {
        ssh,
        raw,
        extensions,
        sftp_limits,
        flavor,
        user,
        connect_params: params,
        single_session: AtomicBool::new(false),
        auth_method,
        agent_cap: Mutex::new(None),
        win_agent: Mutex::new(None),
    })
}

/// Finding #34: reserve `subsystem_refused` (`Denied`) for an explicit
/// subsystem rejection; transport disconnects/I/O failures classify as
/// `Unreachable`.
fn classify_subsystem_err(e: russh::Error) -> BrowserError {
    match e {
        russh::Error::RequestDenied => subsystem_refused(),
        _ => BrowserError::new(
            ErrorKind::Unreachable,
            format!("unreachable: SFTP subsystem request interrupted: {e}"),
        ),
    }
}

/// Finding #34: preserve real error + stage context during SFTP VERSION/init;
/// timeouts and disconnects map to `Unreachable`, never `subsystem_refused`.
pub(crate) fn classify_sftp_init_err(stage: &str, e: SftpClientError) -> BrowserError {
    match e {
        SftpClientError::Timeout => BrowserError::new(
            ErrorKind::Unreachable,
            format!("unreachable: {stage} timed out"),
        ),
        SftpClientError::IO(ref io_err) => BrowserError::new(
            ErrorKind::Unreachable,
            format!("unreachable: {stage} failed ({io_err})"),
        ),
        other => {
            let msg = other.to_string();
            let kind = match classify_message(&msg) {
                ErrorKind::Denied => ErrorKind::Denied,
                ErrorKind::Unreachable => ErrorKind::Unreachable,
                _ => ErrorKind::Unreachable,
            };
            BrowserError::new(kind, format!("{stage}: {msg}"))
        }
    }
}

fn subsystem_refused() -> BrowserError {
    BrowserError::new(
        ErrorKind::Denied,
        "denied: the server refused the SFTP subsystem — a shell-only SSH grant does not \
         include SFTP; check the tailnet policy grant (\"sftp\": {}) or sshd_config",
    )
}

/// russh request methods only enqueue a request. Its actual reply arrives on
/// the channel and must be included in the caller's setup deadline.
async fn await_channel_confirmation(
    channel: &mut russh::Channel<client::Msg>,
    refused: BrowserError,
    context: &str,
) -> Result<(), BrowserError> {
    while let Some(msg) = channel.wait().await {
        match msg {
            ChannelMsg::Success => return Ok(()),
            ChannelMsg::Failure => return Err(refused),
            ChannelMsg::Eof | ChannelMsg::Close => break,
            _ => {}
        }
    }
    Err(BrowserError::new(
        ErrorKind::Unreachable,
        format!("unreachable: channel closed before {context} confirmation"),
    ))
}

/// Map a russh-sftp client error into the typed taxonomy.
fn sftp_err(op: &str, e: SftpClientError) -> BrowserError {
    match &e {
        SftpClientError::Status(status) => {
            // error_message is a plain String in russh-sftp 3.0.1; fall back
            // to the status-code text when the server sent an empty one.
            let msg = if status.error_message.is_empty() {
                status.status_code.to_string()
            } else {
                status.error_message.clone()
            };
            let kind = match status.status_code {
                StatusCode::NoSuchFile => ErrorKind::Notfound,
                StatusCode::PermissionDenied => ErrorKind::Denied,
                StatusCode::OpUnsupported => ErrorKind::Unsupported,
                StatusCode::Failure => {
                    let lower = msg.to_lowercase();
                    if lower.contains("exist") {
                        ErrorKind::Exists
                    } else if lower.contains("no space")
                        || lower.contains("disk full")
                        || lower.contains("enospc")
                    {
                        ErrorKind::DiskFull
                    } else {
                        ErrorKind::Other
                    }
                }
                StatusCode::NoConnection | StatusCode::ConnectionLost => ErrorKind::Unreachable,
                _ => classify_message(&msg),
            };
            BrowserError::new(kind, format!("{op}: {msg}"))
                .with_sftp_status(status.status_code as u32)
        }
        SftpClientError::Timeout => BrowserError::new(
            ErrorKind::Unreachable,
            format!("{op}: timed out waiting for the server"),
        ),
        other => {
            let msg = other.to_string();
            BrowserError::new(classify_message(&msg), format!("{op}: {msg}"))
        }
    }
}

impl From<russh::Error> for BrowserError {
    fn from(e: russh::Error) -> Self {
        if is_russh_transport_drop(&e) {
            return BrowserError::new(ErrorKind::Unreachable, e.to_string());
        }
        let msg = e.to_string();
        BrowserError::new(classify_message(&msg), msg)
    }
}

fn node_from(name: String, attrs: &FileAttributes) -> RemoteNode {
    let ft = attrs.file_type();
    RemoteNode {
        name,
        is_dir: ft == FileType::Dir,
        is_symlink: ft == FileType::Symlink,
        is_regular: ft == FileType::File,
        // Servers that omit permissions leave the type unknown; callers
        // treat unknown nodes cautiously (never recurse-delete them).
        is_unknown: ft == FileType::Other || attrs.permissions.is_none(),
        size: attrs.size.unwrap_or(0),
        mtime: attrs.mtime.unwrap_or(0) as i64,
        perm: attrs.permissions.unwrap_or(0),
    }
}

fn missing_if_not_found(op: &str, e: SftpClientError) -> Result<Option<RemoteNode>, BrowserError> {
    match &e {
        SftpClientError::Status(s) if s.status_code == StatusCode::NoSuchFile => Ok(None),
        _ => Err(sftp_err(op, e)),
    }
}

const SFTP_READ_CHUNK: usize = 64 * 1024;
const INITIAL_IN_FLIGHT_READS: usize = 2;
const MAX_IN_FLIGHT_READS: usize = 16;

struct InFlightRead {
    len: usize,
    task: tokio::task::JoinHandle<Result<Option<Vec<u8>>, BrowserError>>,
}

/// Adaptive sliding-window pipelined SFTP reader backed directly by
/// `RawSftpSession`. Starts with a small read-ahead window (avoiding wasted
/// packets on tiny files), ramps up to `MAX_IN_FLIGHT_READS` (16) concurrent
/// in-flight `SSH_FXP_READ` requests for full WAN/DERP saturation, preserves
/// strict offset ordering, adapts chunk size on short-read servers, and
/// cancels all speculative in-flight reads on EOF, error, close, or drop.
struct RusshReader {
    raw: Arc<RawSftpSession>,
    handle: Option<String>,
    logical_offset: u64,
    next_req_offset: u64,
    chunk_size: usize,
    window: usize,
    eof: bool,
    ready: Vec<u8>,
    ready_pos: usize,
    in_flight: VecDeque<InFlightRead>,
}

impl RusshReader {
    fn new_at(raw: Arc<RawSftpSession>, handle: String, offset: u64, chunk_size: usize) -> Self {
        let chunk_size = chunk_size.max(4096);
        Self {
            raw,
            handle: Some(handle),
            logical_offset: offset,
            next_req_offset: offset,
            chunk_size,
            window: INITIAL_IN_FLIGHT_READS,
            eof: false,
            ready: Vec::new(),
            ready_pos: 0,
            in_flight: VecDeque::with_capacity(MAX_IN_FLIGHT_READS),
        }
    }

    fn abort_in_flight(&mut self) {
        while let Some(req) = self.in_flight.pop_front() {
            req.task.abort();
        }
    }

    fn refill_pipeline(&mut self, handle: &str) {
        while !self.eof && self.in_flight.len() < self.window {
            let raw = Arc::clone(&self.raw);
            let h = handle.to_string();
            let off = self.next_req_offset;
            let len = self.chunk_size;
            self.next_req_offset = self.next_req_offset.saturating_add(len as u64);
            let task = tokio::spawn(async move {
                match raw.read(h, off, len as u32).await {
                    Ok(data) => Ok(Some(data.data)),
                    Err(SftpClientError::Status(s)) if s.status_code == StatusCode::Eof => Ok(None),
                    Err(e) => Err(sftp_err("read", e)),
                }
            });
            self.in_flight.push_back(InFlightRead { len, task });
        }
    }
}

impl Drop for RusshReader {
    fn drop(&mut self) {
        self.abort_in_flight();
        if let Some(h) = self.handle.take() {
            let raw = Arc::clone(&self.raw);
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                rt.spawn(async move {
                    let _ = raw.close(h).await;
                });
            }
        }
    }
}

#[async_trait]
impl RemoteReader for RusshReader {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, BrowserError> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.ready_pos < self.ready.len() {
            let avail = &self.ready[self.ready_pos..];
            let n = avail.len().min(buf.len());
            buf[..n].copy_from_slice(&avail[..n]);
            self.ready_pos += n;
            if self.ready_pos >= self.ready.len() {
                self.ready.clear();
                self.ready_pos = 0;
            }
            return Ok(n);
        }
        if self.eof {
            return Ok(0);
        }
        let handle = self
            .handle
            .as_ref()
            .ok_or_else(|| BrowserError::other("read: file handle closed"))?
            .clone();

        self.refill_pipeline(&handle);
        let Some(req) = self.in_flight.pop_front() else {
            return Ok(0);
        };
        let result = req
            .task
            .await
            .map_err(|e| BrowserError::other(format!("read task failed: {e}")))?;
        match result {
            Ok(Some(data)) if !data.is_empty() => {
                let got = data.len();
                self.logical_offset = self.logical_offset.saturating_add(got as u64);
                if got < req.len {
                    // Short read: discard speculative reads issued past the
                    // true next offset, and adapt chunk size if the server
                    // caps read replies below our current chunk size.
                    self.abort_in_flight();
                    self.next_req_offset = self.logical_offset;
                    if got >= 4096 && got < self.chunk_size {
                        self.chunk_size = got;
                    }
                } else {
                    self.window = (self.window * 2).min(MAX_IN_FLIGHT_READS);
                    self.refill_pipeline(&handle);
                }
                let n = got.min(buf.len());
                buf[..n].copy_from_slice(&data[..n]);
                if n < got {
                    self.ready = data;
                    self.ready_pos = n;
                }
                Ok(n)
            }
            Ok(_) => {
                self.eof = true;
                self.abort_in_flight();
                Ok(0)
            }
            Err(e) => {
                self.abort_in_flight();
                Err(e)
            }
        }
    }
    async fn stat(&self) -> Result<Option<RemoteNode>, BrowserError> {
        let handle = self
            .handle
            .as_ref()
            .ok_or_else(|| BrowserError::other("fstat: file handle closed"))?;
        let meta = self
            .raw
            .fstat(handle)
            .await
            .map_err(|e| sftp_err("fstat", e))?;
        Ok(Some(node_from(String::new(), &meta.attrs)))
    }
    async fn close(mut self: Box<Self>) -> Result<(), BrowserError> {
        self.abort_in_flight();
        let Some(handle) = self.handle.take() else {
            return Ok(());
        };
        self.raw
            .close(handle)
            .await
            .map(|_| ())
            .map_err(|e| sftp_err("close", e))
    }
}

/// RAII guard that temporarily adjusts `RawSftpSession`'s per-request timeout
/// (e.g. to `FSYNC_TIMEOUT_SECS = 180` during `fsync@openssh.com`) and always
/// restores `OP_TIMEOUT_SECS` on completion or cancellation.
struct RawTimeoutGuard<'a> {
    raw: &'a RawSftpSession,
    restore_secs: u64,
}

impl<'a> RawTimeoutGuard<'a> {
    fn new(raw: &'a RawSftpSession, temp_secs: u64, restore_secs: u64) -> Self {
        raw.set_timeout(temp_secs);
        Self { raw, restore_secs }
    }
}

impl Drop for RawTimeoutGuard<'_> {
    fn drop(&mut self) {
        self.raw.set_timeout(self.restore_secs);
    }
}

/// Bounded pipelined SFTP writer backed directly by `RawSftpSession`
/// (Holistic Finding #20): streams up to `MAX_IN_FLIGHT_WRITES` concurrent
/// `SSH_FXP_WRITE` packets, drains server write acknowledgements on `flush()`
/// for accurate progress reporting WITHOUT triggering per-chunk `fsync`, and
/// reserves optional `fsync@openssh.com` strictly for `close()` (bounded to
/// `FSYNC_TIMEOUT = 180 s`).
const SFTP_WRITE_CHUNK: usize = 32 * 1024;
const MAX_IN_FLIGHT_WRITES: usize = 16;

struct RusshWriter {
    raw: Arc<RawSftpSession>,
    handle: Option<String>,
    offset: u64,
    chunk_size: usize,
    fsync_on_close: bool,
    in_flight: VecDeque<tokio::task::JoinHandle<Result<(), BrowserError>>>,
}

impl RusshWriter {
    #[cfg(test)]
    fn new(raw: Arc<RawSftpSession>, handle: String, fsync_on_close: bool) -> Self {
        Self::new_at(raw, handle, 0, fsync_on_close, SFTP_WRITE_CHUNK)
    }

    fn new_at(
        raw: Arc<RawSftpSession>,
        handle: String,
        offset: u64,
        fsync_on_close: bool,
        chunk_size: usize,
    ) -> Self {
        Self {
            raw,
            handle: Some(handle),
            offset,
            chunk_size: chunk_size.max(4096),
            fsync_on_close,
            in_flight: VecDeque::with_capacity(MAX_IN_FLIGHT_WRITES),
        }
    }

    async fn drain_one(&mut self) -> Result<(), BrowserError> {
        if let Some(jh) = self.in_flight.pop_front() {
            jh.await
                .map_err(|e| BrowserError::other(format!("write task failed: {e}")))??;
        }
        Ok(())
    }

    async fn drain_all(&mut self) -> Result<(), BrowserError> {
        let mut first_err: Option<BrowserError> = None;
        while let Some(jh) = self.in_flight.pop_front() {
            let res = jh
                .await
                .map_err(|e| BrowserError::other(format!("write task failed: {e}")))
                .and_then(|r| r);
            if let Err(e) = res {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

impl Drop for RusshWriter {
    fn drop(&mut self) {
        while let Some(jh) = self.in_flight.pop_front() {
            jh.abort();
        }
        if let Some(h) = self.handle.take() {
            let raw = Arc::clone(&self.raw);
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                rt.spawn(async move {
                    let _ = raw.close(h).await;
                });
            }
        }
    }
}

#[async_trait]
impl RemoteWriter for RusshWriter {
    async fn write_all(&mut self, data: &[u8]) -> Result<(), BrowserError> {
        let handle = self
            .handle
            .as_ref()
            .ok_or_else(|| BrowserError::other("write: file handle closed"))?
            .clone();
        for piece in data.chunks(self.chunk_size) {
            while self.in_flight.len() >= MAX_IN_FLIGHT_WRITES {
                self.drain_one().await?;
            }
            let raw = Arc::clone(&self.raw);
            let h = handle.clone();
            let off = self.offset;
            let buf = piece.to_vec();
            self.offset += piece.len() as u64;
            self.in_flight.push_back(tokio::spawn(async move {
                raw.write(h, off, buf)
                    .await
                    .map(|_| ())
                    .map_err(|e| sftp_err("write", e))
            }));
        }
        Ok(())
    }

    async fn flush(&mut self) -> Result<(), BrowserError> {
        // The ACK barrier: drain all pending SFTP write acknowledgements so
        // reported progress reflects server-acknowledged bytes WITHOUT calling
        // `fsync@openssh.com` per chunk (Holistic Finding #20).
        self.drain_all().await
    }

    async fn close(mut self: Box<Self>) -> Result<(), BrowserError> {
        let write_res = self.drain_all().await;
        let Some(handle) = self.handle.take() else {
            return write_res;
        };
        let fsync_res = if write_res.is_ok() && self.fsync_on_close {
            let _guard = RawTimeoutGuard::new(&self.raw, FSYNC_TIMEOUT_SECS, OP_TIMEOUT_SECS);
            match tokio::time::timeout(FSYNC_TIMEOUT, self.raw.fsync(handle.clone())).await {
                Ok(Ok(_)) => Ok(()),
                Ok(Err(SftpClientError::Status(s)))
                    if s.status_code == StatusCode::OpUnsupported =>
                {
                    Ok(())
                }
                Ok(Err(e)) => Err(sftp_err("fsync", e)),
                Err(_) => Err(BrowserError::timeout(format!(
                    "fsync: timed out after {}s",
                    FSYNC_TIMEOUT_SECS
                ))),
            }
        } else {
            Ok(())
        };
        let close_res = self
            .raw
            .close(handle)
            .await
            .map(|_| ())
            .map_err(|e| sftp_err("close", e));
        write_res.and(fsync_res).and(close_res)
    }
}

/// Drop guard that ensures an opened SFTP directory handle is closed even if
/// the caller's future is dropped/cancelled mid-page (Holistic Finding #16).
struct DirHandleGuard {
    raw: Arc<RawSftpSession>,
    handle: Option<String>,
}

impl DirHandleGuard {
    fn new(raw: Arc<RawSftpSession>, handle: String) -> Self {
        Self {
            raw,
            handle: Some(handle),
        }
    }

    fn handle(&self) -> &str {
        self.handle.as_deref().unwrap_or("")
    }

    async fn close_now(mut self) {
        if let Some(h) = self.handle.take() {
            let _ = self.raw.close(h).await;
        }
    }
}

impl Drop for DirHandleGuard {
    fn drop(&mut self) {
        if let Some(h) = self.handle.take() {
            let raw = Arc::clone(&self.raw);
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                rt.spawn(async move {
                    let _ = raw.close(h).await;
                });
            }
        }
    }
}

/// Append-only paged `READDIR` over `RawSftpSession` (Holistic Finding #16 &
/// Audit Bug #14). Serves BOTH unlimited `read_dir` (for copy walkers,
/// `max_valid = None`) and capped `read_dir_limited` (for UI listings,
/// `max_valid = Some(cap)`), bounding raw entries inspected, page count, and
/// total wall-clock duration independently of valid-name count, avoiding
/// retaining rejected/duplicate nodes in memory when capped, and closing the
/// directory handle on completion, early cap, limit expiry, error, and drop.
async fn read_dir_paged(
    raw: &Arc<RawSftpSession>,
    path: &str,
    max_valid: Option<usize>,
) -> Result<Vec<RemoteNode>, BrowserError> {
    let (max_raw, max_pages, max_dur) = match max_valid {
        Some(cap) => (
            cap.saturating_mul(4).max(40_000),
            2_000usize,
            Duration::from_secs(OP_TIMEOUT_SECS),
        ),
        None => (
            500_000usize,
            20_000usize,
            Duration::from_secs(OP_TIMEOUT_SECS * 2),
        ),
    };
    read_dir_paged_with_limits(raw, path, max_valid, max_raw, max_pages, max_dur).await
}

pub(crate) async fn read_dir_paged_with_limits(
    raw: &Arc<RawSftpSession>,
    path: &str,
    max_valid: Option<usize>,
    max_raw_entries: usize,
    max_pages: usize,
    max_duration: Duration,
) -> Result<Vec<RemoteNode>, BrowserError> {
    let deadline = tokio::time::Instant::now() + max_duration;
    let opened = tokio::time::timeout(
        deadline.saturating_duration_since(tokio::time::Instant::now()),
        raw.opendir(path),
    )
    .await
    .map_err(|_| {
        BrowserError::new(
            ErrorKind::Unreachable,
            "list: timed out waiting for the server",
        )
    })?
    .map_err(|e| sftp_err("list", e))?;
    let guard = DirHandleGuard::new(Arc::clone(raw), opened.handle);
    let mut out: Vec<RemoteNode> = Vec::new();
    let mut valid_seen: Option<std::collections::HashSet<String>> =
        max_valid.map(|cap| std::collections::HashSet::with_capacity(cap.min(4096) + 1));
    let mut pages = 0usize;
    let mut raw_seen = 0usize;
    let mut skipped_count = 0u64;
    let mut result: Result<(), BrowserError> = Ok(());

    'pages: loop {
        if pages >= max_pages {
            result = Err(BrowserError::new(
                ErrorKind::Other,
                format!("list: directory listing exceeded safety page limit ({max_pages} pages)"),
            ));
            break;
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            result = Err(BrowserError::new(
                ErrorKind::Unreachable,
                "list: timed out waiting for the server",
            ));
            break;
        }
        match tokio::time::timeout(remaining, raw.readdir(guard.handle())).await {
            Err(_) => {
                result = Err(BrowserError::new(
                    ErrorKind::Unreachable,
                    "list: timed out waiting for the server",
                ));
                break;
            }
            Ok(Ok(batch)) => {
                pages += 1;
                if batch.files.is_empty() {
                    break;
                }
                for f in batch.files {
                    raw_seen += 1;
                    if raw_seen > max_raw_entries {
                        result = Err(BrowserError::new(
                            ErrorKind::Other,
                            format!(
                                "list: directory listing exceeded safety entry limit ({max_raw_entries} entries)"
                            ),
                        ));
                        break 'pages;
                    }
                    // Audit Bug #8: skip structural `.` and `..` entries.
                    if f.filename == "." || f.filename == ".." {
                        continue;
                    }
                    if let (Some(cap), Some(seen)) = (max_valid, valid_seen.as_mut()) {
                        if !crate::browser::listing::safe_remote_name(&f.filename)
                            || !seen.insert(f.filename.clone())
                        {
                            // Audit Bug #14: never retain rejected or duplicate
                            // nodes in memory when capped.
                            skipped_count = skipped_count.saturating_add(1);
                            continue;
                        }
                        out.push(node_from(f.filename, &f.attrs));
                        if seen.len() > cap {
                            // Truncation is now proven (cap + 1 distinct valid entries).
                            break 'pages;
                        }
                    } else {
                        out.push(node_from(f.filename, &f.attrs));
                    }
                }
            }
            Ok(Err(SftpClientError::Status(s))) if s.status_code == StatusCode::Eof => break,
            Ok(Err(e)) => {
                result = Err(sftp_err("list", e));
                break;
            }
        }
    }

    guard.close_now().await;
    result?;
    if max_valid.is_some() && skipped_count > 0 {
        out.push(RemoteNode {
            name: crate::browser::listing::SKIPPED_COUNT_SENTINEL.to_string(),
            is_dir: false,
            is_symlink: false,
            is_regular: false,
            is_unknown: true,
            size: skipped_count,
            mtime: 0,
            perm: 0,
        });
    }
    Ok(out)
}

#[async_trait]
impl SftpTransport for RusshTransport {
    async fn realpath(&self, path: &str) -> Result<String, BrowserError> {
        let name = self
            .raw
            .realpath(path)
            .await
            .map_err(|e| sftp_err("realpath", e))?;
        name.files
            .into_iter()
            .next()
            .map(|f| f.filename)
            .ok_or_else(|| BrowserError::other("realpath: empty SFTP Name reply"))
    }

    async fn read_dir(&self, path: &str) -> Result<Vec<RemoteNode>, BrowserError> {
        read_dir_paged(&self.raw, path, None).await
    }

    async fn read_dir_limited(
        &self,
        path: &str,
        max_valid_entries: usize,
    ) -> Result<Vec<RemoteNode>, BrowserError> {
        read_dir_paged(&self.raw, path, Some(max_valid_entries)).await
    }

    async fn stat(&self, path: &str) -> Result<Option<RemoteNode>, BrowserError> {
        match self.raw.stat(path).await {
            Ok(a) => Ok(Some(node_from(String::new(), &a.attrs))),
            Err(e) => missing_if_not_found("stat", e),
        }
    }

    async fn lstat(&self, path: &str) -> Result<Option<RemoteNode>, BrowserError> {
        match self.raw.lstat(path).await {
            Ok(a) => Ok(Some(node_from(String::new(), &a.attrs))),
            Err(e) => missing_if_not_found("lstat", e),
        }
    }

    async fn mkdir(&self, path: &str, perm: u32) -> Result<(), BrowserError> {
        self.raw
            .mkdir(path, FileAttributes::empty())
            .await
            .map_err(|e| sftp_err("mkdir", e))?;
        // Best-effort mode application (SETSTAT is standard SFTP; servers
        // that ignore it still leave a usable directory).
        let _ = self
            .raw
            .setstat(
                path,
                FileAttributes {
                    permissions: Some(perm),
                    ..Default::default()
                },
            )
            .await;
        Ok(())
    }

    async fn remove_file(&self, path: &str) -> Result<(), BrowserError> {
        self.raw
            .remove(path)
            .await
            .map(|_| ())
            .map_err(|e| sftp_err("remove", e))
    }

    async fn remove_dir(&self, path: &str) -> Result<(), BrowserError> {
        self.raw
            .rmdir(path)
            .await
            .map(|_| ())
            .map_err(|e| sftp_err("rmdir", e))
    }

    async fn rename(&self, from: &str, to: &str) -> Result<(), BrowserError> {
        // Vanilla SSH_FXP_RENAME. M0: replace-or-refuse DIFFERS by flavor —
        // callers must pre-check existence and never rely on server refusal.
        self.raw
            .rename(from, to)
            .await
            .map(|_| ())
            .map_err(|e| sftp_err("rename", e))
    }

    async fn posix_rename(&self, from: &str, to: &str) -> Result<(), BrowserError> {
        if !self.has_posix_rename() {
            return Err(BrowserError::unsupported(
                "posix-rename@openssh.com is not advertised by this server",
            ));
        }
        let raw = &self.raw;
        let from_len = u32::try_from(from.len())
            .map_err(|_| BrowserError::other("posix_rename: source path too long"))?;
        let to_len = u32::try_from(to.len())
            .map_err(|_| BrowserError::other("posix_rename: destination path too long"))?;
        let mut data = Vec::with_capacity(8 + from.len() + to.len());
        data.extend_from_slice(&from_len.to_be_bytes());
        data.extend_from_slice(from.as_bytes());
        data.extend_from_slice(&to_len.to_be_bytes());
        data.extend_from_slice(to.as_bytes());
        match raw.extended("posix-rename@openssh.com", data).await {
            Ok(russh_sftp::protocol::Packet::Status(s)) if s.status_code == StatusCode::Ok => {
                Ok(())
            }
            Ok(russh_sftp::protocol::Packet::Status(s)) => {
                Err(sftp_err("posix-rename", SftpClientError::Status(s)))
            }
            Ok(_) => Err(BrowserError::other(
                "posix-rename: unexpected SFTP packet reply",
            )),
            Err(e) => Err(sftp_err("posix-rename", e)),
        }
    }

    async fn hardlink(&self, from: &str, to: &str) -> Result<(), BrowserError> {
        if !self.has_hardlink() {
            return Err(BrowserError::unsupported(
                "hardlink@openssh.com is not advertised by this server",
            ));
        }
        self.raw
            .hardlink(from, to)
            .await
            .map(|_| ())
            .map_err(|e| sftp_err("hardlink", e))
    }

    async fn symlink(&self, target: &str, path: &str) -> Result<(), BrowserError> {
        // Bug #1: OpenSSH `sftp-server` (PROTOCOL §4.1) and Tailscale SSH
        // (`github.com/pkg/sftp`) reverse the SFTP v3 draft argument order on
        // the wire: string 1 is `targetpath`, string 2 is `linkpath`.
        // `russh_sftp::RawSftpSession::symlink(a, b)` serializes `a` first and
        // `b` second, so pass `(target, path)`.
        self.raw
            .symlink(target, path)
            .await
            .map(|_| ())
            .map_err(|e| sftp_err("symlink", e))
    }

    async fn read_link(&self, path: &str) -> Result<String, BrowserError> {
        let name = self
            .raw
            .readlink(path)
            .await
            .map_err(|e| sftp_err("readlink", e))?;
        name.files
            .into_iter()
            .next()
            .map(|f| f.filename)
            .ok_or_else(|| BrowserError::other("readlink: empty SFTP Name reply"))
    }

    async fn open_read(&self, path: &str) -> Result<Box<dyn RemoteReader>, BrowserError> {
        self.open_read_at(path, 0).await
    }

    async fn open_read_at(
        &self,
        path: &str,
        offset: u64,
    ) -> Result<Box<dyn RemoteReader>, BrowserError> {
        let opened = self
            .raw
            .open(path, OpenFlags::READ, FileAttributes::empty())
            .await
            .map_err(|e| sftp_err("open", e))?;
        Ok(Box::new(RusshReader::new_at(
            Arc::clone(&self.raw),
            opened.handle,
            offset,
            self.sftp_limits.read_chunk,
        )))
    }

    async fn create_exclusive(
        &self,
        path: &str,
        perm: u32,
    ) -> Result<Box<dyn RemoteWriter>, BrowserError> {
        let opened = self
            .raw
            .open(
                path,
                OpenFlags::CREATE | OpenFlags::EXCLUDE | OpenFlags::WRITE,
                FileAttributes {
                    permissions: Some(perm),
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| sftp_err("create", e))?;
        let fsync_on_close = self.extensions.contains_key("fsync@openssh.com");
        Ok(Box::new(RusshWriter::new_at(
            Arc::clone(&self.raw),
            opened.handle,
            0,
            fsync_on_close,
            self.sftp_limits.write_chunk,
        )))
    }

    async fn open_write_resume(
        &self,
        path: &str,
        offset: u64,
    ) -> Result<Box<dyn RemoteWriter>, BrowserError> {
        // Open existing staged file without CREATE/EXCLUDE/TRUNCATE so bytes
        // `[0..offset)` remain intact and missing files fail cleanly.
        let opened = self
            .raw
            .open(path, OpenFlags::WRITE, FileAttributes::empty())
            .await
            .map_err(|e| sftp_err("open-resume", e))?;
        let fsync_on_close = self.extensions.contains_key("fsync@openssh.com");
        Ok(Box::new(RusshWriter::new_at(
            Arc::clone(&self.raw),
            opened.handle,
            offset,
            fsync_on_close,
            self.sftp_limits.write_chunk,
        )))
    }

    async fn statvfs_avail(&self, path: &str) -> Result<Option<u64>, BrowserError> {
        if !self.extensions.contains_key("statvfs@openssh.com") {
            return Ok(None);
        }
        match self.raw.statvfs(path).await {
            Ok(st) => {
                let unit = if st.fragment_size > 0 {
                    st.fragment_size
                } else {
                    st.block_size
                };
                Ok(Some(st.blocks_avail.saturating_mul(unit)))
            }
            Err(SftpClientError::Status(s)) if s.status_code == StatusCode::OpUnsupported => {
                Ok(None)
            }
            Err(e) => Err(sftp_err("statvfs", e)),
        }
    }

    async fn check_file_sha256(&self, path: &str) -> Result<Option<String>, BrowserError> {
        if !self.supports_check_file_sha256() {
            return Ok(None);
        }
        // Try `check-file-name` first; if the server only supports
        // `check-file-handle`, fall back to opening a read handle.
        let name_payload = encode_check_file_req(path)?;
        match self.raw.extended("check-file-name", name_payload).await {
            Ok(Packet::ExtendedReply(reply)) => return parse_check_file_sha256_reply(&reply.data),
            Ok(Packet::Status(s)) if s.status_code == StatusCode::OpUnsupported => {}
            Err(SftpClientError::Status(s)) if s.status_code == StatusCode::OpUnsupported => {}
            Ok(Packet::Status(s)) => {
                return Err(sftp_err("check-file-name", SftpClientError::Status(s)));
            }
            Ok(_) => {
                return Err(BrowserError::other(
                    "check-file-name: unexpected SFTP packet reply",
                ));
            }
            Err(e) => return Err(sftp_err("check-file-name", e)),
        }

        let opened = self
            .raw
            .open(path, OpenFlags::READ, FileAttributes::empty())
            .await
            .map_err(|e| sftp_err("check-file-handle open", e))?;
        let handle = opened.handle;
        let handle_payload = encode_check_file_req(&handle)?;
        let res = self.raw.extended("check-file-handle", handle_payload).await;
        let _ = self.raw.close(handle).await;
        match res {
            Ok(Packet::ExtendedReply(reply)) => parse_check_file_sha256_reply(&reply.data),
            Ok(Packet::Status(s)) if s.status_code == StatusCode::OpUnsupported => Ok(None),
            Err(SftpClientError::Status(s)) if s.status_code == StatusCode::OpUnsupported => {
                Ok(None)
            }
            Ok(Packet::Status(s)) => Err(sftp_err("check-file-handle", SftpClientError::Status(s))),
            Ok(_) => Err(BrowserError::other(
                "check-file-handle: unexpected SFTP packet reply",
            )),
            Err(e) => Err(sftp_err("check-file-handle", e)),
        }
    }

    async fn set_attrs(
        &self,
        path: &str,
        mode: Option<u32>,
        mtime: Option<i64>,
    ) -> Result<(), BrowserError> {
        // Bug #60: Clamp timestamps to SFTP v3 u32 range instead of wrapping,
        // and mirror `mtime` into `atime` because SFTP v3 packs both under
        // `SSH_FILEXFER_ATTR_ACMODTIME` (leaving `atime: None` sends 0 = 1970-01-01).
        let ts = mtime.map(clamp_sftp_time);
        self.raw
            .setstat(
                path,
                FileAttributes {
                    permissions: mode,
                    atime: ts,
                    mtime: ts,
                    ..Default::default()
                },
            )
            .await
            .map(|_| ())
            .map_err(|e| sftp_err("setstat", e))
    }

    fn has_hardlink(&self) -> bool {
        self.extensions.contains_key("hardlink@openssh.com")
    }

    fn has_posix_rename(&self) -> bool {
        self.extensions.contains_key("posix-rename@openssh.com")
    }

    fn extensions(&self) -> &BTreeMap<String, String> {
        &self.extensions
    }

    fn win_agent(&self) -> Option<crate::browser::win_agent::WinAgent> {
        self.win_agent
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
            .filter(|a| a.proven())
    }
    fn agent_cap(&self) -> crate::browser::agent::AgentCap {
        self.agent_cap
            .lock()
            .ok()
            .and_then(|slot| *slot)
            .unwrap_or(crate::browser::agent::AgentCap::SftpOnly)
    }

    async fn open_exec(
        &self,
        cmd: &str,
    ) -> Result<Box<dyn crate::browser::agent::ExecChannel>, BrowserError> {
        self.open_exec_with_timeout(cmd, EXEC_OPEN_TIMEOUT).await
    }

    async fn close(self: Box<Self>) -> Result<(), BrowserError> {
        let _ = self.raw.close_session();
        disconnect_bounded(&self.ssh, "browser session done").await;
        Ok(())
    }
}

#[allow(dead_code)]
fn encode_sftp_string(out: &mut Vec<u8>, s: &str) -> Result<(), BrowserError> {
    let len = u32::try_from(s.len())
        .map_err(|_| BrowserError::other("SFTP extension string too long"))?;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(s.as_bytes());
    Ok(())
}

#[allow(dead_code)]
fn encode_check_file_req(target: &str) -> Result<Vec<u8>, BrowserError> {
    // draft-ietf-secsh-filexfer-extensions-00 §3.2:
    //   string target (filename or handle)
    //   string hash-algorithm-list ("sha256")
    //   uint64 start-offset (0)
    //   uint64 length (0 = entire file)
    //   uint32 block-size (0 = whole-file single digest)
    let mut data = Vec::with_capacity(4 + target.len() + 4 + 6 + 8 + 8 + 4);
    encode_sftp_string(&mut data, target)?;
    encode_sftp_string(&mut data, "sha256")?;
    data.extend_from_slice(&0u64.to_be_bytes());
    data.extend_from_slice(&0u64.to_be_bytes());
    data.extend_from_slice(&0u32.to_be_bytes());
    Ok(data)
}

#[allow(dead_code)]
fn parse_check_file_sha256_reply(data: &[u8]) -> Result<Option<String>, BrowserError> {
    if data.len() < 4 {
        return Err(BrowserError::other("check-file: truncated extended reply"));
    }
    let alg_len = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
    if data.len() < 4 + alg_len {
        return Err(BrowserError::other(
            "check-file: truncated hash algorithm name",
        ));
    }
    let alg = std::str::from_utf8(&data[4..4 + alg_len])
        .map_err(|_| BrowserError::other("check-file: invalid UTF-8 algorithm name"))?;
    if !alg.eq_ignore_ascii_case("sha256") && !alg.eq_ignore_ascii_case("sha-256") {
        return Ok(None);
    }
    let hash_bytes = &data[4 + alg_len..];
    if hash_bytes.len() != 32 {
        return Err(BrowserError::other(format!(
            "check-file: expected 32-byte SHA-256 digest, got {} bytes",
            hash_bytes.len()
        )));
    }
    let mut hex = String::with_capacity(64);
    for b in hash_bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok(Some(hex))
}

fn classify_exhausted_auth(
    user: &str,
    host: &str,
    loaded_any: bool,
    agent_tried_any: bool,
    rsa_skipped: &[String],
) -> BrowserError {
    if !loaded_any && !agent_tried_any && !rsa_skipped.is_empty() {
        return BrowserError::new(
            ErrorKind::Unsupported,
            format!(
                "auth: RSA key file(s) {} found for {user}@{host}, but this build no \
                 longer supports in-process RSA signing (RUSTSEC-2023-0071, owner \
                 decision). Use an Ed25519 or ECDSA key file, or add the RSA key to \
                 your ssh-agent — agent-side signing still works.",
                rsa_skipped.join(", ")
            ),
        );
    }
    BrowserError::new(
        ErrorKind::Auth,
        format!(
            "auth: no working credential for {user}@{host} — tried tailnet identity, \
             key files (id_ed25519/id_ecdsa) and ssh-agent. Password auth is \
             never attempted; an encrypted key file needs the ssh-agent."
        ),
    )
}

fn clamp_sftp_time(secs: i64) -> u32 {
    secs.clamp(0, i64::from(u32::MAX)) as u32
}

impl RusshTransport {
    #[allow(dead_code)]
    fn supports_check_file_sha256(&self) -> bool {
        if let Some(algs) = self.extensions.get("check-file") {
            if algs.split(',').any(|a| {
                let a = a.trim();
                a.eq_ignore_ascii_case("sha256") || a.eq_ignore_ascii_case("sha-256")
            }) {
                return true;
            }
        }
        self.extensions.contains_key("check-file-name")
            || self.extensions.contains_key("check-file-handle")
    }

    async fn open_exec_on_dedicated_ssh(
        &self,
    ) -> Result<(russh::Channel<client::Msg>, client::Handle<ClientHandler>), BrowserError> {
        let (ssh, _auth, _failure) = connect_ssh_only(&self.connect_params).await?;
        match ssh.channel_open_session().await {
            Ok(ch) => Ok((ch, ssh)),
            Err(e) => {
                disconnect_bounded(&ssh, "exec channel failed").await;
                Err(classify_exec_open_err("exec channel open", e))
            }
        }
    }

    async fn open_exec_with_timeout(
        &self,
        cmd: &str,
        timeout: Duration,
    ) -> Result<Box<dyn crate::browser::agent::ExecChannel>, BrowserError> {
        // Finding #26 & Bug #10: bound both `channel_open_session` and `exec`
        // (including any `MaxSessions=1` dedicated-connection fallback) so a
        // peer that answers keepalives but never confirms cannot stall callers.
        let deadline = tokio::time::Instant::now() + timeout;
        let run = async {
            let (mut channel, mut aux_ssh) = if self.single_session.load(Ordering::Relaxed) {
                let (ch, ssh) = self.open_exec_on_dedicated_ssh().await?;
                (ch, Some(ssh))
            } else {
                match self.ssh.channel_open_session().await {
                    Ok(ch) => (ch, None),
                    Err(russh::Error::ChannelOpenFailure(_)) => {
                        // Bug #10: `MaxSessions=1` servers refuse a second
                        // session channel while SFTP occupies slot #1. Fall
                        // back to a dedicated exec-only SSH connection.
                        self.single_session.store(true, Ordering::Relaxed);
                        let (ch, ssh) = self.open_exec_on_dedicated_ssh().await?;
                        (ch, Some(ssh))
                    }
                    Err(e) => {
                        return Err(classify_exec_open_err("exec channel open", e));
                    }
                }
            };

            let exec_res = async {
                channel
                    .exec(true, cmd)
                    .await
                    .map_err(|e| classify_exec_open_err("exec request", e))?;
                await_channel_confirmation(
                    &mut channel,
                    BrowserError::unsupported("the server refused the remote exec request"),
                    "exec request",
                )
                .await?;
                Ok::<(), BrowserError>(())
            }
            .await;

            if let Err(err) = exec_res {
                if let Some(ssh) = aux_ssh.take() {
                    disconnect_bounded(&ssh, "exec setup failed").await;
                }
                return Err(err);
            }
            Ok::<
                (
                    russh::Channel<client::Msg>,
                    Option<client::Handle<ClientHandler>>,
                ),
                BrowserError,
            >((channel, aux_ssh))
        };

        let (channel, aux_ssh) = tokio::time::timeout_at(deadline, run).await.map_err(|_| {
            BrowserError::new(
                ErrorKind::Unreachable,
                "unreachable: timed out opening remote exec channel",
            )
        })??;
        Ok(Box::new(SshExecChannel::new(channel, aux_ssh)))
    }
}

enum ExecReadEvent {
    Stdout(Vec<u8>),
    StdoutEof,
    Failure(BrowserError),
}

#[derive(Debug, Clone, Copy, Default)]
struct ExecExitState {
    exit: Option<u32>,
    closed: bool,
}

/// M2b / Phase 1: the real exec-channel adapter — one SSH exec session driven
/// as an `agent::ExecChannel`. Splits `Channel` into `(ChannelReadHalf,
/// ChannelWriteHalf)` and runs a dedicated background pump task continuously
/// draining `read_half.wait()` so incoming stdout/stderr/progress frames NEVER
/// fill russh's 100-packet channel buffer and deadlock the single SSH session
/// event loop while the caller is writing stdin.
struct SshExecChannel {
    write_half: russh::ChannelWriteHalf<client::Msg>,
    writer: Box<dyn AsyncWrite + Unpin + Send>,
    /// Dedicated SSH handle opened on `MaxSessions=1` fallback; disconnected
    /// (bounded to 3 s) when this exec channel is dropped.
    aux_ssh: Option<client::Handle<ClientHandler>>,
    /// Background task continuously draining `ChannelReadHalf::wait()`.
    pump_task: tokio::task::JoinHandle<()>,
    stdout_rx: mpsc::UnboundedReceiver<ExecReadEvent>,
    stdout_queued_bytes: Arc<AtomicUsize>,
    stdout_space_notify: Arc<Notify>,
    stdout_buf: Vec<u8>,
    stdout_pos: usize,
    stdout_eof: bool,
    stderr: Arc<Mutex<Vec<u8>>>,
    exit_rx: watch::Receiver<ExecExitState>,
}

impl Drop for SshExecChannel {
    fn drop(&mut self) {
        self.pump_task.abort();
        if let Some(ssh) = self.aux_ssh.take() {
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                rt.spawn(async move {
                    disconnect_bounded(&ssh, "exec channel done").await;
                });
            }
        }
    }
}

impl SshExecChannel {
    fn new(
        channel: russh::Channel<client::Msg>,
        aux_ssh: Option<client::Handle<ClientHandler>>,
    ) -> Self {
        let (mut read_half, write_half) = channel.split();
        let writer = Box::new(write_half.make_writer());
        let (stdout_tx, stdout_rx) = mpsc::unbounded_channel();
        let stdout_queued_bytes = Arc::new(AtomicUsize::new(0));
        let stdout_space_notify = Arc::new(Notify::new());
        let stderr = Arc::new(Mutex::new(Vec::new()));
        let (exit_tx, exit_rx) = watch::channel(ExecExitState::default());

        let pump_queued = Arc::clone(&stdout_queued_bytes);
        let pump_notify = Arc::clone(&stdout_space_notify);
        let pump_stderr = Arc::clone(&stderr);

        let pump_task = tokio::spawn(async move {
            let mut sent_eof = false;
            while let Some(msg) = read_half.wait().await {
                match msg {
                    ChannelMsg::Data { data } => {
                        let bytes = data.to_vec();
                        let len = bytes.len();
                        if len > 0 {
                            pump_queued.fetch_add(len, Ordering::SeqCst);
                            if stdout_tx.send(ExecReadEvent::Stdout(bytes)).is_err() {
                                break;
                            }
                            // Apply generous memory backpressure only if >16 MiB
                            // of unread stdout accumulates (never blocks normal
                            // agent progress/ACK frames).
                            while pump_queued.load(Ordering::SeqCst)
                                >= EXEC_STDOUT_BACKPRESSURE_BYTES
                            {
                                if stdout_tx.is_closed() {
                                    break;
                                }
                                pump_notify.notified().await;
                            }
                        }
                    }
                    ChannelMsg::ExtendedData { data, ext } => {
                        if ext == 1 {
                            let mut g = pump_stderr.lock().unwrap_or_else(|p| p.into_inner());
                            let room = crate::browser::agent::STDERR_CAP.saturating_sub(g.len());
                            g.extend(data.iter().take(room).copied());
                        }
                    }
                    ChannelMsg::ExitStatus { exit_status } => {
                        exit_tx.send_modify(|s| {
                            s.exit = Some(exit_status);
                        });
                    }
                    ChannelMsg::Eof => {
                        if !sent_eof {
                            sent_eof = true;
                            let _ = stdout_tx.send(ExecReadEvent::StdoutEof);
                        }
                    }
                    ChannelMsg::Close => {
                        if !sent_eof {
                            sent_eof = true;
                            let _ = stdout_tx.send(ExecReadEvent::StdoutEof);
                        }
                        exit_tx.send_modify(|s| {
                            s.closed = true;
                        });
                        break;
                    }
                    ChannelMsg::Failure => {
                        let _ = stdout_tx.send(ExecReadEvent::Failure(BrowserError::unsupported(
                            "the server refused the remote exec request",
                        )));
                    }
                    _ => {}
                }
            }
            if !sent_eof {
                let _ = stdout_tx.send(ExecReadEvent::StdoutEof);
            }
            exit_tx.send_modify(|s| {
                s.closed = true;
            });
        });

        Self {
            write_half,
            writer,
            aux_ssh,
            pump_task,
            stdout_rx,
            stdout_queued_bytes,
            stdout_space_notify,
            stdout_buf: Vec::new(),
            stdout_pos: 0,
            stdout_eof: false,
            stderr,
            exit_rx,
        }
    }
}

#[async_trait]
impl crate::browser::agent::ExecChannel for SshExecChannel {
    async fn write_all(&mut self, data: &[u8]) -> Result<(), BrowserError> {
        AsyncWriteExt::write_all(&mut self.writer, data)
            .await
            .map_err(|e| {
                BrowserError::new(
                    classify_message(&e.to_string()),
                    format!("agent stream write: {e}"),
                )
            })?;
        AsyncWriteExt::flush(&mut self.writer).await.map_err(|e| {
            BrowserError::new(
                classify_message(&e.to_string()),
                format!("agent stream flush: {e}"),
            )
        })
    }

    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, BrowserError> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if self.stdout_pos < self.stdout_buf.len() {
                let avail = &self.stdout_buf[self.stdout_pos..];
                let n = avail.len().min(buf.len());
                buf[..n].copy_from_slice(&avail[..n]);
                self.stdout_pos += n;
                if self.stdout_pos >= self.stdout_buf.len() {
                    let drained = self.stdout_buf.len();
                    self.stdout_buf.clear();
                    self.stdout_pos = 0;
                    self.stdout_queued_bytes
                        .fetch_sub(drained, Ordering::SeqCst);
                    self.stdout_space_notify.notify_one();
                }
                return Ok(n);
            }
            if self.stdout_eof {
                return Ok(0);
            }
            match self.stdout_rx.recv().await {
                Some(ExecReadEvent::Stdout(bytes)) => {
                    self.stdout_buf = bytes;
                    self.stdout_pos = 0;
                }
                Some(ExecReadEvent::StdoutEof) | None => {
                    self.stdout_eof = true;
                    return Ok(0);
                }
                Some(ExecReadEvent::Failure(err)) => {
                    return Err(err);
                }
            }
        }
    }

    async fn close_stdin(&mut self) -> Result<(), BrowserError> {
        // SSH channel EOF = "no more stdin" for the remote process — the
        // agent's self-clean arming, and the plugin cleanup ordering's
        // first step (close the child's stdin, then wait bounded).
        self.write_half.eof().await.map_err(|e| {
            let kind = if is_russh_transport_drop(&e) {
                ErrorKind::Unreachable
            } else {
                classify_message(&e.to_string())
            };
            BrowserError::new(kind, format!("agent stdin close: {e}"))
        })
    }

    async fn wait_exit(&mut self, timeout: Duration) -> Option<u32> {
        // Wait for the process status until the CHANNEL completes (Close or
        // message-stream exhaustion), not until stdout EOF: a status that
        // follows EOF must still be observed.
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let state = *self.exit_rx.borrow();
            if state.exit.is_some() || state.closed {
                return state.exit;
            }
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return state.exit;
            }
            match tokio::time::timeout(left, self.exit_rx.changed()).await {
                Ok(Ok(())) => continue,
                Ok(Err(_)) | Err(_) => return self.exit_rx.borrow().exit,
            }
        }
    }

    fn stderr_tail(&self) -> String {
        self.stderr
            .lock()
            .map(|g| String::from_utf8_lossy(&g).into_owned())
            .unwrap_or_default()
    }
}

/// Resolve a `~`-prefixed key-file argument (test/config convenience).
/// `~` expansion for configured key paths (pure; unit-tested, config UI in M2).
#[allow(dead_code)]
pub fn expand_key_path(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    }
    Path::new(p).to_path_buf()
}

/// Connection broker: holds the per-flavor trust store and the persisted
/// config, resolves the account pin, and opens transports. One connection
/// per `open()` call — no multiplexing, so the Windows sshd shared-session
/// stall class cannot occur by construction (report §6.6.1).
pub struct SessionCtx {
    pub trust: Arc<TrustStore>,
    pub config: Arc<crate::browser::ConfigStore>,
}

impl SessionCtx {
    /// `config_dir` is the app config dir; trust pins live under
    /// `browser-trust/`, the config JSON is `browser.json`.
    pub fn new(config_dir: &Path) -> Self {
        Self {
            trust: Arc::new(TrustStore::new(config_dir.join("browser-trust"))),
            config: Arc::new(crate::browser::ConfigStore::new(
                config_dir.join("browser.json"),
            )),
        }
    }

    /// Resolve the account for `host`, fixed for the whole call: the pinned
    /// `as_user` (what the pane showed and the user confirmed) wins, else the
    /// saved setting, else ssh's own config, else the local user. Port of
    /// `account()` (bin/tailfiles:143-168) — every child gets it explicitly
    /// so a mid-run config change can't switch accounts under a guard.
    pub async fn resolve_user(
        &self,
        host: &str,
        as_user: Option<&str>,
    ) -> Result<String, BrowserError> {
        if let Some(u) = as_user {
            let u = u.trim();
            if !u.is_empty() {
                if !crate::browser::valid_user(u) {
                    return Err(BrowserError::new(
                        ErrorKind::Account,
                        format!("Can't tell which account to use on {host}"),
                    ));
                }
                return Ok(u.to_string());
            }
        }
        if let Some(u) = self.config.user_for(host) {
            return Ok(u);
        }
        if let Some(u) = ssh_config_user(host).await {
            if crate::browser::valid_user(&u) {
                return Ok(u);
            }
        }
        Err(BrowserError::new(
            ErrorKind::Account,
            format!("Can't tell which account to use on {host}"),
        ))
    }

    /// Open an authenticated SFTP transport over a single TCP connection
    /// (banner snooped via `PrefixedStream` — zero throwaway `[preauth]` probe
    /// sockets) with per-flavor host-key pinning. `tailscale_host_keys` (from
    /// `tailscale status`) cross-checks the negotiated key for Tailscale SSH.
    pub async fn open(
        &self,
        host: &str,
        user: &str,
        tailscale_host_keys: Vec<String>,
    ) -> Result<RusshTransport, BrowserError> {
        self.open_with_dial_ip(host, None, user, tailscale_host_keys)
            .await
    }

    /// Open an authenticated SFTP transport dialing `dial_ip` (e.g. Tailscale
    /// `100.x.y.z`) first with FQDN fallback to `host`, while always keying
    /// `TrustStore` by the canonical `host` peer ID / DNS name.
    pub async fn open_with_dial_ip(
        &self,
        host: &str,
        dial_ip: Option<&str>,
        user: &str,
        tailscale_host_keys: Vec<String>,
    ) -> Result<RusshTransport, BrowserError> {
        connect_with_banner_snoop(ConnectParams {
            host: host.to_string(),
            dial_host: dial_ip.map(str::to_string),
            port: 22,
            user: user.to_string(),
            flavor: ServerFlavor::Openssh, // overwritten by single-TCP banner snoop
            trust: Arc::clone(&self.trust),
            tailscale_host_keys,
            key_files: Vec::new(),
        })
        .await
    }
}

/// Lightweight, health-checked per-`(host, user)` SSH/SFTP session pool.
/// Verifies cached transports via an active SSH ping + SFTP liveness probe
/// before returning them, and automatically evicts dead or dropped transports.
#[allow(dead_code)]
pub struct SessionPool {
    entries: Mutex<HashMap<(String, String), Arc<RusshTransport>>>,
    probe_timeout: Duration,
}

#[allow(dead_code)]
impl Default for SessionPool {
    fn default() -> Self {
        Self::new()
    }
}

#[allow(dead_code)]
impl SessionPool {
    pub fn new() -> Self {
        Self::with_probe_timeout(SESSION_POOL_PROBE_TIMEOUT)
    }

    pub fn with_probe_timeout(probe_timeout: Duration) -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            probe_timeout,
        }
    }

    /// Return a cached, verified-healthy transport for `(host, user)`, or
    /// `None` if absent (automatically evicting dead entries on probe failure).
    pub async fn get(&self, host: &str, user: &str) -> Option<Arc<RusshTransport>> {
        let key = (host.to_string(), user.to_string());
        let candidate = {
            let guard = self.entries.lock().unwrap_or_else(|p| p.into_inner());
            guard.get(&key).cloned()
        }?;
        if candidate.check_alive(self.probe_timeout).await {
            return Some(candidate);
        }
        self.evict_if_same(host, user, &candidate);
        candidate.disconnect().await;
        None
    }

    /// Return a healthy cached transport for `(host, user)`, or open and cache
    /// a fresh one using `connect_fn`.
    pub async fn get_or_connect<F, Fut>(
        &self,
        host: &str,
        user: &str,
        connect_fn: F,
    ) -> Result<Arc<RusshTransport>, BrowserError>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<RusshTransport, BrowserError>>,
    {
        if let Some(existing) = self.get(host, user).await {
            return Ok(existing);
        }
        let fresh = Arc::new(connect_fn().await?);
        self.put(host, user, Arc::clone(&fresh));
        Ok(fresh)
    }

    /// Store a healthy transport under `(host, user)`.
    pub fn put(&self, host: &str, user: &str, transport: Arc<RusshTransport>) {
        let mut guard = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        guard.insert((host.to_string(), user.to_string()), transport);
    }

    /// Explicitly evict `(host, user)` (e.g. after observing a mid-transfer drop).
    pub fn evict(&self, host: &str, user: &str) -> Option<Arc<RusshTransport>> {
        let mut guard = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        guard.remove(&(host.to_string(), user.to_string()))
    }

    /// Evict `(host, user)` only if the cached entry is the exact same `Arc`
    /// instance, avoiding racing evictions against a freshly reconnected entry.
    pub fn evict_if_same(&self, host: &str, user: &str, transport: &Arc<RusshTransport>) -> bool {
        let key = (host.to_string(), user.to_string());
        let mut guard = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        let same = guard
            .get(&key)
            .map(|cur| Arc::ptr_eq(cur, transport))
            .unwrap_or(false);
        if same {
            guard.remove(&key);
        }
        same
    }

    /// Evict all cached sessions.
    pub fn clear(&self) {
        let mut guard = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        guard.clear();
    }

    pub fn len(&self) -> usize {
        self.entries.lock().unwrap_or_else(|p| p.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keepalive_and_window_config_values() {
        let cfg = build_ssh_client_config();
        assert!(
            cfg.inactivity_timeout.is_none(),
            "inactivity_timeout must be None so russh keepalives govern liveness"
        );
        assert_eq!(cfg.keepalive_interval, Some(Duration::from_secs(10)));
        assert_eq!(cfg.keepalive_max, 6);
        assert_eq!(cfg.window_size, 8 * 1024 * 1024);
        assert_eq!(cfg.maximum_packet_size, 65535);
        assert!(cfg.nodelay);
    }

    #[tokio::test]
    async fn configure_tcp_socket_sets_nodelay_and_keepalive() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accept = tokio::spawn(async move { listener.accept().await.unwrap() });
        let stream = TcpStream::connect(addr).await.unwrap();
        configure_tcp_socket(&stream);
        assert!(stream.nodelay().unwrap());
        let sock = socket2::SockRef::from(&stream);
        assert!(sock.keepalive().unwrap());
        let _ = accept.await;
    }

    #[tokio::test]
    async fn prefixed_stream_replays_prefix_then_underlying_bytes_and_writes() {
        let (client_io, mut server_io) = tokio::io::duplex(4096);
        let prefix = b"SSH-2.0-OpenSSH_9.6\r\n".to_vec();
        let mut prefixed = PrefixedStream::new(prefix.clone(), client_io);

        let srv = tokio::spawn(async move {
            server_io.write_all(b"REST_OF_STREAM").await.unwrap();
            let mut got = vec![0u8; 10];
            server_io.read_exact(&mut got).await.unwrap();
            got
        });

        // Read in small chunks across the prefix/inner boundary.
        let mut collected = Vec::new();
        let mut chunk = [0u8; 7];
        while collected.len() < prefix.len() + b"REST_OF_STREAM".len() {
            let n = prefixed.read(&mut chunk).await.unwrap();
            assert!(n > 0);
            collected.extend_from_slice(&chunk[..n]);
        }
        assert_eq!(collected, b"SSH-2.0-OpenSSH_9.6\r\nREST_OF_STREAM");

        prefixed.write_all(b"CLIENT_MSG").await.unwrap();
        prefixed.flush().await.unwrap();
        assert_eq!(srv.await.unwrap(), b"CLIENT_MSG");
    }

    #[test]
    fn transient_transport_drops_classify_as_unreachable() {
        for msg in [
            "sender dropped",
            "session closed",
            "Disconnected",
            "Disconnect",
            "KeepaliveTimeout",
            "Keepalive timeout",
            "broken pipe",
            "BrokenPipe",
            "unexpected end of file",
            "UnexpectedEof",
            "Channel send error",
            "SendError: channel closed",
            "RecvError",
            "Connection closed by the remote side",
        ] {
            let kind = classify_message(msg);
            assert_eq!(
                kind,
                ErrorKind::Unreachable,
                "expected Unreachable for {msg:?}, got {kind:?}"
            );
            assert!(BrowserError::new(kind, msg).is_transient());
        }

        // Disk full & torn-read classification
        assert_eq!(
            classify_message("write: No space left on device"),
            ErrorKind::DiskFull
        );
        assert_eq!(
            classify_message("source file modified during transfer"),
            ErrorKind::SourceMutated
        );
        assert_eq!(
            sftp_err(
                "write",
                SftpClientError::UnexpectedBehavior("sender dropped".into())
            )
            .kind,
            ErrorKind::Unreachable
        );
        assert_eq!(
            sftp_err(
                "read",
                SftpClientError::UnexpectedBehavior("session closed".into())
            )
            .kind,
            ErrorKind::Unreachable
        );

        // russh::Error conversions & exec open drops
        for err in [
            russh::Error::Disconnect,
            russh::Error::HUP,
            russh::Error::KeepaliveTimeout,
            russh::Error::ConnectionTimeout,
            russh::Error::SendError,
            russh::Error::RecvError,
            russh::Error::IO(std::io::Error::from(std::io::ErrorKind::BrokenPipe)),
            russh::Error::IO(std::io::Error::from(std::io::ErrorKind::UnexpectedEof)),
        ] {
            assert!(is_russh_transport_drop(&err), "{err:?} must be drop");
            let berr = BrowserError::from(err);
            assert_eq!(berr.kind, ErrorKind::Unreachable, "{berr:?}");
        }

        // open_exec: ChannelOpenFailure / RequestDenied -> Unsupported; drops -> Unreachable
        let refused = classify_exec_open_err(
            "exec channel open",
            russh::Error::ChannelOpenFailure(russh::ChannelOpenFailure::AdministrativelyProhibited),
        );
        assert_eq!(refused.kind, ErrorKind::Unsupported);
        let req_denied = classify_exec_open_err("exec request", russh::Error::RequestDenied);
        assert_eq!(req_denied.kind, ErrorKind::Unsupported);
        let dropped = classify_exec_open_err("exec channel open", russh::Error::Disconnect);
        assert_eq!(dropped.kind, ErrorKind::Unreachable);
        let ka_drop = classify_exec_open_err("exec channel open", russh::Error::KeepaliveTimeout);
        assert_eq!(ka_drop.kind, ErrorKind::Unreachable);
    }

    #[test]
    fn banner_classification() {
        // M0-observed banners.
        assert_eq!(
            ServerFlavor::from_banner("SSH-2.0-Tailscale"),
            Some(ServerFlavor::TailscaleSsh)
        );
        assert_eq!(
            ServerFlavor::from_banner("SSH-2.0-OpenSSH_10.3"),
            Some(ServerFlavor::Openssh)
        );
        assert_eq!(
            ServerFlavor::from_banner("SSH-2.0-OpenSSH_for_Windows_9.5"),
            Some(ServerFlavor::OpensshWindows)
        );
        assert_eq!(ServerFlavor::from_banner("HTTP/1.1 400 Bad Request"), None);
        assert_eq!(ServerFlavor::from_banner(""), None);
    }

    #[test]
    fn sftp_error_classification() {
        let e = SftpClientError::Status(russh_sftp::protocol::Status {
            id: 1,
            status_code: StatusCode::NoSuchFile,
            error_message: "No such file".into(),
            language_tag: "en-US".into(),
        });
        assert_eq!(sftp_err("stat", e).kind, ErrorKind::Notfound);

        let e = SftpClientError::Status(russh_sftp::protocol::Status {
            id: 1,
            status_code: StatusCode::PermissionDenied,
            error_message: "Permission denied".into(),
            language_tag: "en-US".into(),
        });
        assert_eq!(sftp_err("open", e).kind, ErrorKind::Denied);

        // Hardlink collisions come back as generic Failure; the message on
        // Tailscale says "file exists" (M0) — map that to Exists, otherwise
        // the placement layer re-checks existence itself.
        let e = SftpClientError::Status(russh_sftp::protocol::Status {
            id: 1,
            status_code: StatusCode::Failure,
            error_message: "file exists".into(),
            language_tag: "en-US".into(),
        });
        assert_eq!(sftp_err("hardlink", e).kind, ErrorKind::Exists);

        let e = SftpClientError::Timeout;
        assert_eq!(sftp_err("read", e).kind, ErrorKind::Unreachable);
    }

    #[test]
    fn message_classification_port() {
        assert_eq!(
            classify_message("auth: tailnet policy does not permit"),
            ErrorKind::Auth
        );
        assert_eq!(
            classify_message("hostkey: changed key refused"),
            ErrorKind::Hostkey
        );
        assert_eq!(
            classify_message("unreachable: TCP timeout"),
            ErrorKind::Unreachable
        );
        assert_eq!(classify_message("No such file"), ErrorKind::Notfound);
        assert_eq!(classify_message("Permission denied"), ErrorKind::Denied);
        assert_eq!(
            classify_message("Operation unsupported"),
            ErrorKind::Unsupported
        );
        assert_eq!(classify_message("weird"), ErrorKind::Other);
    }

    #[test]
    fn node_mapping_from_attrs() {
        let dir = FileAttributes {
            permissions: Some(0o40755),
            size: Some(64),
            mtime: Some(1700000000),
            ..Default::default()
        };
        let n = node_from("d".into(), &dir);
        assert!(n.is_dir && !n.is_symlink && !n.is_unknown);
        assert_eq!(n.mtime, 1700000000);

        let reg = FileAttributes {
            permissions: Some(0o100644),
            size: Some(12),
            ..Default::default()
        };
        let n = node_from("f".into(), &reg);
        assert!(n.is_regular && !n.is_dir);

        let link = FileAttributes {
            permissions: Some(0o120777),
            ..Default::default()
        };
        assert!(node_from("l".into(), &link).is_symlink);

        // No permissions → unknown type (treated cautiously by callers).
        let none = FileAttributes::default();
        assert!(node_from("x".into(), &none).is_unknown);
    }
    /// N1 (B7 follow-up): with the russh `rsa` feature dropped
    /// (RUSTSEC-2023-0071, decisions.md #6), both RSA key-file shapes
    /// fail SAFE through the auth key-file loop — no panic, no silent
    /// misbehavior:
    /// - OpenSSH-format RSA still DECODES (ssh-key parses it under `alloc`,
    ///   not `rsa`), hits the `Algorithm::Rsa` detection in the loop and
    ///   yields the NAMED typed Unsupported error.
    /// - Legacy PEM RSA does NOT decode (russh keys format layer returns
    ///   UnsupportedKeyType with the feature off) → the loop's load-error
    ///   `continue` → the generic Auth error.
    ///
    /// Keys below are throwaway test-only material (2048-bit, no passphrase,
    /// generated for this fixture; authenticate nothing).
    #[test]
    fn rsa_key_files_fail_safe_without_the_rsa_feature() {
        let dir = std::env::temp_dir().join(format!("m1-n1-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        // 1. OpenSSH-format RSA: decodes, and the detection predicate that
        //    drives the typed Unsupported error fires.
        let ossh_path = dir.join("id_rsa_ossh");
        std::fs::write(&ossh_path, OPENSSH_FORMAT_RSA_TEST_KEY).unwrap();
        let parsed = keys::load_secret_key(&ossh_path, None)
            .expect("OpenSSH-format RSA still decodes without the rsa feature");
        assert!(
            matches!(parsed.algorithm(), keys::Algorithm::Rsa { .. }),
            "Algorithm::Rsa detection must fire → typed Unsupported path"
        );

        // 2. Legacy PEM RSA: load FAILS (UnsupportedKeyType with the feature
        //    off) → the auth loop `continue`s → generic Auth error, no panic.
        let pem_path = dir.join("id_rsa_pem");
        std::fs::write(&pem_path, LEGACY_PEM_RSA_TEST_KEY).unwrap();
        let err = keys::load_secret_key(&pem_path, None)
            .expect_err("legacy PEM RSA must NOT decode without the rsa feature");
        assert!(
            err.to_string().to_lowercase().contains("unsupported")
                || err.to_string().to_lowercase().contains("rsa"),
            "unexpected load error: {err}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    pub(super) const OPENSSH_FORMAT_RSA_TEST_KEY: &str = "-----BEGIN OPENSSH PRIVATE KEY-----
b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAABFwAAAAdzc2gtcn
NhAAAAAwEAAQAAAQEAvlcbDHN9FOYVbs9NEzX/JKUQGcvil3Sa/JOQMcJDoUcEdzHVxxdZ
WztDGy+ctLJt9NwRcXQwM/seYSSSQGX2Up3rQ6HgVCH5xVINrFBgTZC2ZLMS84OAl/lDMB
U7Mx5ItdLVHlo8+La7DJzPsxcoPvOwKBkowViQT2ROB+gf94ujaitfWEMtFKEZmYrKnNyg
UeRR15gi+Onx+L8E/Q6ZZgoqoFFITrPCmmP+xVjaH0oq2jYtrOM7dt1NazbeSxElFa6hQa
nAI5Qk2nydsLmNr2AEQKYSRlI71CqRdWcpzVghRZOhszMNA2fec7AlI0Q1Ye7VoEuhpkBY
aW6zwnQETQAAA8A0qNSnNKjUpwAAAAdzc2gtcnNhAAABAQC+VxsMc30U5hVuz00TNf8kpR
AZy+KXdJr8k5AxwkOhRwR3MdXHF1lbO0MbL5y0sm303BFxdDAz+x5hJJJAZfZSnetDoeBU
IfnFUg2sUGBNkLZksxLzg4CX+UMwFTszHki10tUeWjz4trsMnM+zFyg+87AoGSjBWJBPZE
4H6B/3i6NqK19YQy0UoRmZisqc3KBR5FHXmCL46fH4vwT9DplmCiqgUUhOs8KaY/7FWNof
SiraNi2s4zt23U1rNt5LESUVrqFBqcAjlCTafJ2wuY2vYARAphJGUjvUKpF1ZynNWCFFk6
GzMw0DZ95zsCUjRDVh7tWgS6GmQFhpbrPCdARNAAAAAwEAAQAAAQAvHGYwfcE+0/gIFj0w
fRPqoQRMLj+mVxEpZOiyuC9/EpHTYr1T6r6OKyvf5bf2rZcznOigWS65HvWU+7VLRTFjn3
ykn8Njb4lfwoBp3vcHG8NZR01wgmLouqRbmVWuwFck0cs4GQOwV6ISbBmobRnkAvLd6eRB
fscxL1V09Yo7/aDFNjQDrYRThDpV5BqWlXvwRZi1V+NrUBIcWbehFFKt9Dy3aBhx06hHb5
8zjpE56aSCViWhyHm7MBSoeVojefpDpr7Jakix0/epkYYRduK119KbCzqTA3tEse1DtuqC
IGH5uIVl1fe+nh6lfUkPnf6BT5Vy0KL9rpZQMR0MWRttAAAAgQD4Rq2GXZxvxvn0oj6eEo
edKweoME5cLV3h3QB+dHb6/aAOOBjmsxjqPLWWAtElgAT8jdTEyLd8i6nWHCpl6isPwsyk
bEtIog7z1wv4Rvdome45or08gJF01XoGI3YgraNb4lHWWSIigyQTPL27wBCl3j9jaj7Nfb
/b7W3pIELoXAAAAIEA+x0goQfjmP4TH0FLegVhjDAQfx6fj6jFp/2H23T8Tn1x1BfsZtXT
/1goRZii6z3v0AWSGiQ46pEHoFcDUpWQd/qgtGXVrknioABWN6CSaRTh5M05chThAfuSup
qmMUqF60rq3u/V4hGFkT9ArRmRkF/Xblw0aDlIlm9Al7Pp2w8AAACBAMILP0c1gQU+ncs3
vsdPFmmooQFgB6qy5dlCcUGSHAy5G7p8Yw1pFyfqN/UIcoABC5iN7VpJJBkA0ytPenno2w
AwI5ZGq+ccZL9dBvuAzj167564GC6nTSzm64w2FNk/Bfln+S8d5knaQq2bhkv53hs16wtA
JNTbjxt2+j8BtNrjAAAACm0xLW4xLXRlc3Q=
-----END OPENSSH PRIVATE KEY-----";

    const LEGACY_PEM_RSA_TEST_KEY: &str = "-----BEGIN RSA PRIVATE KEY-----
MIIEowIBAAKCAQEAlecraqYTmFr2/D/mNe87sTPVDjZxo8ADBueFuwJMvscs8kBb
3EajVwWkfpZQHF1XXUFlal3jHwHRDJWZJCJm6/Iac72MSVKfn2i877lOILs5CzbK
zdxBlw1aG11pONfYqOHlmyRLiVXiFaHoDFqCkKNtXrf2ksqFd7so5b+nV9Evv14t
d/uQTJhYFLTP/fBZYxAeY8cf32Vv7cb/JxNUxtzYbopkyI8nvVM6e7B13W/bceyg
C12OkTek8s8uEyO3cWubmIBi4U+AZ9AtIdM/46SpZ7V7AfmnvyBUH+kLJ95Q9wLM
fiSxlhddonxZlQcFd3W9npR9TZrAtLMN8a42cQIDAQABAoIBAFVaXzpGffnOMbvH
lok3QsHPRYzmKyaV+iNASMEGujQWrNzzEFsITZELQXJinBLKgygySFCcTOom2qVT
uPL+M6Q9Ihqs3ugRB5p4xLuqw3WXpQ9hj3BP7XjYvWm/cl5PaKogleAUdn4oTKcM
nVgLYTSCGZBJJzjF3+EgzFSlH9+7+VlDa4uTRUbtViKKWZyN55qbu2xtARXS48D5
y3ukgCAaFjxASZdv+bZUc4hQzfyAycAI5prZ1tQVs811EGyQMlubIJLvGvdzzOG7
Cjmp423+LR8I+j3nSzsjPQmEZqh62zOxIV8ceWkziA4gigNv8xlTJb/l0lUIMJlT
1LH6itECgYEAx2WSVQaDPmwychheWQ8niGfG1oQIs4/noka9a61Ksrz7l6WUPGBr
CV/9XOmDQ3K6zrO/1qbURgjCkEHypLePsDyXQTEFFgMUAGJiWd/ZOe7TtPdy9RJw
XVb0cbY9D87ytebOXlg2SvehChurggJ4A/CdZV/bpv4DG6Q7rk+ecFsCgYEAwHTS
GLe6Vni7+XhJbc1kRTEoeXWZEKohV7zzz907LLIGa4XElhBtiy5XTp+68WY+IZCv
vvd7P9IpO9r6WjPPv3LdNyfK5Pw08HcXaa+opvuVTbJhB3djP8xCqNXyAsckRjKB
EQnDiLCKIVo/PM28bm68eH6+2+OtAqf+iRylriMCgYAJ/qBgHKx1c4zvxSLtieHs
Z29DD2k0PvFYY/1YqV4GKYze5BDTGe4jkSktABNxTQ3qEH58Lu6S+Btwia207fKI
3fCi9ucPXGYjQss1QBAuZDc+aezcNell9FbaYE0dPr1Rutj7R6apCVKMJCjrol4L
rILnMu/apf7X4tqO+TSy4wKBgQCbZXhC9w7hRWlaPNLlcwN0jwXEVLz75LM5edtP
yq0+IJzocsFR/f/FcuySEo1K36hpR79wLbn5xUMADoc5ED69sgyGvX2pOS+xvidM
ccZ21gsvCkooUjD0UYS9eMqJjaxvddYbIMwecZWG6qzG9sQgUw+hJ44KVKLc0zLG
GTh6CwKBgFmJ0tIBN0a4sQe5H9qeYfSPbpeJ1sIL+olscXP0+q+YwsI9N8MrMGqM
ZUL/jkhM15B4OWsgkIS9a2a6+670bW1uL5660HbtwSxvAt7VhCa6IsULxDyx0Jx4
Wdlj8alBZoITtFBHPGIPvHqqAjV8fNbDomLxImXrVYxsgRa3DssZ
-----END RSA PRIVATE KEY-----";

    /// Holistic U2 (#16): append-only paged `read_dir_paged` over a real
    /// in-process `russh-sftp` server covers BOTH capped presentation listings
    /// (stopping after cap+1 distinct safe entries without reading remaining
    /// pages) AND unlimited walker traversal (consuming every page), closing
    /// the directory handle on completion, early cap, and error.
    #[tokio::test]
    async fn holistic_u2_f16_paged_readdir_caps_presentation_and_traverses_unlimited_with_close() {
        use russh_sftp::protocol::{File, Handle, Name, Status, StatusCode, Version};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        struct PagedSftpServer {
            pages_total: usize,
            per_page: usize,
            fail_on_page: Option<usize>,
            readdir_calls: Arc<AtomicUsize>,
            close_calls: Arc<AtomicUsize>,
            cur_page: AtomicUsize,
            closed: AtomicBool,
        }

        impl russh_sftp::server::Handler for PagedSftpServer {
            type Error = StatusCode;
            fn unimplemented(&self) -> Self::Error {
                StatusCode::OpUnsupported
            }
            async fn init(
                &mut self,
                version: u32,
                _extensions: std::collections::HashMap<String, String>,
            ) -> Result<Version, Self::Error> {
                Ok(Version {
                    version,
                    extensions: std::collections::HashMap::new(),
                })
            }
            async fn opendir(&mut self, id: u32, _path: String) -> Result<Handle, Self::Error> {
                self.cur_page.store(0, Ordering::SeqCst);
                self.closed.store(false, Ordering::SeqCst);
                Ok(Handle {
                    id,
                    handle: "dir-1".into(),
                })
            }
            async fn readdir(&mut self, id: u32, _handle: String) -> Result<Name, Self::Error> {
                let p = self.cur_page.fetch_add(1, Ordering::SeqCst);
                self.readdir_calls.fetch_add(1, Ordering::SeqCst);
                if self.fail_on_page == Some(p) {
                    return Err(StatusCode::Failure);
                }
                if p >= self.pages_total {
                    return Err(StatusCode::Eof);
                }
                let mut files = Vec::with_capacity(self.per_page);
                for j in 0..self.per_page {
                    let idx = p * self.per_page + j;
                    let name = format!("item-{idx:05}");
                    files.push(File::new(
                        name,
                        FileAttributes {
                            size: Some(idx as u64),
                            permissions: Some(0o100644),
                            ..Default::default()
                        },
                    ));
                }
                Ok(Name { id, files })
            }
            async fn close(&mut self, id: u32, _handle: String) -> Result<Status, Self::Error> {
                self.closed.store(true, Ordering::SeqCst);
                self.close_calls.fetch_add(1, Ordering::SeqCst);
                Ok(Status {
                    id,
                    status_code: StatusCode::Ok,
                    error_message: "ok".into(),
                    language_tag: "en".into(),
                })
            }
        }

        async fn run_case(
            pages_total: usize,
            per_page: usize,
            fail_on_page: Option<usize>,
            limit: Option<usize>,
        ) -> (Result<Vec<RemoteNode>, BrowserError>, usize, usize) {
            let (client_io, server_io) = tokio::io::duplex(256 * 1024);
            let readdir_calls = Arc::new(AtomicUsize::new(0));
            let close_calls = Arc::new(AtomicUsize::new(0));
            let srv = PagedSftpServer {
                pages_total,
                per_page,
                fail_on_page,
                readdir_calls: Arc::clone(&readdir_calls),
                close_calls: Arc::clone(&close_calls),
                cur_page: AtomicUsize::new(0),
                closed: AtomicBool::new(false),
            };
            let srv_task = tokio::spawn(async move {
                russh_sftp::server::run(server_io, srv).await;
            });
            let raw = Arc::new(RawSftpSession::new(client_io));
            raw.init().await.unwrap();
            let res = read_dir_paged(&raw, "/big", limit).await;
            let _ = raw.close_session();
            let _ = srv_task.await;
            (
                res,
                readdir_calls.load(Ordering::SeqCst),
                close_calls.load(Ordering::SeqCst),
            )
        }

        // 1. Capped presentation listing stops early (after 1 page of 25 > cap 10)
        //    instead of reading all 20 pages, and closes the dir handle.
        let (capped, calls, closes) = run_case(20, 25, None, Some(10)).await;
        let capped = capped.unwrap();
        assert_eq!(
            capped.len(),
            11,
            "stops right at cap + 1 to prove truncation"
        );
        assert_eq!(calls, 1, "must not fetch remaining pages past cap");
        assert_eq!(closes, 1, "must close dir handle on early cap");

        // 2. Unlimited walker reads ALL pages (20 * 25 = 500 entries) and closes handle.
        let (all, calls_all, closes_all) = run_case(20, 25, None, None).await;
        let all = all.unwrap();
        assert_eq!(all.len(), 500);
        assert_eq!(all[0].name, "item-00000");
        assert_eq!(all[499].name, "item-00499");
        assert_eq!(calls_all, 21, "20 data pages + 1 EOF");
        assert_eq!(closes_all, 1, "must close dir handle on EOF");

        // 3. Error mid-listing still closes the dir handle cleanly.
        let (err, _, closes_err) = run_case(5, 10, Some(2), None).await;
        assert!(err.is_err());
        assert_eq!(
            closes_err, 1,
            "must close dir handle even on mid-stream error"
        );
    }
}

/// Loopback exec-channel regression harness (M3-EXEC-STATUS-REPAIR-20261123).
///
/// A real russh server over 127.0.0.1 emits scripted ChannelMsg sequences;
/// the PRODUCTION `connect()` (auth + SFTP subsystem) and the production
/// `open_exec()` adapter are driven exactly as callers drive them
/// (write/EOF, read to stdout EOF, then `wait_exit`). This reproduces the
/// client-side defect deterministically: the adapter treated stdout-side
/// EOF as terminal, so an ExitStatus delivered after EOF was never pumped.
/// Attribution note: the archived live-peer probes observed correct stdout
/// with NO exit status — they did not trace message order, and the peers'
/// actual wire ordering remains unmeasured. The loopback proves the
/// EOF-before-status mechanism is a real client failure mode (and the
/// repaired client's handling of both orderings); it does not measure what
/// either peer's sshd sent.
#[cfg(test)]
mod exec_status_loopback {
    use super::*;
    use crate::browser::agent::ExecChannel;
    use crate::browser::transport::SftpTransport;
    use russh::server::{
        self, Auth, ChannelOpenHandle, Msg as SrvMsg, Server as _, Session as SrvSession,
        VerifiedPublicKey,
    };
    use russh::{Channel, ChannelId};
    use russh_sftp::server::Handler as SftpHandler;
    use std::collections::HashMap;
    use std::path::PathBuf;

    #[derive(Clone)]
    enum Seq {
        EofThenStatus(u32),
        StatusBeforeEof(u32),
        EofCloseNoStatus,
        StderrThenStatus(u32),
        Refuse,
        Silent,
        NeverConfirm,
        ChattyBidirectional {
            stdout_packets: usize,
            stderr_packets: usize,
        },
    }

    #[derive(Clone, Default)]
    struct RecordedSftp {
        symlinks: Arc<Mutex<Vec<(String, String)>>>,
        setstats: Arc<Mutex<Vec<(String, FileAttributes)>>>,
    }

    struct MinimalSftp {
        recorded: RecordedSftp,
    }
    impl SftpHandler for MinimalSftp {
        type Error = StatusCode;
        fn unimplemented(&self) -> Self::Error {
            StatusCode::OpUnsupported
        }
        async fn symlink(
            &mut self,
            id: u32,
            linkpath: String,
            targetpath: String,
        ) -> Result<russh_sftp::protocol::Status, Self::Error> {
            self.recorded
                .symlinks
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push((linkpath, targetpath));
            Ok(russh_sftp::protocol::Status {
                id,
                status_code: StatusCode::Ok,
                error_message: "ok".into(),
                language_tag: "en".into(),
            })
        }
        async fn setstat(
            &mut self,
            id: u32,
            path: String,
            attrs: FileAttributes,
        ) -> Result<russh_sftp::protocol::Status, Self::Error> {
            self.recorded
                .setstats
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push((path, attrs));
            Ok(russh_sftp::protocol::Status {
                id,
                status_code: StatusCode::Ok,
                error_message: "ok".into(),
                language_tag: "en".into(),
            })
        }
    }

    async fn run_seq(ch: Channel<SrvMsg>, seq: Seq) {
        match seq {
            Seq::EofThenStatus(rc) => {
                let _ = ch.data_bytes(&b"out"[..]).await;
                let _ = ch.eof().await;
                let _ = ch.exit_status(rc).await;
                let _ = ch.close().await;
            }
            Seq::StatusBeforeEof(rc) => {
                let _ = ch.data_bytes(&b"out"[..]).await;
                let _ = ch.exit_status(rc).await;
                let _ = ch.eof().await;
                let _ = ch.close().await;
            }
            Seq::EofCloseNoStatus => {
                let _ = ch.data_bytes(&b"out"[..]).await;
                let _ = ch.eof().await;
                let _ = ch.close().await;
            }
            Seq::StderrThenStatus(rc) => {
                let _ = ch.extended_data_bytes(1, &b"err"[..]).await;
                let _ = ch.data_bytes(&b"out"[..]).await;
                let _ = ch.eof().await;
                let _ = ch.exit_status(rc).await;
                let _ = ch.close().await;
            }
            Seq::ChattyBidirectional {
                stdout_packets,
                stderr_packets,
            } => {
                // Concurrently emit >200 stdout + >200 stderr packets (far
                // exceeding russh's 100-packet channel buffer) while draining
                // stdin until EOF so any missing concurrent client drain would
                // deadlock russh's single session loop.
                let (mut rd, wr) = ch.split();
                let emit = tokio::spawn(async move {
                    for i in 0..stdout_packets {
                        let line = format!("P:{i:04}\n");
                        let _ = wr.data_bytes(line.into_bytes()).await;
                        if i < stderr_packets {
                            let err = format!("E:{i:04}\n");
                            let _ = wr.extended_data_bytes(1, err.into_bytes()).await;
                        }
                    }
                    wr
                });
                let mut stdin_total = 0usize;
                while let Some(msg) = rd.wait().await {
                    match msg {
                        ChannelMsg::Data { data } => stdin_total += data.len(),
                        ChannelMsg::Eof | ChannelMsg::Close => break,
                        _ => {}
                    }
                }
                if let Ok(wr) = emit.await {
                    let summary = format!("STDIN:{stdin_total}\n");
                    let _ = wr.data_bytes(summary.into_bytes()).await;
                    let _ = wr.eof().await;
                    let _ = wr.exit_status(0).await;
                    let _ = wr.close().await;
                }
            }
            Seq::Refuse | Seq::Silent | Seq::NeverConfirm => {}
        }
    }

    #[derive(Clone)]
    struct LoopServer {
        scripts: Arc<HashMap<String, Seq>>,
        max_sessions: Option<usize>,
        recorded: RecordedSftp,
    }

    struct LoopHandler {
        scripts: Arc<HashMap<String, Seq>>,
        channels: Arc<Mutex<HashMap<ChannelId, Channel<SrvMsg>>>>,
        max_sessions: Option<usize>,
        opened_sessions: usize,
        recorded: RecordedSftp,
    }

    impl server::Handler for LoopHandler {
        type Error = russh::Error;

        async fn auth_publickey(
            &mut self,
            _user: &str,
            _key: VerifiedPublicKey<'_>,
        ) -> Result<Auth, Self::Error> {
            Ok(Auth::Accept)
        }

        async fn channel_open_session(
            &mut self,
            channel: Channel<SrvMsg>,
            reply: ChannelOpenHandle,
            _session: &mut SrvSession,
        ) -> Result<(), Self::Error> {
            if let Some(limit) = self.max_sessions {
                if self.opened_sessions >= limit {
                    reply
                        .reject(russh::ChannelOpenFailure::AdministrativelyProhibited)
                        .await;
                    return Ok(());
                }
            }
            self.opened_sessions += 1;
            self.channels
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(channel.id(), channel);
            reply.accept().await;
            Ok(())
        }

        async fn subsystem_request(
            &mut self,
            channel_id: ChannelId,
            name: &str,
            session: &mut SrvSession,
        ) -> Result<(), Self::Error> {
            if name != "sftp" {
                return session.channel_failure(channel_id);
            }
            session.channel_success(channel_id)?;
            if let Some(ch) = self
                .channels
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&channel_id)
            {
                let recorded = self.recorded.clone();
                tokio::spawn(async move {
                    russh_sftp::server::run(ch.into_stream(), MinimalSftp { recorded }).await;
                });
            }
            Ok(())
        }

        async fn exec_request(
            &mut self,
            channel_id: ChannelId,
            data: &[u8],
            session: &mut SrvSession,
        ) -> Result<(), Self::Error> {
            let cmd = String::from_utf8_lossy(data).into_owned();
            let mut guard = self.channels.lock().unwrap_or_else(|p| p.into_inner());
            let Some(ch) = guard.remove(&channel_id) else {
                return session.channel_failure(channel_id);
            };
            drop(guard);
            match self.scripts.get(&cmd) {
                Some(Seq::Refuse) => session.channel_failure(channel_id),
                Some(Seq::NeverConfirm) => {
                    self.channels
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .insert(channel_id, ch);
                    Ok(())
                }
                Some(seq) => {
                    session.channel_success(channel_id)?;
                    let seq = seq.clone();
                    tokio::spawn(async move {
                        run_seq(ch, seq).await;
                    });
                    Ok(())
                }
                None => session.channel_failure(channel_id),
            }
        }
    }

    impl server::Server for LoopServer {
        type Handler = LoopHandler;
        fn new_client(&mut self, _addr: Option<std::net::SocketAddr>) -> LoopHandler {
            LoopHandler {
                scripts: self.scripts.clone(),
                channels: Arc::new(Mutex::new(HashMap::new())),
                max_sessions: self.max_sessions,
                opened_sessions: 0,
                recorded: self.recorded.clone(),
            }
        }
    }

    async fn loop_setup(scripts: HashMap<String, Seq>) -> (u16, PathBuf, PathBuf) {
        let (port, key, dir, _recorded) = loop_setup_ext(scripts, None).await;
        (port, key, dir)
    }

    async fn loop_setup_ext(
        scripts: HashMap<String, Seq>,
        max_sessions: Option<usize>,
    ) -> (u16, PathBuf, PathBuf, RecordedSftp) {
        use russh::keys::ssh_key::private::Ed25519Keypair;
        use russh::keys::PrivateKey;
        let host_key = PrivateKey::from(Ed25519Keypair::from_seed(&[1u8; 32]));
        let client_key = PrivateKey::from(Ed25519Keypair::from_seed(&[2u8; 32]));
        let dir = std::env::temp_dir().join(format!(
            "m3-exec-loop-{}",
            crate::browser::transfer::new_stage_tag()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let key_path = dir.join("id_ed25519");
        client_key
            .write_openssh_file(&key_path, russh::keys::ssh_key::LineEnding::LF)
            .unwrap();
        let pin = host_key
            .public_key()
            .to_openssh()
            .unwrap()
            .trim()
            .to_string();
        std::fs::write(
            dir.join("pins.openssh.json"),
            serde_json::to_string(&serde_json::json!({ "127.0.0.1": pin })).unwrap(),
        )
        .unwrap();
        let mut config = server::Config::default();
        config.keys.push(host_key);
        config.inactivity_timeout = None;
        let config = Arc::new(config);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let recorded = RecordedSftp::default();
        let mut server = LoopServer {
            scripts: Arc::new(scripts),
            max_sessions,
            recorded: recorded.clone(),
        };
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let handler = server.new_client(socket.peer_addr().ok());
                let cfg = Arc::clone(&config);
                tokio::spawn(async move {
                    let _ = server::run_stream(cfg, socket, handler).await;
                });
            }
        });
        (port, key_path, dir, recorded)
    }

    async fn connect_loop(port: u16, key: PathBuf, dir: PathBuf) -> RusshTransport {
        connect(ConnectParams {
            host: "127.0.0.1".into(),
            dial_host: None,
            port,
            user: "u".into(),
            flavor: ServerFlavor::Openssh,
            trust: Arc::new(TrustStore::new(&dir)),
            tailscale_host_keys: Vec::new(),
            key_files: vec![key],
        })
        .await
        .unwrap()
    }

    /// Production consumption pattern (win_agent::capture / agent flows):
    /// close stdin, read stdout to EOF, THEN ask for the exit status.
    async fn drain(ch: &mut dyn ExecChannel) -> Vec<u8> {
        ch.close_stdin().await.unwrap();
        let mut out = Vec::new();
        loop {
            let mut b = [0u8; 1024];
            let n = ch.read(&mut b).await.unwrap();
            if n == 0 {
                break;
            }
            out.extend_from_slice(&b[..n]);
        }
        out
    }

    fn one(script: &str, seq: Seq) -> HashMap<String, Seq> {
        HashMap::from([(script.to_string(), seq)])
    }

    #[tokio::test]
    async fn exec_status_after_stdout_eof_is_returned_zero() {
        let (port, key, dir) = loop_setup(one("s", Seq::EofThenStatus(0))).await;
        let t = connect_loop(port, key, dir.clone()).await;
        let mut ch = t.open_exec("s").await.unwrap();
        assert_eq!(drain(ch.as_mut()).await, b"out");
        assert_eq!(
            ch.wait_exit(Duration::from_secs(10)).await,
            Some(0),
            "status delivered after stdout EOF must be observed exactly"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn exec_status_after_stdout_eof_is_returned_nonzero() {
        let (port, key, dir) = loop_setup(one("s", Seq::EofThenStatus(7))).await;
        let t = connect_loop(port, key, dir.clone()).await;
        let mut ch = t.open_exec("s").await.unwrap();
        assert_eq!(drain(ch.as_mut()).await, b"out");
        assert_eq!(
            ch.wait_exit(Duration::from_secs(10)).await,
            Some(7),
            "nonzero status delivered after stdout EOF must be observed exactly"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn exec_status_before_eof_still_observed() {
        let (port, key, dir) = loop_setup(one("s", Seq::StatusBeforeEof(3))).await;
        let t = connect_loop(port, key, dir.clone()).await;
        let mut ch = t.open_exec("s").await.unwrap();
        assert_eq!(drain(ch.as_mut()).await, b"out");
        assert_eq!(ch.wait_exit(Duration::from_secs(10)).await, Some(3));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn exec_eof_close_without_status_stays_none_without_busy_loop() {
        let (port, key, dir) = loop_setup(one("s", Seq::EofCloseNoStatus)).await;
        let t = connect_loop(port, key, dir.clone()).await;
        let mut ch = t.open_exec("s").await.unwrap();
        assert_eq!(drain(ch.as_mut()).await, b"out");
        let start = std::time::Instant::now();
        assert_eq!(ch.wait_exit(Duration::from_secs(10)).await, None);
        assert_eq!(ch.wait_exit(Duration::from_secs(10)).await, None);
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "exhausted channel must not be polled in a busy loop"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn exec_silent_channel_wait_is_bounded_unknown() {
        let (port, key, dir) = loop_setup(one("s", Seq::Silent)).await;
        let t = connect_loop(port, key, dir.clone()).await;
        let mut ch = t.open_exec("s").await.unwrap();
        ch.close_stdin().await.unwrap();
        let start = std::time::Instant::now();
        assert_eq!(ch.wait_exit(Duration::from_millis(300)).await, None);
        assert!(start.elapsed() >= Duration::from_millis(250));
        assert!(start.elapsed() < Duration::from_secs(5));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn exec_stderr_preserved_and_status_after_eof_observed() {
        let (port, key, dir) = loop_setup(one("s", Seq::StderrThenStatus(2))).await;
        let t = connect_loop(port, key, dir.clone()).await;
        let mut ch = t.open_exec("s").await.unwrap();
        assert_eq!(drain(ch.as_mut()).await, b"out");
        assert_eq!(
            ch.wait_exit(Duration::from_secs(10)).await,
            Some(2),
            "stderr followed by status after EOF must still report the status"
        );
        assert_eq!(ch.stderr_tail(), "err");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn exec_refusal_is_typed_refusal() {
        let (port, key, dir) = loop_setup(one("s", Seq::Refuse)).await;
        let t = connect_loop(port, key, dir.clone()).await;
        let err = t
            .open_exec("s")
            .await
            .err()
            .expect("exec open must observe refusal");
        assert_eq!(err.kind, crate::browser::ErrorKind::Unsupported);
        assert!(err.message.contains("refused the remote exec request"));
        Box::new(t).close().await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ------------------------------------------------------------------
    // U3 planned integration tests (#26, #27, #34, #35)
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn u3_f26_f34_real_setup_refusal_and_missing_confirmation() {
        use crate::browser::fake::{temp_root, FakeConfig, FakeServer};
        let mut cfg = FakeConfig::tailscale(temp_root("oracle-sftp-refusal"));
        cfg.refuse_sftp = true;
        let server = FakeServer::start(cfg).await;
        let trust_dir = temp_root("oracle-sftp-refusal-trust");
        let err = connect_with_setup_timeout(
            ConnectParams {
                host: server.addr.ip().to_string(),
                dial_host: None,
                port: server.addr.port(),
                user: "u".into(),
                flavor: ServerFlavor::TailscaleSsh,
                trust: Arc::new(TrustStore::new(&trust_dir)),
                tailscale_host_keys: vec![],
                key_files: vec![],
            },
            Duration::from_millis(150),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.kind,
            ErrorKind::Denied,
            "observed subsystem Failure must be Denied: {err:?}"
        );
        assert!(err.message.contains("refused the SFTP subsystem"));
        let _ = std::fs::remove_dir_all(trust_dir);

        let mut cfg = FakeConfig::tailscale(temp_root("oracle-sftp-open-stall"));
        cfg.stall_session_open = true;
        let server = FakeServer::start(cfg).await;
        let trust_dir = temp_root("oracle-sftp-stall-trust");
        let start = std::time::Instant::now();
        let err = connect_with_setup_timeout(
            ConnectParams {
                host: server.addr.ip().to_string(),
                dial_host: None,
                port: server.addr.port(),
                user: "u".into(),
                flavor: ServerFlavor::TailscaleSsh,
                trust: Arc::new(TrustStore::new(&trust_dir)),
                tailscale_host_keys: vec![],
                key_files: vec![],
            },
            Duration::from_millis(80),
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Unreachable, "{err:?}");
        assert!(start.elapsed() < Duration::from_secs(3));
        let _ = std::fs::remove_dir_all(trust_dir);
    }

    #[tokio::test]
    async fn u3_f26_exec_open_deadline_includes_server_confirmation() {
        let (port, key, dir) = loop_setup(one("s", Seq::NeverConfirm)).await;
        let t = connect_loop(port, key, dir.clone()).await;
        let start = std::time::Instant::now();
        let err = t
            .open_exec_with_timeout("s", Duration::from_millis(80))
            .await
            .err()
            .expect("unconfirmed exec must time out during open");
        assert_eq!(err.kind, ErrorKind::Unreachable, "{err:?}");
        assert!(start.elapsed() < Duration::from_secs(3));
        Box::new(t).close().await.unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Finding #35: `read_ssh_banner` skips RFC 4253 preliminary informational
    /// lines until a valid `SSH-` identification arrives, and rejects streams
    /// that exceed line/byte caps or time out.
    #[tokio::test]
    async fn u3_f35_read_ssh_banner_handles_preliminary_lines_and_bounds() {
        let prelim =
            b"Welcome to tailnet bastion\r\nAuthorized users only\r\nSSH-2.0-OpenSSH_9.6\r\n";
        let mut cur = std::io::Cursor::new(&prelim[..]);
        let (flavor, banner) = read_ssh_banner(&mut cur, "host", 22, Duration::from_secs(2))
            .await
            .expect("preliminary informational lines must be skipped");
        assert_eq!(flavor, ServerFlavor::Openssh);
        assert_eq!(banner, "SSH-2.0-OpenSSH_9.6");

        // Exceeding max preliminary lines fails closed with Unsupported.
        let mut spam = Vec::new();
        for i in 0..70 {
            spam.extend_from_slice(format!("banner line {i}\r\n").as_bytes());
        }
        spam.extend_from_slice(b"SSH-2.0-OpenSSH_9.6\r\n");
        let mut cur_spam = std::io::Cursor::new(&spam[..]);
        let err = read_ssh_banner(&mut cur_spam, "host", 22, Duration::from_secs(2))
            .await
            .expect_err("too many preliminary lines must be rejected");
        assert_eq!(err.kind, crate::browser::ErrorKind::Unsupported, "{err:?}");
    }

    /// Finding #27: `ssh_config_user_with_cmd` enforces a strict process
    /// deadline, kills and reaps a stalling helper, and falls back to local user.
    #[cfg(unix)]
    #[tokio::test]
    async fn u3_f27_ssh_config_user_bounds_stalling_process_and_falls_back() {
        let start = std::time::Instant::now();
        let res =
            ssh_config_user_with_cmd("sh", &["-c", "sleep 30"], Duration::from_millis(100)).await;
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "stalling ssh -G must terminate promptly at deadline"
        );
        // Falls back to local env user (or None if unset), never hangs.
        assert_eq!(res, local_env_user());

        // Healthy output still parses `user <name>`.
        let parsed = ssh_config_user_with_cmd(
            "sh",
            &["-c", "printf 'hostname foo\\nuser alice\\n'"],
            Duration::from_secs(2),
        )
        .await;
        assert_eq!(parsed.as_deref(), Some("alice"));
    }

    /// Finding #34: SFTP init timeout / transport errors classify as
    /// `Unreachable` with stage context instead of `subsystem_refused` (`Denied`).
    #[test]
    fn u3_f34_sftp_init_timeout_and_io_classify_as_unreachable() {
        let e_to = classify_sftp_init_err("sftp version init", SftpClientError::Timeout);
        assert_eq!(
            e_to.kind,
            crate::browser::ErrorKind::Unreachable,
            "{e_to:?}"
        );
        assert!(e_to.message.contains("sftp version init"), "{e_to:?}");

        let e_io = classify_sftp_init_err(
            "sftp session init",
            SftpClientError::IO("connection reset".to_string()),
        );
        assert_eq!(
            e_io.kind,
            crate::browser::ErrorKind::Unreachable,
            "{e_io:?}"
        );
        assert!(e_io.message.contains("sftp session init"), "{e_io:?}");

        let e_sub_disc = classify_subsystem_err(russh::Error::Disconnect);
        assert_eq!(
            e_sub_disc.kind,
            crate::browser::ErrorKind::Unreachable,
            "{e_sub_disc:?}"
        );
        let e_sub_ref = classify_subsystem_err(russh::Error::RequestDenied);
        assert_eq!(
            e_sub_ref.kind,
            crate::browser::ErrorKind::Denied,
            "{e_sub_ref:?}"
        );
    }

    /// Holistic U3 (#20): `RusshWriter` pipelines `RawSftpSession::write`
    /// packets and drains write acknowledgements on `flush()` WITHOUT calling
    /// `fsync@openssh.com` per chunk, reserving optional `fsync` strictly for
    /// `close()`.
    #[tokio::test]
    async fn holistic_u3_f20_russh_writer_pipelines_without_per_chunk_fsync() {
        use russh_sftp::protocol::{Handle, Packet, Status, StatusCode, Version};
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct WriteTrackingServer {
            writes: Arc<AtomicUsize>,
            fsyncs: Arc<AtomicUsize>,
            closes: Arc<AtomicUsize>,
            written_bytes: Arc<Mutex<Vec<u8>>>,
        }

        impl russh_sftp::server::Handler for WriteTrackingServer {
            type Error = StatusCode;
            fn unimplemented(&self) -> Self::Error {
                StatusCode::OpUnsupported
            }
            async fn init(
                &mut self,
                version: u32,
                _extensions: std::collections::HashMap<String, String>,
            ) -> Result<Version, Self::Error> {
                let mut exts = std::collections::HashMap::new();
                exts.insert("fsync@openssh.com".to_string(), "1".to_string());
                Ok(Version {
                    version,
                    extensions: exts,
                })
            }
            async fn open(
                &mut self,
                id: u32,
                _filename: String,
                _pflags: OpenFlags,
                _attrs: FileAttributes,
            ) -> Result<Handle, Self::Error> {
                Ok(Handle {
                    id,
                    handle: "file-1".into(),
                })
            }
            async fn write(
                &mut self,
                id: u32,
                _handle: String,
                offset: u64,
                data: Vec<u8>,
            ) -> Result<Status, Self::Error> {
                self.writes.fetch_add(1, Ordering::SeqCst);
                let mut buf = self.written_bytes.lock().unwrap();
                let end = offset as usize + data.len();
                if buf.len() < end {
                    buf.resize(end, 0);
                }
                buf[offset as usize..end].copy_from_slice(&data);
                Ok(Status {
                    id,
                    status_code: StatusCode::Ok,
                    error_message: String::new(),
                    language_tag: String::new(),
                })
            }
            async fn extended(
                &mut self,
                id: u32,
                request: String,
                _data: Vec<u8>,
            ) -> Result<Packet, Self::Error> {
                if request == "fsync@openssh.com" {
                    self.fsyncs.fetch_add(1, Ordering::SeqCst);
                    return Ok(Packet::Status(Status {
                        id,
                        status_code: StatusCode::Ok,
                        error_message: String::new(),
                        language_tag: String::new(),
                    }));
                }
                Err(StatusCode::OpUnsupported)
            }
            async fn close(&mut self, id: u32, _handle: String) -> Result<Status, Self::Error> {
                self.closes.fetch_add(1, Ordering::SeqCst);
                Ok(Status {
                    id,
                    status_code: StatusCode::Ok,
                    error_message: String::new(),
                    language_tag: String::new(),
                })
            }
        }

        let writes = Arc::new(AtomicUsize::new(0));
        let fsyncs = Arc::new(AtomicUsize::new(0));
        let closes = Arc::new(AtomicUsize::new(0));
        let written_bytes = Arc::new(Mutex::new(Vec::new()));
        let (client_io, server_io) = tokio::io::duplex(256 * 1024);
        let server_task = tokio::spawn(russh_sftp::server::run(
            server_io,
            WriteTrackingServer {
                writes: Arc::clone(&writes),
                fsyncs: Arc::clone(&fsyncs),
                closes: Arc::clone(&closes),
                written_bytes: Arc::clone(&written_bytes),
            },
        ));
        let raw = Arc::new(RawSftpSession::new(client_io));
        raw.init().await.unwrap();
        let opened = raw
            .open(
                "/staged.bin",
                OpenFlags::CREATE | OpenFlags::EXCLUDE | OpenFlags::WRITE,
                FileAttributes::default(),
            )
            .await
            .unwrap();
        let mut writer = Box::new(RusshWriter::new(Arc::clone(&raw), opened.handle, true));
        let mut expected = Vec::new();
        for chunk_idx in 0u8..3 {
            let chunk = vec![chunk_idx.wrapping_add(1); 256 * 1024];
            expected.extend_from_slice(&chunk);
            writer.write_all(&chunk).await.unwrap();
            writer.flush().await.unwrap();
            assert_eq!(
                fsyncs.load(Ordering::SeqCst),
                0,
                "flush() must drain write ACKs without calling per-chunk fsync"
            );
        }
        // Every byte must already be acknowledged before close().
        assert_eq!(*written_bytes.lock().unwrap(), expected);
        assert!(
            writes.load(Ordering::SeqCst) >= 24,
            "768 KiB in 32 KiB pipelined writes must produce >= 24 write packets"
        );
        writer.close().await.unwrap();
        assert_eq!(
            fsyncs.load(Ordering::SeqCst),
            1,
            "optional fsync is reserved strictly for close()"
        );
        assert_eq!(closes.load(Ordering::SeqCst), 1);
        drop(raw);
        let _ = server_task.await;
    }

    /// Bug #1: `RusshTransport::symlink(target, path)` MUST serialize
    /// `(target, path)` on the wire per OpenSSH PROTOCOL §4.1 & Tailscale SSH.
    #[tokio::test]
    async fn bug1_symlink_sends_openssh_wire_order() {
        let (port, key, dir, recorded) = loop_setup_ext(HashMap::new(), None).await;
        let t = connect_loop(port, key, dir.clone()).await;
        t.symlink("target-rel/file.txt", "/staged/my-link")
            .await
            .expect("symlink succeeds");
        let calls = recorded.symlinks.lock().unwrap().clone();
        assert_eq!(
            calls,
            vec![(
                "target-rel/file.txt".to_string(),
                "/staged/my-link".to_string()
            )],
            "OpenSSH wire order sends targetpath first, linkpath second"
        );
        Box::new(t).close().await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Bug #60: `RusshTransport::set_attrs` mirrors `mtime` into `atime` so
    /// SFTP v3 `ACMODTIME` never resets remote `atime` to 1970-01-01, and
    /// clamps timestamps to `0..=u32::MAX` instead of wrapping.
    #[tokio::test]
    async fn bug60_set_attrs_preserves_atime_and_clamps_timestamps() {
        assert_eq!(clamp_sftp_time(-42), 0);
        assert_eq!(clamp_sftp_time(0), 0);
        assert_eq!(clamp_sftp_time(1_700_000_000), 1_700_000_000);
        assert_eq!(clamp_sftp_time(i64::from(u32::MAX) + 500), u32::MAX);

        let (port, key, dir, recorded) = loop_setup_ext(HashMap::new(), None).await;
        let t = connect_loop(port, key, dir.clone()).await;
        t.set_attrs("/a", Some(0o640), Some(1_700_000_000))
            .await
            .unwrap();
        t.set_attrs("/b", None, Some(i64::from(u32::MAX) + 999))
            .await
            .unwrap();
        t.set_attrs("/c", Some(0o600), None).await.unwrap();

        let calls = recorded.setstats.lock().unwrap().clone();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0].0, "/a");
        assert_eq!(calls[0].1.permissions, Some(0o640));
        assert_eq!(calls[0].1.mtime, Some(1_700_000_000));
        assert_eq!(
            calls[0].1.atime,
            Some(1_700_000_000),
            "atime must not be zeroed to Unix epoch"
        );

        assert_eq!(calls[1].0, "/b");
        assert_eq!(calls[1].1.mtime, Some(u32::MAX));
        assert_eq!(calls[1].1.atime, Some(u32::MAX));

        assert_eq!(calls[2].0, "/c");
        assert_eq!(calls[2].1.permissions, Some(0o600));
        assert_eq!(calls[2].1.mtime, None);
        assert_eq!(calls[2].1.atime, None);

        Box::new(t).close().await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Bug #10: `RusshTransport::open_exec` falls back to a dedicated
    /// exec-only SSH connection when a `MaxSessions=1` server rejects a second
    /// session channel while SFTP occupies slot #1, keeping SFTP alive.
    #[tokio::test]
    async fn bug10_open_exec_falls_back_on_max_sessions_1() {
        let (port, key, dir, recorded) =
            loop_setup_ext(one("s", Seq::EofThenStatus(0)), Some(1)).await;
        let t = connect_loop(port, key, dir.clone()).await;

        // First exec hits ChannelOpenFailure on primary connection -> falls
        // back to dedicated exec-only SSH connection and succeeds.
        let mut ch1 = t
            .open_exec("s")
            .await
            .expect("open_exec must succeed on MaxSessions=1 via dedicated SSH fallback");
        assert_eq!(drain(ch1.as_mut()).await, b"out");
        assert_eq!(ch1.wait_exit(Duration::from_secs(5)).await, Some(0));
        drop(ch1);

        // Second exec reuses the single_session fast-path and succeeds too.
        let mut ch2 = t
            .open_exec("s")
            .await
            .expect("second open_exec on MaxSessions=1 must also succeed");
        assert_eq!(drain(ch2.as_mut()).await, b"out");
        assert_eq!(ch2.wait_exit(Duration::from_secs(5)).await, Some(0));
        drop(ch2);

        // Primary SFTP channel stayed alive throughout.
        t.set_attrs("/still-alive", Some(0o644), None)
            .await
            .expect("primary SFTP session remains usable after exec fallback");
        assert_eq!(recorded.setstats.lock().unwrap().len(), 1);

        Box::new(t).close().await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Bug #9: Tailscale SSH check-mode URLs and tailnet policy refusal banners
    /// override generic fallback auth / RSA errors instead of being lost.
    #[tokio::test]
    async fn bug9_banner_refusal_overrides_auth_fallback_and_rsa_error() {
        use crate::browser::fake::{temp_root, FakeConfig, FakeServer};

        let key_dir = temp_root("bug9-rsa");
        let rsa_path = key_dir.join("id_rsa");
        std::fs::write(&rsa_path, tests::OPENSSH_FORMAT_RSA_TEST_KEY).unwrap();

        // 1. Check-mode URL banner must win even with an RSA key file present.
        let mut cfg = FakeConfig::tailscale(temp_root("bug9-check"));
        cfg.reject_all_auth = true;
        cfg.auth_banner = Some(
            "To authenticate, visit https://login.tailscale.com/a/check-xyz (check mode)".into(),
        );
        let srv = FakeServer::start(cfg).await;
        let trust = temp_root("bug9-trust-1");
        let err = srv
            .try_connect(&trust, "alice", std::slice::from_ref(&rsa_path), vec![])
            .await
            .expect_err("check-mode banner must fail auth");
        assert_eq!(err.kind, ErrorKind::Auth, "{err:?}");
        assert!(
            err.message
                .contains("https://login.tailscale.com/a/check-xyz"),
            "check-mode URL must surface in error message: {err:?}"
        );
        let _ = std::fs::remove_dir_all(&trust);

        // 2. Tailnet policy refusal banner must surface verbatim.
        let mut cfg2 = FakeConfig::tailscale(temp_root("bug9-policy"));
        cfg2.reject_all_auth = true;
        cfg2.auth_banner = Some("tailnet policy does not permit ssh access".into());
        let srv2 = FakeServer::start(cfg2).await;
        let trust2 = temp_root("bug9-trust-2");
        let err2 = srv2
            .try_connect(&trust2, "alice", &[rsa_path], vec![])
            .await
            .expect_err("policy refusal banner must fail auth");
        assert_eq!(err2.kind, ErrorKind::Auth, "{err2:?}");
        assert!(
            err2.message.contains("tailnet policy does not permit"),
            "policy refusal must surface in error message: {err2:?}"
        );
        let _ = std::fs::remove_dir_all(&trust2);
        let _ = std::fs::remove_dir_all(&key_dir);
    }

    /// Bug #33: an unused `id_rsa` alongside a tried Ed25519 key or ssh-agent
    /// identity must classify as `ErrorKind::Auth` (keeping "Change user"
    /// visible), while RSA-only credentials still report `ErrorKind::Unsupported`.
    #[tokio::test]
    async fn bug33_unused_rsa_key_with_tried_key_returns_auth_not_unsupported() {
        use crate::browser::fake::{temp_root, write_temp_key, FakeConfig, FakeServer};

        // Pure decision coverage (immune to ambient SSH_AUTH_SOCK).
        let rsa_only = classify_exhausted_auth("u", "h", false, false, &["id_rsa".into()]);
        assert_eq!(rsa_only.kind, ErrorKind::Unsupported);
        let ed_and_rsa = classify_exhausted_auth("u", "h", true, false, &["id_rsa".into()]);
        assert_eq!(ed_and_rsa.kind, ErrorKind::Auth);
        let agent_and_rsa = classify_exhausted_auth("u", "h", false, true, &["id_rsa".into()]);
        assert_eq!(agent_and_rsa.kind, ErrorKind::Auth);

        // End-to-end against OpenSSH FakeServer rejecting all auth with both
        // an explicit Ed25519 fixture key and an unused RSA key file.
        let mut cfg = FakeConfig::openssh(temp_root("bug33-ossh"));
        cfg.reject_all_auth = true;
        let srv = FakeServer::start(cfg).await;
        let trust = temp_root("bug33-trust");
        let (ed_key, _ed_guard) = write_temp_key("bug33-ed");
        let rsa_dir = temp_root("bug33-rsa-dir");
        let rsa_key = rsa_dir.join("id_rsa");
        std::fs::write(&rsa_key, tests::OPENSSH_FORMAT_RSA_TEST_KEY).unwrap();

        let err = srv
            .try_connect(&trust, "wronguser", &[ed_key, rsa_key], vec![])
            .await
            .expect_err("rejected auth must fail");
        assert_eq!(
            err.kind,
            ErrorKind::Auth,
            "tried Ed25519 + unused RSA must classify as Auth so Change user stays visible: {err:?}"
        );
        let _ = std::fs::remove_dir_all(&trust);
        let _ = std::fs::remove_dir_all(&rsa_dir);
    }

    /// Phase 1: `SshExecChannel` continuously drains stdout/stderr in a
    /// background task while the caller streams large stdin payloads, so >100
    /// concurrent incoming packets never deadlock russh's single session loop.
    #[tokio::test]
    async fn ssh_exec_channel_concurrent_stdout_stderr_and_stdin_never_deadlocks() {
        let stdout_packets = 250usize;
        let stderr_packets = 250usize;
        let (port, key, dir) = loop_setup(one(
            "chatty",
            Seq::ChattyBidirectional {
                stdout_packets,
                stderr_packets,
            },
        ))
        .await;
        let t = connect_loop(port, key, dir.clone()).await;

        let run = tokio::time::timeout(Duration::from_secs(10), async {
            let mut ch = t.open_exec("chatty").await.expect("open_exec");
            // Stream 512 KiB of stdin BEFORE calling `read()` once, while the
            // server is concurrently blasting 500 stdout+stderr packets back.
            let payload = vec![0x5Au8; 16 * 1024];
            let mut total_written = 0usize;
            for _ in 0..32 {
                ch.write_all(&payload).await.expect("write_all");
                total_written += payload.len();
            }
            let out = drain(ch.as_mut()).await;
            let exit = ch.wait_exit(Duration::from_secs(5)).await;
            let stderr = ch.stderr_tail();
            (total_written, out, exit, stderr)
        })
        .await
        .expect("concurrent bidirectional exec must never deadlock");

        let (total_written, out, exit, stderr) = run;
        let text = String::from_utf8(out).expect("utf8 stdout");
        assert_eq!(exit, Some(0));
        assert!(text.contains("P:0000\n"), "first stdout packet preserved");
        assert!(text.contains("P:0249\n"), "last stdout packet preserved");
        assert!(
            text.contains(&format!("STDIN:{total_written}\n")),
            "server received all {total_written} stdin bytes: {text:?}"
        );
        assert!(
            stderr.contains("E:0000\n"),
            "stderr captured concurrently: {stderr:?}"
        );

        Box::new(t).close().await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
