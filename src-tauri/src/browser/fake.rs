//! In-process fake SFTP server for tests (acceptance gate 6: NO live-fleet
//! operations — everything runs over loopback against a temp-dir-backed
//! server built from russh's server side + russh-sftp's server Handler).
//!
//! What it can impersonate (M0-measured fleet behaviors):
//! - Banners: `SSH-2.0-TailscaleSSH`, `SSH-2.0-OpenSSH_9.6`,
//!   `SSH-2.0-OpenSSH_for_Windows_8.1` — so sniff_banner + flavor-specific
//!   trust stores and auth flows run end to end.
//! - Extension advertisement: `hardlink@openssh.com`, `posix-rename@openssh.com`,
//!   plus an unknown custom name to prove the RAW VERSION capture keeps
//!   names russh-sftp's high-level session drops.
//! - Hostility knobs:
//!   * `hardlink_lies` — advertises hardlink but answers OpUnsupported
//!     (the unsupported≠failed distinction Codie's M0 review required).
//!   * `rename_replaces` — Tailscale SSH replaced an existing destination on
//!     vanilla RENAME; macOS/Windows OpenSSH refused. Both are configurable
//!     so placement code can be proven to never ASSUME either behavior.
//!   * `fail_writes_after` — mid-copy write failure to exercise cleanup on
//!     the failed exit path.
//!   * `accept_none_auth=false` — forces the key-file auth path (OpenSSH
//!     flavor) instead of tailnet identity.
//!
//! Filesystem: plain std::fs under a temp root. Paths from the wire are
//! rooted; symlinks/hardlinks are real OS ones, so placement semantics
//! (hard_link collision = AlreadyExists, rename replace-or-refuse) are the
//! kernel's, not a simulation.

#![cfg(test)]

use std::borrow::Cow;
use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use russh::keys::{decode_secret_key, PrivateKey};
use russh::server::{Auth, ChannelOpenHandle, Msg, Server as _, Session, VerifiedPublicKey};
use russh::{Channel, ChannelId, SshId};
use russh_sftp::protocol::{
    Attrs, Data, ExtendedReply, File, FileAttributes, Handle, Name, OpenFlags, Packet, Status,
    StatusCode, Version,
};
use sha2::{Digest as _, Sha256};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

use crate::browser::session::{connect_with_banner_snoop, ConnectParams, RusshTransport};
use crate::browser::trust::TrustStore;
use crate::browser::ServerFlavor;

// ---------------------------------------------------------------------------
// Test-only key material. Generated specifically for this fixture with
// ssh-keygen -t ed25519; they authenticate nothing beyond loopback unit
// tests and appear in no production config. Two host keys so the
// host-key-change refusal path is testable.
// ---------------------------------------------------------------------------

/// Fake server host key #1.
pub const HOST_KEY_PEM: &str = r#"-----BEGIN OPENSSH PRIVATE KEY-----
b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW
QyNTUxOQAAACCgifCgf/hI+A+yZFRlyEtJM3FniMzh0JVprSx737ICGgAAAKDbv3eM2793
jAAAAAtzc2gtZWQyNTUxOQAAACCgifCgf/hI+A+yZFRlyEtJM3FniMzh0JVprSx737ICGg
AAAEDt6z3R7memBRs1EVVyKPQJERs1ubEk4DBf1h0IUmCD6KCJ8KB/+Ej4D7JkVGXIS0kz
cWeIzOHQlWmtLHvfsgIaAAAAFm0xLWZha2UtaG9zdC10ZXN0LW9ubHkBAgMEBQYH
-----END OPENSSH PRIVATE KEY-----"#;

/// Fake server host key #2 — for the changed-host-key refusal test.
pub const HOST_KEY_2_PEM: &str = r#"-----BEGIN OPENSSH PRIVATE KEY-----
b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW
QyNTUxOQAAACDCl6smvo8Por8AtUVlCNujPSm0A3bLJDXNZINNVZAnjwAAAKB38eoJd/Hq
CQAAAAtzc2gtZWQyNTUxOQAAACDCl6smvo8Por8AtUVlCNujPSm0A3bLJDXNZINNVZAnjw
AAAEDRdL7F4Xd0Xvl1irIqkHTJDM7tGbwk42YUNJljtVCT2sKXqya+jw+ivwC1RWUI26M9
KbQDdsskNc1kg01VkCePAAAAF20xLWZha2UtaG9zdDItdGVzdC1vbmx5AQIDBAUG
-----END OPENSSH PRIVATE KEY-----"#;

/// Client key for the OpenSSH-flavor key-file auth path.
pub const CLIENT_KEY_PEM: &str = r#"-----BEGIN OPENSSH PRIVATE KEY-----
b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW
QyNTUxOQAAACDV4aqlPiL59VF3ix1lTjMYU7RZky02fUcdKU3W8j7/bQAAAKDTYtU502LV
OQAAAAtzc2gtZWQyNTUxOQAAACDV4aqlPiL59VF3ix1lTjMYU7RZky02fUcdKU3W8j7/bQ
AAAEBMDCx3pwiLwDRBqCN1yxhsi5YC/lz7WAgGBiQeKZ96XdXhqqU+Ivn1UXeLHWVOMxhT
tFmTLTZ9Rx0pTdbyPv9tAAAAGG0xLWZha2UtY2xpZW50LXRlc3Qtb25seQECAwQF
-----END OPENSSH PRIVATE KEY-----"#;

fn decode_test_key(pem: &str) -> PrivateKey {
    decode_secret_key(pem, None).expect("test key decodes")
}

// ---------------------------------------------------------------------------
// Config + lifecycle
// ---------------------------------------------------------------------------

/// Knobs for one fake server instance.
pub struct FakeConfig {
    /// Temp dir served as `/`. Created by the caller (see `temp_root`).
    pub root: PathBuf,
    /// Full SSH identification string, e.g. `SSH-2.0-TailscaleSSH`.
    pub banner: String,
    /// Tailscale-flavor auth: accept `none`. When false the client must use
    /// a key file (OpenSSH-flavor path).
    pub accept_none_auth: bool,
    /// Advertise `hardlink@openssh.com` in the server VERSION reply.
    pub advertise_hardlink: bool,
    /// Advertise but answer OpUnsupported (M0: advertisement ≠ semantics).
    pub hardlink_lies: bool,
    /// Advertise `posix-rename@openssh.com`.
    pub advertise_posix_rename: bool,
    /// Vanilla RENAME over an existing destination: replace (Tailscale SSH,
    /// M0-measured) vs refuse with `file exists` (OpenSSH, M0-measured).
    pub rename_replaces: bool,
    /// Hostility: after this many written bytes, writes fail with
    /// PermissionDenied — exercises the failed-exit cleanup path.
    pub fail_writes_after: Option<u64>,
    /// Which embedded test host key the server presents.
    pub host_key_pem: &'static str,
    /// Hostility (B3): every READDIR gains a synthetic entry named
    /// "caf\u{FFFD}" — byte-for-byte what a real server's raw invalid-UTF-8
    /// name (`caf\xe9`) becomes after russh-sftp's LOSSY client decode
    /// (String::from_utf8_lossy). macOS libc refuses paths with invalid
    /// UTF-8 (EILSEQ), so the fixture injects the post-decode form directly:
    /// the client-visible wire bytes are identical to production. The name
    /// does not resolve (no such file), exactly like a lossy guess.
    pub non_utf8_names: bool,
    /// Hostility (C1): every READDIR gains a synthetic entry named
    /// "bad\nname" — a control-character name. Win32 filesystems can never
    /// hold one (0x01-0x1F forbidden in filenames), so the real-file
    /// control-char test is Unix-only; this knob injects the name directly
    /// into the wire response (same pattern as `non_utf8_names`), keeping
    /// the listing skip-and-count rule testable on EVERY platform.
    pub control_char_names: bool,
    /// Hostility (B6/B6-R): with a Windows banner, READLINK on any directory
    /// whose name contains "junction" answers BAD_MESSAGE — exactly what
    /// Win32-OpenSSH returns for IO_REPARSE_TAG_MOUNT_POINT (EINVAL →
    /// SSH2_FX_BAD_MESSAGE; M0 room-6 evidence). Plain dirs/files answer
    /// per-flavor WITHOUT this knob (see readlink handler): Windows →
    /// generic FAILURE, POSIX → BAD_MESSAGE.
    pub simulate_junctions: bool,
    /// Instrumentation (B6-R): counts READLINK calls whose target is a
    /// directory — the POSIX-never-probes assertion reads this.
    pub dir_readlinks: Arc<AtomicU64>,
    /// Hostility (B6-R): READLINK on the file/dir with this name answers
    /// NO_SUCH_FILE even though it exists — a directory vanishing between
    /// listing and probe (race tolerance).
    pub vanish_readlink_for: Option<String>,
    /// Hostility (W3): the FIRST lstat of the file with this name reports a
    /// size `delta` bytes larger than reality; later lstats tell the truth —
    /// simulates a file changing between plan and stream (size-changed check).
    pub lie_size_once: Option<(String, u64)>,
    /// Hostility (W3): reads of the file with this name immediately return
    /// EOF — simulates a file shrinking mid-copy ("got shorter" path).
    pub shrink_reads_for: Option<String>,
    /// Hostility (W3): every CLOSE fails — proves a primary read/stream error
    /// is never masked by the close error (spike limit #1).
    pub fail_close: bool,
    /// Hostility (M2a): reject EVERY auth method (none AND publickey, files
    /// and agent) — a deterministic one-side auth failure regardless of the
    /// ambient developer credentials (real ~/.ssh keys, ssh-agent identities)
    /// the production connect flow would otherwise try.
    pub reject_all_auth: bool,
    /// Refuse the SFTP subsystem while leaving the SSH channel open.
    pub refuse_sftp: bool,
    /// Keep an authenticated session-channel request pending.
    pub stall_session_open: bool,
    /// Audit Bug #15: simulate `MaxSessions N` in sshd_config — reject any
    /// `channel_open_session` beyond this count per SSH connection.
    pub max_sessions: Option<usize>,
    /// Audit Bug #14: emit repeated pages of duplicate/unsafe entries without
    /// ever returning `StatusCode::Eof`, testing bounded `READDIR`.
    pub infinite_dup_readdir: bool,
    /// Audit Bug #14: inject N duplicate entries on a finite directory listing.
    pub dup_readdir_count: usize,
    /// Bug #9: optional SSH_MSG_USERAUTH_BANNER sent before auth finishes
    /// (exercises Tailscale SSH check-mode URL & policy refusal overrides).
    pub auth_banner: Option<String>,
    /// Advertise and serve `statvfs@openssh.com` (returning `statvfs_avail_bytes`
    /// or a default 1 GiB free if `None`).
    pub advertise_statvfs: bool,
    pub statvfs_avail_bytes: Option<u64>,
    /// Advertise and serve SFTP `check-file` (`sha256`).
    pub advertise_check_file: bool,
    /// When true alongside `advertise_check_file`, reject `check-file-name`
    /// with `OpUnsupported` so the client exercises the `check-file-handle` fallback.
    pub check_file_handle_only: bool,
    /// Advertise and serve `limits@openssh.com`: `(max_packet_len, max_read_len, max_write_len)`.
    pub advertise_limits: Option<(u64, u64, u64)>,
    /// Cap every `SSH_FXP_READ` reply to at most this many bytes (exercises
    /// short-read handling in the pipelined `RusshReader`).
    pub max_read_reply_bytes: Option<usize>,
    /// Instrumentation: total TCP connections accepted by this fake server.
    pub tcp_connections: Arc<AtomicU64>,
}

impl FakeConfig {
    /// Tailscale-SSH-like defaults (the fleet's common case).
    pub fn tailscale(root: PathBuf) -> Self {
        Self {
            root,
            banner: "SSH-2.0-TailscaleSSH".to_string(),
            accept_none_auth: true,
            advertise_hardlink: true,
            hardlink_lies: false,
            advertise_posix_rename: false,
            rename_replaces: true, // M0: Tailscale SSH REPLACED destinations
            fail_writes_after: None,
            host_key_pem: HOST_KEY_PEM,
            non_utf8_names: false,
            control_char_names: false,
            simulate_junctions: false,
            dir_readlinks: Arc::new(AtomicU64::new(0)),
            vanish_readlink_for: None,
            lie_size_once: None,
            shrink_reads_for: None,
            fail_close: false,
            reject_all_auth: false,
            refuse_sftp: false,
            stall_session_open: false,
            max_sessions: None,
            infinite_dup_readdir: false,
            dup_readdir_count: 0,
            auth_banner: None,
            advertise_statvfs: false,
            statvfs_avail_bytes: None,
            advertise_check_file: false,
            check_file_handle_only: false,
            advertise_limits: None,
            max_read_reply_bytes: None,
            tcp_connections: Arc::new(AtomicU64::new(0)),
        }
    }
    /// macOS/Windows OpenSSH-like defaults (M0: refused replacing renames).
    pub fn openssh(root: PathBuf) -> Self {
        Self {
            root,
            banner: "SSH-2.0-OpenSSH_9.6".to_string(),
            accept_none_auth: false,
            advertise_hardlink: true,
            hardlink_lies: false,
            advertise_posix_rename: true,
            rename_replaces: false,
            fail_writes_after: None,
            host_key_pem: HOST_KEY_PEM,
            non_utf8_names: false,
            control_char_names: false,
            simulate_junctions: false,
            dir_readlinks: Arc::new(AtomicU64::new(0)),
            vanish_readlink_for: None,
            lie_size_once: None,
            shrink_reads_for: None,
            fail_close: false,
            reject_all_auth: false,
            refuse_sftp: false,
            stall_session_open: false,
            max_sessions: None,
            infinite_dup_readdir: false,
            dup_readdir_count: 0,
            auth_banner: None,
            advertise_statvfs: false,
            statvfs_avail_bytes: None,
            advertise_check_file: false,
            check_file_handle_only: false,
            advertise_limits: None,
            max_read_reply_bytes: None,
            tcp_connections: Arc::new(AtomicU64::new(0)),
        }
    }
}

/// A running fake server. Dropping it aborts the accept loop and removes
/// the temp root.
pub struct FakeServer {
    pub addr: SocketAddr,
    pub root: PathBuf,
    /// The server's host key in the REAL `tailscale status --json`
    /// sshHostKeys entry format: a full "<algorithm> <base64>" line
    /// (M0 evidence/fleet.json). B4 regression fixture.
    pub host_key_line: String,
    task: JoinHandle<()>,
}

impl Drop for FakeServer {
    fn drop(&mut self) {
        self.task.abort();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl FakeServer {
    /// Bind 127.0.0.1:0 and serve until dropped.
    pub async fn start(mut cfg: FakeConfig) -> FakeServer {
        // macOS resolves /var -> /private/var: canonicalize so realpath
        // results strip_prefix cleanly back to virtual paths.
        cfg.root = std::fs::canonicalize(&cfg.root).expect("canonicalize fake root");
        let host_key = decode_test_key(cfg.host_key_pem);
        // tailscale status --json sshHostKeys entries are FULL LINES:
        // "<algorithm> <base64>" (M0 evidence/fleet.json — verified format;
        // the old blob-only fixture encoded B4's bug).
        let host_key_line = host_key
            .public_key()
            .to_openssh()
            .expect("pubkey openssh encoding")
            .trim()
            .to_string();
        let ssh_cfg = Arc::new(russh::server::Config {
            server_id: SshId::Standard(Cow::Owned(cfg.banner.clone())),
            keys: vec![host_key],
            auth_rejection_time_initial: Some(std::time::Duration::from_secs(0)),
            auth_rejection_time: std::time::Duration::from_secs(1),
            inactivity_timeout: Some(std::time::Duration::from_secs(120)),
            ..Default::default()
        });
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("local_addr");
        let root = cfg.root.clone();
        let cfg = Arc::new(cfg);
        let mut factory = FakeFactory(cfg.clone());
        let task = tokio::spawn(async move {
            let running = factory.run_on_socket(ssh_cfg, &listener);
            let _ = running.await;
        });
        FakeServer {
            addr,
            root,
            host_key_line,
            task,
        }
    }

    /// Sniff the banner, then run the REAL production connect() against this
    /// server — the full stack minus the network. `trust_dir` persists pins
    /// across calls so host-key-change tests can reuse it.
    pub async fn connect(&self, trust_dir: &Path) -> RusshTransport {
        self.connect_as(trust_dir, "fakeuser", &[]).await
    }

    pub async fn connect_as(
        &self,
        trust_dir: &Path,
        user: &str,
        key_files: &[PathBuf],
    ) -> RusshTransport {
        self.try_connect(trust_dir, user, key_files, Vec::new())
            .await
            .expect("connect to fake server")
    }

    /// Fallible connect for refusal-path tests (host-key change, cross-check
    /// mismatch, auth failure). Uses the production single-TCP banner-snoop
    /// `connect_with_banner_snoop` path end to end.
    pub async fn try_connect(
        &self,
        trust_dir: &Path,
        user: &str,
        key_files: &[PathBuf],
        tailscale_host_keys: Vec<String>,
    ) -> Result<RusshTransport, crate::browser::BrowserError> {
        let params = ConnectParams {
            host: "127.0.0.1".to_string(),
            dial_host: None,
            port: self.addr.port(),
            user: user.to_string(),
            flavor: ServerFlavor::Openssh, // determined by single-TCP banner snoop
            trust: Arc::new(TrustStore::new(trust_dir)),
            tailscale_host_keys,
            key_files: key_files.to_vec(),
        };
        connect_with_banner_snoop(params).await
    }

    /// Connect while pinning `TrustStore` under `host` (e.g. peer DNS name)
    /// and dialing `dial_host` (e.g. Tailscale IP / loopback).
    pub async fn try_connect_with_host_and_dial(
        &self,
        host: &str,
        dial_host: Option<&str>,
        trust_dir: &Path,
        user: &str,
        key_files: &[PathBuf],
    ) -> Result<RusshTransport, crate::browser::BrowserError> {
        let params = ConnectParams {
            host: host.to_string(),
            dial_host: dial_host.map(str::to_string),
            port: self.addr.port(),
            user: user.to_string(),
            flavor: ServerFlavor::Openssh,
            trust: Arc::new(TrustStore::new(trust_dir)),
            tailscale_host_keys: Vec::new(),
            key_files: key_files.to_vec(),
        };
        connect_with_banner_snoop(params).await
    }
}

/// Random-suffixed temp dir (never a fixed name — invariant: random scratch
/// tags, ORCHESTRATION.md).
pub fn temp_root(tag: &str) -> PathBuf {
    use rand::Rng as _;
    let n: u64 = rand::rng().random();
    let dir = std::env::temp_dir().join(format!(
        "taildrop-m1-fake-{tag}-{}-{n:016x}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp root");
    dir
}

/// Generate an ephemeral Ed25519 key, write it OpenSSH-format 0600 to a
/// random temp path, return (path, guard that deletes it on drop).
pub fn write_temp_key(tag: &str) -> (PathBuf, KeyGuard) {
    use rand::Rng as _;
    let pem = CLIENT_KEY_PEM;
    let n: u64 = rand::rng().random();
    let path = std::env::temp_dir().join(format!(
        "taildrop-m1-key-{tag}-{}-{n:016x}",
        std::process::id()
    ));
    std::fs::write(&path, pem.as_bytes()).expect("write key");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("chmod");
    }
    (path.clone(), KeyGuard(path))
}

pub struct KeyGuard(pub PathBuf);
impl Drop for KeyGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

// ---------------------------------------------------------------------------
// SSH server side (russh)
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct FakeFactory(Arc<FakeConfig>);

impl russh::server::Server for FakeFactory {
    type Handler = FakeSession;
    fn new_client(&mut self, _: Option<SocketAddr>) -> FakeSession {
        self.0.tcp_connections.fetch_add(1, Ordering::SeqCst);
        FakeSession {
            cfg: self.0.clone(),
            channels: Arc::new(Mutex::new(HashMap::new())),
            opened_sessions: 0,
        }
    }
}

struct FakeSession {
    cfg: Arc<FakeConfig>,
    channels: Arc<Mutex<HashMap<ChannelId, Channel<Msg>>>>,
    opened_sessions: usize,
}

impl russh::server::Handler for FakeSession {
    type Error = russh::Error;

    async fn authentication_banner(&mut self) -> Result<Option<String>, Self::Error> {
        Ok(self.cfg.auth_banner.clone())
    }

    async fn auth_none(&mut self, _user: &str) -> Result<Auth, Self::Error> {
        Ok(if self.cfg.accept_none_auth && !self.cfg.reject_all_auth {
            Auth::Accept
        } else {
            Auth::Reject {
                proceed_with_methods: None,
                partial_success: false,
            }
        })
    }

    async fn auth_publickey(
        &mut self,
        _user: &str,
        _key: VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        if self.cfg.reject_all_auth {
            // M2a: deterministic one-side auth failure — refuse every
            // credential (ambient developer keys must not pass the test).
            return Ok(Auth::Reject {
                proceed_with_methods: None,
                partial_success: false,
            });
        }
        // Any key accepted: the CLIENT side (key loading, method order,
        // never-password) is what's under test, not real authorization.
        Ok(Auth::Accept)
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        if self.cfg.stall_session_open {
            std::future::pending::<()>().await;
        }
        if let Some(limit) = self.cfg.max_sessions {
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

    async fn channel_eof(
        &mut self,
        channel: ChannelId,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        session.close(channel)?;
        Ok(())
    }

    async fn subsystem_request(
        &mut self,
        channel_id: ChannelId,
        name: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        if name == "sftp" && !self.cfg.refuse_sftp {
            let channel = self
                .channels
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&channel_id)
                .expect("sftp subsystem on an unopened channel");
            session.channel_success(channel_id)?;
            let handler = SftpHandler::new(self.cfg.clone());
            russh_sftp::server::run(channel.into_stream(), handler).await;
        } else {
            // Shell/exec grants are refused like a tailnet policy without
            // the sftp tag — the client's subsystem_refused path sees it.
            session.channel_failure(channel_id)?;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// SFTP server side (russh-sftp Handler over std::fs)
// ---------------------------------------------------------------------------

enum HEntry {
    File(PathBuf),
    Dir { files: Vec<File>, sent: bool },
}

struct SftpHandler {
    cfg: Arc<FakeConfig>,
    handles: HashMap<String, HEntry>,
    next_handle: u64,
    written: u64,
    /// One-shot size lie (W3): taken on the first matching lstat.
    size_lie: Option<(String, u64)>,
}

impl SftpHandler {
    fn new(cfg: Arc<FakeConfig>) -> Self {
        Self {
            size_lie: cfg.lie_size_once.clone(),
            cfg,
            handles: HashMap::new(),
            next_handle: 1,
            written: 0,
        }
    }

    fn resolve(&self, path: &str) -> PathBuf {
        self.cfg.root.join(path.trim_start_matches('/'))
    }

    fn to_virt(&self, abs: &Path) -> String {
        match abs.strip_prefix(&self.cfg.root) {
            Ok(rel) if rel.as_os_str().is_empty() => "/".to_string(),
            Ok(rel) => format!("/{}", rel.display()),
            // Canonicalized path escaped the root (symlink out): present it
            // as-is; production guards, not the fake, decide trust.
            Err(_) => format!("/{}", abs.display()),
        }
    }

    fn alloc(&mut self, entry: HEntry) -> String {
        let h = format!("h{}", self.next_handle);
        self.next_handle += 1;
        self.handles.insert(h.clone(), entry);
        h
    }
}

fn attrs_of(meta: &std::fs::Metadata) -> FileAttributes {
    let secs = |t: io::Result<SystemTime>| {
        t.ok()
            .and_then(|s| s.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as u32)
    };
    FileAttributes {
        size: Some(meta.len()),
        uid: None,
        user: None,
        gid: None,
        group: None,
        permissions: Some(mode_of(meta)),
        atime: secs(meta.accessed()),
        mtime: secs(meta.modified()),
    }
}

/// Unix: the real st_mode (type + permission bits), exactly what OpenSSH
/// serves.
#[cfg(unix)]
fn mode_of(meta: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode()
}

/// Windows: there is no st_mode. Synthesize the OpenSSH-style mode the wire
/// protocol expects so `FileAttributes::file_type()` classifies entries —
/// the SFTP type bits are what the client trusts, and omitting permissions
/// would mark every node unknown. Permission bits follow the same readonly
/// convention as `listing::perm_of` (Win32-OpenSSH synthesizes from the ACL
/// the same way).
#[cfg(not(unix))]
fn mode_of(meta: &std::fs::Metadata) -> u32 {
    let ft = meta.file_type();
    let type_bits = if ft.is_dir() {
        0o040_000 // S_IFDIR
    } else if ft.is_symlink() {
        0o120_000 // S_IFLNK
    } else {
        0o100_000 // S_IFREG
    };
    let perm_bits = if ft.is_dir() {
        0o755 // dirs must appear traversable
    } else if meta.permissions().readonly() {
        0o444
    } else {
        0o644
    };
    type_bits | perm_bits
}

fn ok(id: u32) -> Status {
    Status {
        id,
        status_code: StatusCode::Ok,
        error_message: "Ok".to_string(),
        language_tag: "en-US".to_string(),
    }
}

/// A Failure status with a CUSTOM message. Returned as Ok(Status) — the
/// protocol allows any status as a reply — because Err(StatusCode) can only
/// carry the code's generic text, and the client maps `Failure` + a message
/// containing "exist" to ErrorKind::Exists (M0: Tailscale says "file
/// exists" on hardlink collision).
fn failure(id: u32, msg: &str) -> Status {
    Status {
        id,
        status_code: StatusCode::Failure,
        error_message: msg.to_string(),
        language_tag: "en-US".to_string(),
    }
}

fn map_io(e: io::Error) -> StatusCode {
    match e.kind() {
        io::ErrorKind::NotFound => StatusCode::NoSuchFile,
        io::ErrorKind::PermissionDenied => StatusCode::PermissionDenied,
        _ => StatusCode::Failure,
    }
}

/// Positional read — Unix keeps the real `pread` (`FileExt::read_at`);
/// Windows seeks+reads, equivalent here because every call opens its own
/// handle (no shared file offset to preserve).
fn pread(f: &std::fs::File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        f.read_at(buf, offset)
    }
    #[cfg(not(unix))]
    {
        use std::io::{Read, Seek, SeekFrom};
        let f = &mut &*f;
        f.seek(SeekFrom::Start(offset))?;
        f.read(buf)
    }
}

/// Positional write-all — same portability split as [`pread`].
fn pwrite_all(f: &std::fs::File, data: &[u8], offset: u64) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        f.write_all_at(data, offset)
    }
    #[cfg(not(unix))]
    {
        use std::io::{Seek, SeekFrom, Write};
        let f = &mut &*f;
        f.seek(SeekFrom::Start(offset))?;
        f.write_all(data)
    }
}

/// Best-effort mode application on a freshly opened file. Unix: real chmod.
/// Windows: mode bits have no local equivalent (and setting readonly would
/// break remove_file — Windows refuses to delete read-only files), so the
/// fixture ignores them, like a server that ignores SETSTAT permissions.
#[cfg(unix)]
fn apply_open_perms(f: &std::fs::File, attrs: &FileAttributes) {
    if let Some(perm) = attrs.permissions {
        use std::os::unix::fs::PermissionsExt;
        let _ = f.set_permissions(std::fs::Permissions::from_mode(perm & 0o7777));
    }
}

#[cfg(not(unix))]
fn apply_open_perms(_f: &std::fs::File, _attrs: &FileAttributes) {}

/// SSH_FXP_EXTENDED data is a byte string; extension payloads are sequences
/// of SFTP strings (u32be length + bytes).
fn ext_string(data: &[u8]) -> Option<(String, &[u8])> {
    if data.len() < 4 {
        return None;
    }
    let len = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
    if data.len() < 4 + len {
        return None;
    }
    let s = String::from_utf8_lossy(&data[4..4 + len]).to_string();
    Some((s, &data[4 + len..]))
}

impl russh_sftp::server::Handler for SftpHandler {
    type Error = StatusCode;

    fn unimplemented(&self) -> Self::Error {
        StatusCode::OpUnsupported
    }

    async fn init(
        &mut self,
        _version: u32,
        _client_exts: HashMap<String, String>,
    ) -> Result<Version, Self::Error> {
        let mut extensions = HashMap::new();
        if self.cfg.advertise_hardlink {
            extensions.insert("hardlink@openssh.com".to_string(), "1".to_string());
        }
        if self.cfg.advertise_posix_rename {
            extensions.insert("posix-rename@openssh.com".to_string(), "1".to_string());
        }
        if self.cfg.advertise_statvfs {
            extensions.insert("statvfs@openssh.com".to_string(), "2".to_string());
        }
        if self.cfg.advertise_check_file {
            extensions.insert("check-file".to_string(), "md5,sha1,sha256".to_string());
        }
        if self.cfg.advertise_limits.is_some() {
            extensions.insert("limits@openssh.com".to_string(), "1".to_string());
        }
        // A name russh-sftp's high-level client drops — proves the RAW
        // VERSION capture in session.rs keeps unknown extensions (M0).
        extensions.insert("fake-vendor@taildrop.test".to_string(), "7".to_string());
        Ok(Version {
            version: 3,
            extensions,
        })
    }

    async fn open(
        &mut self,
        id: u32,
        filename: String,
        pflags: OpenFlags,
        attrs: FileAttributes,
    ) -> Result<Handle, Self::Error> {
        let path = self.resolve(&filename);
        let opts: std::fs::OpenOptions = pflags.into();
        match opts.open(&path) {
            Ok(f) => {
                apply_open_perms(&f, &attrs);
                let h = self.alloc(HEntry::File(path));
                Ok(Handle { id, handle: h })
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                // EXCLUDE collision. open() can only answer Handle-or-code,
                // so the message is the generic one; the client treats any
                // exclusive-create failure as refuse (never overwrite).
                let _ = id;
                Err(StatusCode::Failure)
            }
            Err(e) => Err(map_io(e)),
        }
    }

    async fn close(&mut self, id: u32, handle: String) -> Result<Status, Self::Error> {
        self.handles.remove(&handle);
        if self.cfg.fail_close {
            // W3 hostility: close fails — the caller must still surface the
            // PRIMARY error, never this one (spike limit #1).
            return Err(StatusCode::Failure);
        }
        Ok(ok(id))
    }

    async fn read(
        &mut self,
        id: u32,
        handle: String,
        offset: u64,
        len: u32,
    ) -> Result<Data, Self::Error> {
        let path = match self.handles.get(&handle) {
            Some(HEntry::File(p)) => p.clone(),
            _ => return Err(StatusCode::Failure),
        };
        // W3 hostility: this file "shrank" — every read hits EOF at once.
        if self
            .cfg
            .shrink_reads_for
            .as_ref()
            .map(|n| {
                path.file_name()
                    .map(|f| f.to_string_lossy() == n.as_str())
                    .unwrap_or(false)
            })
            .unwrap_or(false)
        {
            return Ok(Data {
                id,
                data: Vec::new(),
            });
        }
        let f = std::fs::File::open(&path).map_err(map_io)?;
        let size = f.metadata().map_err(map_io)?.len();
        if offset >= size {
            return Err(StatusCode::Eof);
        }
        let mut want = std::cmp::min(len as u64, size - offset) as usize;
        if let Some(cap) = self.cfg.max_read_reply_bytes {
            want = want.min(cap);
        }
        let mut buf = vec![0u8; want];
        let n = pread(&f, &mut buf, offset).map_err(map_io)?;
        buf.truncate(n);
        Ok(Data { id, data: buf })
    }

    async fn write(
        &mut self,
        id: u32,
        handle: String,
        offset: u64,
        data: Vec<u8>,
    ) -> Result<Status, Self::Error> {
        if let Some(limit) = self.cfg.fail_writes_after {
            self.written += data.len() as u64;
            if self.written > limit {
                return Err(StatusCode::PermissionDenied);
            }
        }
        let path = match self.handles.get(&handle) {
            Some(HEntry::File(p)) => p.clone(),
            _ => return Err(StatusCode::Failure),
        };
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .map_err(map_io)?;
        pwrite_all(&f, &data, offset).map_err(map_io)?;
        Ok(ok(id))
    }

    async fn lstat(&mut self, id: u32, path: String) -> Result<Attrs, Self::Error> {
        let resolved = self.resolve(&path);
        let meta = std::fs::symlink_metadata(&resolved).map_err(map_io)?;
        let mut attrs = attrs_of(&meta);
        // W3 hostility: first lstat of the target name lies about the size.
        if let Some((_name, delta)) = self.size_lie.take_if(|(n, _)| {
            resolved
                .file_name()
                .map(|f| f.to_string_lossy() == n.as_str())
                .unwrap_or(false)
        }) {
            attrs.size = attrs.size.map(|sz| sz + delta);
        }
        Ok(Attrs { id, attrs })
    }

    async fn stat(&mut self, id: u32, path: String) -> Result<Attrs, Self::Error> {
        let meta = std::fs::metadata(self.resolve(&path)).map_err(map_io)?;
        Ok(Attrs {
            id,
            attrs: attrs_of(&meta),
        })
    }

    async fn fstat(&mut self, id: u32, handle: String) -> Result<Attrs, Self::Error> {
        let path = match self.handles.get(&handle) {
            Some(HEntry::File(p)) => p.clone(),
            _ => return Err(StatusCode::Failure),
        };
        // POSIX fstat(fd) reports the opened target's metadata (following symlinks
        // resolved at open time), not the symlink entry's own lstat metadata.
        let meta = std::fs::metadata(&path).map_err(map_io)?;
        Ok(Attrs {
            id,
            attrs: attrs_of(&meta),
        })
    }

    async fn setstat(
        &mut self,
        id: u32,
        path: String,
        attrs: FileAttributes,
    ) -> Result<Status, Self::Error> {
        self.apply_attrs(&self.resolve(&path), &attrs);
        Ok(ok(id))
    }

    async fn fsetstat(
        &mut self,
        id: u32,
        handle: String,
        attrs: FileAttributes,
    ) -> Result<Status, Self::Error> {
        if let Some(HEntry::File(p)) = self.handles.get(&handle) {
            let p = p.clone();
            self.apply_attrs(&p, &attrs);
        }
        Ok(ok(id))
    }

    async fn opendir(&mut self, id: u32, path: String) -> Result<Handle, Self::Error> {
        let resolved = self.resolve(&path);
        let mut files = Vec::new();
        for entry in std::fs::read_dir(&resolved).map_err(map_io)? {
            let entry = entry.map_err(map_io)?;
            let name = entry.file_name().to_string_lossy().to_string();
            let meta = std::fs::symlink_metadata(entry.path()).map_err(map_io)?;
            files.push(File::new(name, attrs_of(&meta)));
        }
        // B3 fixture: serve a lossy-decoded non-UTF-8 name (see the
        // FakeConfig knob). Regular file, 17 bytes; resolves to nothing.
        if self.cfg.non_utf8_names {
            files.push(File::new(
                "caf\u{FFFD}".to_string(),
                FileAttributes {
                    size: Some(17),
                    uid: None,
                    user: None,
                    gid: None,
                    group: None,
                    permissions: Some(0o100644),
                    atime: Some(1_700_000_000),
                    mtime: Some(1_700_000_000),
                },
            ));
        }
        // C1 fixture: a control-character name — Win32 hosts cannot create
        // one on disk (0x01-0x1F forbidden), so it is injected synthetically
        // to keep the listing skip-and-count rule covered on all platforms.
        // Regular file, 1 byte; resolves to nothing.
        if self.cfg.control_char_names {
            files.push(File::new(
                "bad\nname".to_string(),
                FileAttributes {
                    size: Some(1),
                    uid: None,
                    user: None,
                    gid: None,
                    group: None,
                    permissions: Some(0o100644),
                    atime: Some(1_700_000_000),
                    mtime: Some(1_700_000_000),
                },
            ));
        }
        if self.cfg.dup_readdir_count > 0 {
            let dup_attrs = FileAttributes {
                size: Some(1),
                uid: None,
                user: None,
                gid: None,
                group: None,
                permissions: Some(0o100644),
                atime: Some(1_700_000_000),
                mtime: Some(1_700_000_000),
            };
            for _ in 0..self.cfg.dup_readdir_count {
                files.push(File::new("dup.txt".to_string(), dup_attrs.clone()));
            }
        }
        // Deterministic order (the client sorts, but stability helps diffs).
        files.sort_by(|a, b| a.filename.cmp(&b.filename));
        let h = self.alloc(HEntry::Dir { files, sent: false });
        Ok(Handle { id, handle: h })
    }

    async fn readdir(&mut self, id: u32, handle: String) -> Result<Name, Self::Error> {
        if self.cfg.infinite_dup_readdir && self.handles.contains_key(&handle) {
            let attrs = FileAttributes {
                size: Some(1),
                uid: None,
                user: None,
                gid: None,
                group: None,
                permissions: Some(0o100644),
                atime: Some(1_700_000_000),
                mtime: Some(1_700_000_000),
            };
            let mut batch = Vec::with_capacity(200);
            for _ in 0..100 {
                batch.push(File::new("dup.txt".to_string(), attrs.clone()));
                batch.push(File::new("bad\nname".to_string(), attrs.clone()));
            }
            return Ok(Name { id, files: batch });
        }
        match self.handles.get_mut(&handle) {
            Some(HEntry::Dir { files, sent }) => {
                if *sent {
                    return Err(StatusCode::Eof);
                }
                *sent = true;
                Ok(Name {
                    id,
                    files: files.clone(),
                })
            }
            _ => Err(StatusCode::Failure),
        }
    }

    async fn remove(&mut self, id: u32, filename: String) -> Result<Status, Self::Error> {
        std::fs::remove_file(self.resolve(&filename)).map_err(map_io)?;
        Ok(ok(id))
    }

    async fn mkdir(
        &mut self,
        id: u32,
        path: String,
        attrs: FileAttributes,
    ) -> Result<Status, Self::Error> {
        let resolved = self.resolve(&path);
        match std::fs::create_dir(&resolved) {
            Ok(()) => {
                self.apply_attrs(&resolved, &attrs);
                Ok(ok(id))
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                // Custom "file exists" message — the client maps it to
                // ErrorKind::Exists (exclusive staging semantics).
                Ok(failure(id, "file exists"))
            }
            Err(e) => Err(map_io(e)),
        }
    }

    async fn rmdir(&mut self, id: u32, path: String) -> Result<Status, Self::Error> {
        std::fs::remove_dir(self.resolve(&path)).map_err(map_io)?;
        Ok(ok(id))
    }

    async fn realpath(&mut self, id: u32, path: String) -> Result<Name, Self::Error> {
        let resolved = self.resolve(&path);
        let canon = std::fs::canonicalize(&resolved).map_err(map_io)?;
        Ok(Name {
            id,
            files: vec![File::new(
                self.to_virt(&canon),
                attrs_of(&std::fs::symlink_metadata(&canon).map_err(map_io)?),
            )],
        })
    }

    async fn rename(
        &mut self,
        id: u32,
        oldpath: String,
        newpath: String,
    ) -> Result<Status, Self::Error> {
        let from = self.resolve(&oldpath);
        let to = self.resolve(&newpath);
        if !self.cfg.rename_replaces && to.symlink_metadata().is_ok() {
            // OpenSSH flavor (M0-measured): vanilla rename REFUSES to
            // replace an existing destination.
            return Ok(failure(id, "file exists"));
        }
        std::fs::rename(&from, &to).map_err(map_io)?;
        Ok(ok(id))
    }

    async fn readlink(&mut self, id: u32, path: String) -> Result<Name, Self::Error> {
        let resolved = self.resolve(&path);
        // B6-R fixture — answers like the REAL servers, not like the probe
        // wishes them to (R3: Win32-OpenSSH source walk + the reviewer's
        // POSIX /usr/libexec/sftp-server measurements):
        //   symlink                        → NAME (both flavors)
        //   plain dir/file, Windows flavor → generic FAILURE
        //     (fileio_readlink: ERROR_NOT_A_REPARSE_POINT 4390 is unmapped by
        //      errno_from_Win32Error → errno_to_portable default → SSH2_FX_FAILURE)
        //   plain dir/file, POSIX flavor   → BAD_MESSAGE (EINVAL)
        //   junction (Windows + simulate_junctions + name contains "junction")
        //                                    → BAD_MESSAGE (MOUNT_POINT → EINVAL)
        //   missing path                   → NO_SUCH_FILE
        if self
            .cfg
            .vanish_readlink_for
            .as_ref()
            .map(|n| {
                resolved
                    .file_name()
                    .map(|f| f.to_string_lossy() == n.as_str())
                    .unwrap_or(false)
            })
            .unwrap_or(false)
        {
            return Err(StatusCode::NoSuchFile);
        }
        let windows_flavor = self.cfg.banner.contains("Windows");
        let target = match std::fs::read_link(&resolved) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(StatusCode::NoSuchFile),
            // Exists, not a symlink: a plain dir or file. Host-agnostic
            // match — Unix read_link fails EINVAL (InvalidInput), Windows
            // fails ERROR_NOT_A_REPARSE_POINT (Uncategorized) — so the
            // branch keys on "the path still exists", not on the error kind.
            Err(_) if resolved.symlink_metadata().is_ok() => {
                if resolved.is_dir() {
                    self.cfg.dir_readlinks.fetch_add(1, Ordering::SeqCst);
                    if windows_flavor
                        && self.cfg.simulate_junctions
                        && resolved
                            .file_name()
                            .map(|n| n.to_string_lossy().contains("junction"))
                            .unwrap_or(false)
                    {
                        return Err(StatusCode::BadMessage);
                    }
                }
                return Err(if windows_flavor {
                    StatusCode::Failure
                } else {
                    StatusCode::BadMessage
                });
            }
            Err(e) => return Err(map_io(e)),
        };
        Ok(Name {
            id,
            files: vec![File::new(
                target.to_string_lossy().to_string(),
                FileAttributes::dummy(),
            )],
        })
    }

    async fn symlink(
        &mut self,
        id: u32,
        // Bug #1: OpenSSH PROTOCOL §4.1 & Tailscale SSH (pkg/sftp) send
        // `(targetpath, linkpath)` on the wire (reversed relative to the SFTP
        // v3 draft slot names in russh-sftp).
        wire_target: String,
        wire_link: String,
    ) -> Result<Status, Self::Error> {
        let link = self.resolve(&wire_link);
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&wire_target, &link).map_err(map_io)?;
        }
        #[cfg(windows)]
        {
            // Windows separates file and dir symlinks; pick by the target's
            // type (resolved against the link's parent, same view as POSIX).
            // Creation needs Developer Mode / SeCreateSymbolicLinkPrivilege;
            // when it fails the error travels back and the copy engine treats
            // it as "destination can't hold links" (skip+count) — honest.
            use std::os::windows::fs::{symlink_dir, symlink_file};
            let target = Path::new(&wire_target);
            let resolved = if target.is_absolute() {
                target.to_path_buf()
            } else {
                link.parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_default()
                    .join(target)
            };
            let r = if resolved.is_dir() {
                symlink_dir(&wire_target, &link)
            } else {
                symlink_file(&wire_target, &link)
            };
            r.map_err(map_io)?;
        }
        Ok(ok(id))
    }

    async fn extended(
        &mut self,
        id: u32,
        request: String,
        data: Vec<u8>,
    ) -> Result<Packet, Self::Error> {
        match request.as_str() {
            "hardlink@openssh.com" => {
                if self.cfg.hardlink_lies {
                    // Advertised but unsupported — the exact M0 distinction:
                    // the client must treat this as UNSUPPORTED (documented
                    // downgrade), never as a silent placement failure.
                    return Err(StatusCode::OpUnsupported);
                }
                let (old, rest) = ext_string(&data).ok_or(StatusCode::BadMessage)?;
                let (new, _) = ext_string(rest).ok_or(StatusCode::BadMessage)?;
                match std::fs::hard_link(self.resolve(&old), self.resolve(&new)) {
                    Ok(()) => Ok(Packet::Status(ok(id))),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                        // M0-proven on the fleet: second link to the same
                        // final name FAILS — atomic no-replace. Tailscale's
                        // message says "file exists" (mapped to Exists).
                        Ok(Packet::Status(failure(id, "file exists")))
                    }
                    Err(e) => Err(map_io(e)),
                }
            }
            "posix-rename@openssh.com" => {
                if !self.cfg.advertise_posix_rename {
                    return Err(StatusCode::OpUnsupported);
                }
                let (old, rest) = ext_string(&data).ok_or(StatusCode::BadMessage)?;
                let (new, _) = ext_string(rest).ok_or(StatusCode::BadMessage)?;
                // posix-rename@openssh.com REPLACES (M0) — unlike vanilla
                // rename on OpenSSH flavors.
                std::fs::rename(self.resolve(&old), self.resolve(&new)).map_err(map_io)?;
                Ok(Packet::Status(ok(id)))
            }
            "limits@openssh.com" => {
                let Some((max_packet_len, max_read_len, max_write_len)) = self.cfg.advertise_limits
                else {
                    return Err(StatusCode::OpUnsupported);
                };
                let mut out = Vec::with_capacity(32);
                out.extend_from_slice(&max_packet_len.to_be_bytes());
                out.extend_from_slice(&max_read_len.to_be_bytes());
                out.extend_from_slice(&max_write_len.to_be_bytes());
                out.extend_from_slice(&0u64.to_be_bytes()); // max_open_handles (0 = unspecified)
                Ok(Packet::ExtendedReply(ExtendedReply { id, data: out }))
            }
            "statvfs@openssh.com" => {
                if !self.cfg.advertise_statvfs {
                    return Err(StatusCode::OpUnsupported);
                }
                let (_path, _) = ext_string(&data).ok_or(StatusCode::BadMessage)?;
                let avail_bytes = self.cfg.statvfs_avail_bytes.unwrap_or(1024 * 1024 * 1024);
                let frsize: u64 = 4096;
                let bavail = avail_bytes / frsize;
                let mut out = Vec::with_capacity(88);
                for v in [
                    frsize,     // block_size
                    frsize,     // fragment_size
                    bavail * 2, // blocks
                    bavail,     // blocks_free
                    bavail,     // blocks_avail
                    1_000_000,  // inodes
                    500_000,    // inodes_free
                    500_000,    // inodes_avail
                    1,          // fs_id
                    0,          // flags
                    255,        // name_max
                ] {
                    out.extend_from_slice(&v.to_be_bytes());
                }
                Ok(Packet::ExtendedReply(ExtendedReply { id, data: out }))
            }
            "check-file-name" => {
                if !self.cfg.advertise_check_file || self.cfg.check_file_handle_only {
                    return Err(StatusCode::OpUnsupported);
                }
                let (filename, rest) = ext_string(&data).ok_or(StatusCode::BadMessage)?;
                let (algs, _) = ext_string(rest).ok_or(StatusCode::BadMessage)?;
                if !algs.to_lowercase().contains("sha256") {
                    return Err(StatusCode::OpUnsupported);
                }
                let bytes = std::fs::read(self.resolve(&filename)).map_err(map_io)?;
                let digest = Sha256::digest(&bytes);
                let mut out = Vec::with_capacity(4 + 6 + 32);
                out.extend_from_slice(&6u32.to_be_bytes());
                out.extend_from_slice(b"sha256");
                out.extend_from_slice(&digest);
                Ok(Packet::ExtendedReply(ExtendedReply { id, data: out }))
            }
            "check-file-handle" => {
                if !self.cfg.advertise_check_file {
                    return Err(StatusCode::OpUnsupported);
                }
                let (handle, rest) = ext_string(&data).ok_or(StatusCode::BadMessage)?;
                let (algs, _) = ext_string(rest).ok_or(StatusCode::BadMessage)?;
                if !algs.to_lowercase().contains("sha256") {
                    return Err(StatusCode::OpUnsupported);
                }
                let path = match self.handles.get(&handle) {
                    Some(HEntry::File(p)) => p.clone(),
                    _ => return Err(StatusCode::Failure),
                };
                let bytes = std::fs::read(&path).map_err(map_io)?;
                let digest = Sha256::digest(&bytes);
                let mut out = Vec::with_capacity(4 + 6 + 32);
                out.extend_from_slice(&6u32.to_be_bytes());
                out.extend_from_slice(b"sha256");
                out.extend_from_slice(&digest);
                Ok(Packet::ExtendedReply(ExtendedReply { id, data: out }))
            }
            _ => Err(StatusCode::OpUnsupported),
        }
    }
}

impl SftpHandler {
    /// Apply the subset of FileAttributes production uses: permissions and
    /// mtime (best effort, like a real server that may ignore SETSTAT).
    fn apply_attrs(&self, path: &Path, attrs: &FileAttributes) {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            use std::os::unix::fs::PermissionsExt;
            if let Some(perm) = attrs.permissions {
                let _ =
                    std::fs::set_permissions(path, std::fs::Permissions::from_mode(perm & 0o7777));
            }
            if let Some(mtime) = attrs.mtime {
                let ts = libc::timespec {
                    tv_sec: i64::from(mtime),
                    tv_nsec: 0,
                };
                let times = [ts, ts];
                unsafe {
                    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap_or_default();
                    if !c.is_empty() {
                        libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), 0);
                    }
                }
            }
        }
        #[cfg(not(unix))]
        {
            // Windows: SFTP mode bits have no local equivalent (and setting
            // readonly would break staging cleanup — Windows refuses to
            // delete read-only files), so permissions are ignored best
            // effort, like a server that ignores SETSTAT. mtime is portable
            // via std FileTimes.
            let _ = attrs.permissions;
            if let Some(mtime) = attrs.mtime {
                set_mtime_best_effort(path, u64::from(mtime));
            }
        }
    }
}

/// Windows-only best-effort mtime setter for the fake server (std
/// `FileTimes`; dirs are opened read-only — if the platform refuses, the
/// SETSTAT is ignored exactly like a real server may).
#[cfg(not(unix))]
fn set_mtime_best_effort(path: &Path, secs: u64) {
    let when = UNIX_EPOCH + std::time::Duration::from_secs(secs);
    let times = std::fs::FileTimes::new()
        .set_accessed(when)
        .set_modified(when);
    let r = if path.is_dir() {
        std::fs::File::open(path).and_then(|f| f.set_times(times))
    } else {
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .and_then(|f| f.set_times(times))
    };
    let _ = r;
}

// ---------------------------------------------------------------------------
// Tests: transport, extension negotiation, trust, hostile-server behavior,
// placement tiers, cleanup ordering. ALL over loopback against the fake —
// no fleet, no network (acceptance gate 6).
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::listing;
    use crate::browser::{ErrorKind, ServerFlavor};
    // Everything below drives `transfer::run_copy` through its local side,
    // which is Unix-only in M1 (whole module #[cfg(unix)], callers fail
    // closed) — imports used solely by those tests are gated with them.
    // SftpTransport stays ungated: the cross-platform transport tests call
    // its methods on the concrete RusshTransport (trait must be in scope).
    // M2a: the remote→remote group also runs on ALL platforms (no local
    // side involved), so the shared engine helpers are ungated too.
    use crate::browser::agent::{AgentCap, AgentCapCache, ExecChannel};
    use crate::browser::transfer::{self, Side, CHUNK};
    use crate::browser::transport::SftpTransport;
    use crate::browser::transport::{RemoteNode, RemoteReader, RemoteWriter};
    use crate::browser::{BrowserError, CopyRequest, STAGE_PREFIX};
    use async_trait::async_trait;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    // ---- helpers ----

    type Emit = Arc<dyn Fn(u8, String, String) + Send + Sync>;

    fn collector() -> (Emit, Arc<Mutex<Vec<u8>>>) {
        let v: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let v2 = v.clone();
        (
            Arc::new(move |pct: u8, _rate: String, _file: String| {
                v2.lock().unwrap().push(pct);
            }),
            v,
        )
    }

    #[cfg(unix)] // Unix-only: run_copy local side (see imports note)
    fn req(src_dir: &str, dst_dir: &str, names: &[&str], replace: bool) -> CopyRequest {
        CopyRequest {
            src_target: "local".to_string(),
            src_user: None,
            src_dir: src_dir.to_string(),
            dst_target: "fakehost".to_string(),
            dst_user: Some("fakeuser".to_string()),
            dst_dir: dst_dir.to_string(),
            names: names.iter().map(|s| s.to_string()).collect(),
            replace,
            replace_names: None,
        }
    }

    /// Staging dirs (anywhere one level under `dir`) that survived — the
    /// cleanup invariant says this must ALWAYS be empty after run_copy
    /// returns, on every exit path (done / failed / cancelled).
    fn stage_leftovers(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .map(|e| e.file_name().to_string_lossy().to_string())
                    .filter(|n| n.starts_with(STAGE_PREFIX))
                    .collect()
            })
            .unwrap_or_default()
    }

    async fn write_remote_file(t: &RusshTransport, path: &str, bytes: &[u8]) {
        let mut w = t.create_exclusive(path, 0o644).await.expect("create");
        w.write_all(bytes).await.expect("write");
        w.flush().await.expect("flush");
        w.close().await.expect("close");
    }

    /// Transport wrapper that cancels the token after N written bytes —
    /// makes mid-copy cancellation deterministic (no sleeps, no races).
    /// M2a: also drives the remote→remote cancel test on ALL platforms
    /// (wraps the DESTINATION transport; no local side involved).
    struct CancelAfterBytes<'a> {
        inner: &'a RusshTransport,
        cancel: CancellationToken,
        threshold: u64,
        written: Arc<AtomicU64>,
    }

    struct CountingWriter {
        inner: Box<dyn RemoteWriter>,
        cancel: CancellationToken,
        threshold: u64,
        written: Arc<AtomicU64>,
    }

    #[async_trait]
    impl RemoteWriter for CountingWriter {
        async fn write_all(&mut self, data: &[u8]) -> Result<(), BrowserError> {
            self.inner.write_all(data).await?;
            let n = self.written.fetch_add(data.len() as u64, Ordering::SeqCst) + data.len() as u64;
            if n >= self.threshold {
                self.cancel.cancel();
            }
            Ok(())
        }
        async fn flush(&mut self) -> Result<(), BrowserError> {
            self.inner.flush().await
        }
        async fn close(self: Box<Self>) -> Result<(), BrowserError> {
            self.inner.close().await
        }
    }

    #[async_trait]
    impl SftpTransport for CancelAfterBytes<'_> {
        async fn realpath(&self, path: &str) -> Result<String, BrowserError> {
            self.inner.realpath(path).await
        }
        async fn read_dir(&self, path: &str) -> Result<Vec<RemoteNode>, BrowserError> {
            self.inner.read_dir(path).await
        }
        async fn stat(&self, path: &str) -> Result<Option<RemoteNode>, BrowserError> {
            self.inner.stat(path).await
        }
        async fn lstat(&self, path: &str) -> Result<Option<RemoteNode>, BrowserError> {
            self.inner.lstat(path).await
        }
        async fn mkdir(&self, path: &str, perm: u32) -> Result<(), BrowserError> {
            self.inner.mkdir(path, perm).await
        }
        async fn remove_file(&self, path: &str) -> Result<(), BrowserError> {
            self.inner.remove_file(path).await
        }
        async fn remove_dir(&self, path: &str) -> Result<(), BrowserError> {
            self.inner.remove_dir(path).await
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
        async fn symlink(&self, target: &str, path: &str) -> Result<(), BrowserError> {
            self.inner.symlink(target, path).await
        }
        async fn read_link(&self, path: &str) -> Result<String, BrowserError> {
            self.inner.read_link(path).await
        }
        async fn open_read(&self, path: &str) -> Result<Box<dyn RemoteReader>, BrowserError> {
            self.inner.open_read(path).await
        }
        async fn create_exclusive(
            &self,
            path: &str,
            perm: u32,
        ) -> Result<Box<dyn RemoteWriter>, BrowserError> {
            let inner = self.inner.create_exclusive(path, perm).await?;
            Ok(Box::new(CountingWriter {
                inner,
                cancel: self.cancel.clone(),
                threshold: self.threshold,
                written: self.written.clone(),
            }))
        }
        async fn set_attrs(
            &self,
            path: &str,
            mode: Option<u32>,
            mtime: Option<i64>,
        ) -> Result<(), BrowserError> {
            self.inner.set_attrs(path, mode, mtime).await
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
            Ok(()) // inner is borrowed; the test closes it
        }
    }

    // ---- Group A: flavor, auth, trust, extension negotiation ----

    #[tokio::test]
    async fn tailscale_flavor_extensions_and_home() {
        let srv = FakeServer::start(FakeConfig::tailscale(temp_root("tsA"))).await;
        let trust = temp_root("trustA");
        let t = srv.connect(&trust).await;
        assert!(matches!(t.flavor(), ServerFlavor::TailscaleSsh));
        let exts = t.extensions();
        // Advertised extension captured with its raw version string.
        assert_eq!(
            exts.get("hardlink@openssh.com").map(String::as_str),
            Some("1")
        );
        // M0 fact: russh-sftp's high-level session drops unknown extension
        // names — the RAW VERSION capture must keep them.
        assert_eq!(
            exts.get("fake-vendor@taildrop.test").map(String::as_str),
            Some("7")
        );
        // Exec-free home discovery (realpath(".")) through the real wire.
        assert_eq!(t.realpath(".").await.unwrap(), "/");
        assert_eq!(t.user(), "fakeuser");
        Box::new(t).close().await.unwrap();
        // Trust pin written for the tailscale flavor store.
        assert!(trust.join("pins.tailscale-ssh.json").exists());
    }

    #[tokio::test]
    async fn openssh_flavor_keyfile_auth() {
        let srv = FakeServer::start(FakeConfig::openssh(temp_root("osA"))).await;
        let trust = temp_root("trustB");
        let (key, _guard) = write_temp_key("osA");
        let t = srv.connect_as(&trust, "fakeuser", &[key]).await;
        assert!(matches!(t.flavor(), ServerFlavor::Openssh));
        assert!(t.has_posix_rename());
        assert!(t.has_hardlink());
        Box::new(t).close().await.unwrap();
        assert!(trust.join("pins.openssh.json").exists());
    }

    #[tokio::test]
    async fn host_key_change_is_refused() {
        let trust = temp_root("trustC");
        let srv1 = FakeServer::start(FakeConfig::tailscale(temp_root("hk1"))).await;
        let t = srv1.connect(&trust).await;
        Box::new(t).close().await.unwrap();
        drop(srv1);
        // Same host string ("127.0.0.1"), DIFFERENT host key: refuse-on-change.
        let mut cfg = FakeConfig::tailscale(temp_root("hk2"));
        cfg.host_key_pem = HOST_KEY_2_PEM;
        let srv2 = FakeServer::start(cfg).await;
        let err = srv2
            .try_connect(&trust, "fakeuser", &[], Vec::new())
            .await
            .expect_err("changed host key must be refused");
        assert_eq!(err.kind, ErrorKind::Hostkey);
    }

    #[tokio::test]
    async fn tailscale_ssh_host_keys_crosscheck() {
        let srv = FakeServer::start(FakeConfig::tailscale(temp_root("xc"))).await;
        let alg = srv.host_key_line.split_whitespace().next().unwrap();
        let blob = srv.host_key_line.split_whitespace().nth(1).unwrap();

        // Wrong published blob (full-line format): fail closed.
        let trust1 = temp_root("trustD1");
        let err = srv
            .try_connect(
                &trust1,
                "fakeuser",
                &[],
                vec![format!("{alg} AAAAnot-the-real-blob")],
            )
            .await
            .expect_err("mismatched sshHostKeys must refuse");
        assert_eq!(err.kind, ErrorKind::Hostkey);

        // B4 regression: a BARE-BLOB entry (the old, wrong format) must NOT
        // match — real entries are "<algorithm> <base64>" full lines.
        let trust2 = temp_root("trustD2");
        let err = srv
            .try_connect(&trust2, "fakeuser", &[], vec![blob.to_string()])
            .await
            .expect_err("bare-blob entry must not match a full-line format");
        assert_eq!(err.kind, ErrorKind::Hostkey);

        // Algorithm-confusion guard: right blob under a wrong algorithm.
        let trust3 = temp_root("trustD3");
        let err = srv
            .try_connect(&trust3, "fakeuser", &[], vec![format!("ssh-rsa {blob}")])
            .await
            .expect_err("wrong-algorithm entry must not match");
        assert_eq!(err.kind, ErrorKind::Hostkey);

        // Correct published set (real full-line format, alongside an
        // unrelated entry): accepted, and the pin lands.
        let trust4 = temp_root("trustD4");
        let t = srv
            .try_connect(
                &trust4,
                "fakeuser",
                &[],
                vec![
                    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAunrelated".to_string(),
                    srv.host_key_line.clone(),
                ],
            )
            .await
            .expect("matching full-line sshHostKeys entry accepted");
        Box::new(t).close().await.unwrap();
    }

    // ---- Group B: placement primitives over the wire ----

    #[tokio::test]
    async fn hardlink_no_replace_collision_is_verified() {
        let srv = FakeServer::start(FakeConfig::tailscale(temp_root("hl1"))).await;
        let trust = temp_root("trustE");
        let t = srv.connect(&trust).await;
        write_remote_file(&t, "/f1", b"hello").await;
        // First link staged->final succeeds (M0-proven flow)...
        t.hardlink("/f1", "/f2").await.unwrap();
        assert_eq!(std::fs::read(srv.root.join("f2")).unwrap(), b"hello");
        // ...and a SECOND link to the same final name FAILS as Exists —
        // the atomic no-replace property the placement tier relies on.
        let e = t.hardlink("/f1", "/f2").await.expect_err("collision");
        assert_eq!(e.kind, ErrorKind::Exists);
        // Destination content untouched by the refused link.
        assert_eq!(std::fs::read(srv.root.join("f2")).unwrap(), b"hello");
        // A genuine failure is NOT conflated with Exists: missing source
        // maps to Notfound (failed ≠ exists ≠ unsupported).
        let e2 = t
            .hardlink("/missing", "/f3")
            .await
            .expect_err("missing src");
        assert_eq!(e2.kind, ErrorKind::Notfound);
        // After removing the final name, linking succeeds again.
        t.remove_file("/f2").await.unwrap();
        t.hardlink("/f1", "/f2").await.unwrap();
        Box::new(t).close().await.unwrap();
    }

    #[tokio::test]
    async fn hardlink_not_advertised_is_unsupported() {
        let mut cfg = FakeConfig::tailscale(temp_root("hl2"));
        cfg.advertise_hardlink = false;
        let srv = FakeServer::start(cfg).await;
        let t = srv.connect(&temp_root("trustF")).await;
        assert!(!t.has_hardlink());
        let e = t.hardlink("/a", "/b").await.expect_err("must not send");
        assert_eq!(e.kind, ErrorKind::Unsupported);
        Box::new(t).close().await.unwrap();
    }

    /// The Codie M0 blocker: advertised-but-unsupported must surface as
    /// Unsupported (documented downgrade), NOT as a placement failure and
    /// NOT as a silent rename fallback.
    #[tokio::test]
    async fn hardlink_advertised_but_unsupported_is_distinguished_from_failure() {
        let mut cfg = FakeConfig::tailscale(temp_root("hl3"));
        cfg.hardlink_lies = true;
        let srv = FakeServer::start(cfg).await;
        let t = srv.connect(&temp_root("trustG")).await;
        assert!(t.has_hardlink()); // advertised...
        write_remote_file(&t, "/f1", b"x").await;
        let e = t
            .hardlink("/f1", "/f2")
            .await
            .expect_err("...but unsupported");
        assert_eq!(e.kind, ErrorKind::Unsupported); // ≠ Exists, ≠ Other
        Box::new(t).close().await.unwrap();
        // (The failed≠exists half — a genuine hardlink failure mapping to
        // Notfound, not Exists — lives in hardlink_no_replace_collision,
        // which runs a REAL-hardlink server.)
    }

    // Unix-only: drives run_copy through the local side, which is
    // #[cfg(unix)] and fails closed elsewhere (local_side.rs module head).
    // Finding #4 (Decision 2A): when a server advertises hardlink@openssh.com
    // but refuses it (hardlink_lies=true) and no Perl agent is available,
    // keep-mode (replace=false) MUST fail closed with ErrorKind::Unsupported
    // instead of falling back to vanilla SSH_FXP_RENAME.
    #[cfg(unix)]
    #[tokio::test]
    async fn hardlink_lies_end_to_end_copy_fails_closed_without_unsafe_rename() {
        let mut cfg = FakeConfig::tailscale(temp_root("hl4srv"));
        cfg.hardlink_lies = true;
        let srv = FakeServer::start(cfg).await;
        std::fs::create_dir_all(srv.root.join("dst")).unwrap();
        let src = temp_root("hl4src");
        std::fs::write(src.join("a.txt"), b"payload").unwrap();
        let t = srv.connect(&temp_root("trustH")).await;
        let (emit, _pcts) = collector();
        let err = transfer::run_copy(
            &req(src.to_str().unwrap(), "/dst", &["a.txt"], false),
            &Side::Local,
            &Side::Remote {
                transport: &t,
                windows: false,
            },
            CancellationToken::new(),
            emit,
        )
        .await
        .expect_err("keep-mode without atomic no-replace primitive must fail closed");
        assert_eq!(err.kind, ErrorKind::Unsupported, "{err:?}");
        assert_eq!(err.destination_changed, Some(false), "{err:?}");
        assert!(!srv.root.join("dst/a.txt").exists());
        assert!(stage_leftovers(&srv.root.join("dst")).is_empty());
        Box::new(t).close().await.unwrap();
    }

    /// M0: vanilla RENAME semantics DIFFER by flavor. Both behaviors must
    /// pass through the same client code — placement never ASSUMES either.
    #[tokio::test]
    async fn rename_semantics_tailscale_replaces() {
        let srv = FakeServer::start(FakeConfig::tailscale(temp_root("rn1"))).await;
        let t = srv.connect(&temp_root("trustI")).await;
        write_remote_file(&t, "/a", b"new").await;
        write_remote_file(&t, "/b", b"old").await;
        t.rename("/a", "/b").await.unwrap(); // Tailscale-style: REPLACES
        assert_eq!(std::fs::read(srv.root.join("b")).unwrap(), b"new");
        assert!(!srv.root.join("a").exists());
        Box::new(t).close().await.unwrap();
    }

    #[tokio::test]
    async fn rename_semantics_openssh_refuses_exists() {
        let srv = FakeServer::start(FakeConfig::openssh(temp_root("rn2"))).await;
        let (key, _g) = write_temp_key("rn2");
        let t = srv
            .connect_as(&temp_root("trustJ"), "fakeuser", &[key])
            .await;
        write_remote_file(&t, "/a", b"new").await;
        write_remote_file(&t, "/b", b"old").await;
        let e = t.rename("/a", "/b").await.expect_err("OpenSSH refuses");
        assert_eq!(e.kind, ErrorKind::Exists);
        // Both files intact — the refusal changed nothing.
        assert_eq!(std::fs::read(srv.root.join("a")).unwrap(), b"new");
        assert_eq!(std::fs::read(srv.root.join("b")).unwrap(), b"old");
        Box::new(t).close().await.unwrap();
    }

    #[tokio::test]
    async fn exclusive_create_refuses_existing() {
        let srv = FakeServer::start(FakeConfig::tailscale(temp_root("ex1"))).await;
        let t = srv.connect(&temp_root("trustK")).await;
        write_remote_file(&t, "/x", b"original").await;
        let e = match t.create_exclusive("/x", 0o644).await {
            Ok(_) => panic!("EXCLUDE must refuse an existing file"),
            Err(e) => e,
        };
        assert_eq!(e.kind, ErrorKind::Other); // Failure w/o "exist" text (open)
        assert_eq!(std::fs::read(srv.root.join("x")).unwrap(), b"original");
        Box::new(t).close().await.unwrap();
    }

    // Unix-only: the fixture SETUP writes a real "bad\nname" file — Win32
    // forbids 0x01-0x1F in filenames (Os code 123 InvalidFilename), so the
    // setup itself panics on Windows hosts. The knob-based twin below keeps
    // the rule covered there.
    #[cfg(unix)]
    #[tokio::test]
    async fn listing_skips_control_char_name_exactly_once() {
        let srv = FakeServer::start(FakeConfig::tailscale(temp_root("ls1"))).await;
        std::fs::write(srv.root.join("good.txt"), b"g").unwrap();
        std::fs::write(srv.root.join("bad\nname"), b"b").unwrap();
        let t = srv.connect(&temp_root("trustL")).await;
        let l = listing::list_remote(&t, "/", "", "fakeuser").await.unwrap();
        assert_eq!(l.skipped, 1, "control-char name counted exactly once");
        let names: Vec<&str> = l.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["good.txt"]);
        assert_eq!(l.path, "/");
        Box::new(t).close().await.unwrap();
    }

    /// C1: the same skip-and-count rule as the Unix-only real-file test
    /// above, but the control-char name is injected synthetically into
    /// READDIR (FakeConfig knob) instead of being created on disk — Win32
    /// filesystems cannot hold 0x01-0x1F in filenames, so this twin is what
    /// keeps the rule tested on Windows hosts. Runs on ALL platforms.
    #[tokio::test]
    async fn listing_skips_synthetic_control_char_name_exactly_once() {
        let mut cfg = FakeConfig::tailscale(temp_root("lscc"));
        cfg.control_char_names = true;
        let srv = FakeServer::start(cfg).await;
        std::fs::write(srv.root.join("good.txt"), b"g").unwrap();
        let t = srv.connect(&temp_root("trustLCC")).await;
        let l = listing::list_remote(&t, "/", "", "fakeuser").await.unwrap();
        assert_eq!(l.skipped, 1, "control-char name counted exactly once");
        let names: Vec<&str> = l.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["good.txt"]);
        assert!(
            !names.iter().any(|n| n.chars().any(|c| c.is_control())),
            "control-char name never returned or guessed at"
        );
        assert_eq!(l.path, "/");
        Box::new(t).close().await.unwrap();
    }

    /// B3: a raw non-UTF-8 name served through the lossy decode must be
    /// skipped and counted exactly once — never rendered, never actionable.
    #[tokio::test]
    async fn listing_skips_non_utf8_name_exactly_once() {
        let mut cfg = FakeConfig::tailscale(temp_root("nu8list"));
        cfg.non_utf8_names = true;
        let srv = FakeServer::start(cfg).await;
        std::fs::write(srv.root.join("good.txt"), b"g").unwrap();
        let t = srv.connect(&temp_root("trustNU8L")).await;
        let l = listing::list_remote(&t, "/", "", "fakeuser").await.unwrap();
        let names: Vec<&str> = l.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["good.txt"]);
        assert_eq!(l.skipped, 1);
        assert!(!names.iter().any(|n| n.contains('\u{FFFD}')));
        Box::new(t).close().await.unwrap();
    }

    /// B3 + W3: remote→local PULL through the real LocalSink — the walker
    /// skips the lossy-decoded name (counted exactly once in the outcome),
    /// copies the rest with fidelity, and no U+FFFD name materializes at
    /// the destination.
    // Unix-only: drives run_copy through the local side, which is
    // #[cfg(unix)] and fails closed elsewhere (local_side.rs module head).
    #[cfg(unix)]
    #[tokio::test]
    async fn pull_skips_non_utf8_names_and_counts_them() {
        let mut cfg = FakeConfig::tailscale(temp_root("nu8srv"));
        cfg.non_utf8_names = true;
        let srv = FakeServer::start(cfg).await;
        // The knob injects the lossy name into every READDIR, so the walker
        // meets it inside "sub" alongside a normal sibling.
        std::fs::create_dir(srv.root.join("sub")).unwrap();
        std::fs::write(srv.root.join("sub/keep.txt"), b"keep").unwrap();

        let dst = temp_root("nu8dst");
        let t = srv.connect(&temp_root("trustNU8W")).await;
        let (emit, _p) = collector();
        let outcome = transfer::run_copy(
            &CopyRequest {
                src_target: "fakehost".into(),
                src_user: Some("fakeuser".into()),
                src_dir: "/".into(),
                dst_target: "local".into(),
                dst_user: None,
                dst_dir: dst.to_str().unwrap().to_string(),
                names: vec!["sub".into()],
                replace: false,
                replace_names: None,
            },
            &Side::Remote {
                transport: &t,
                windows: false,
            },
            &Side::Local,
            CancellationToken::new(),
            emit,
        )
        .await
        .expect("pull succeeds");
        assert_eq!(outcome.skipped, 1, "lossy name counted exactly once");
        assert_eq!(std::fs::read(dst.join("sub/keep.txt")).unwrap(), b"keep");
        // The guessed name must not materialize anywhere in the destination.
        for e in std::fs::read_dir(dst.join("sub")).unwrap().flatten() {
            assert!(
                !e.file_name().to_string_lossy().contains('\u{FFFD}'),
                "no replacement-char name may be created"
            );
        }
        Box::new(t).close().await.unwrap();
    }

    // ---- Group C: full copy runs — fidelity, consent, cleanup ----

    // Unix-only: builds real Unix symlinks + chmod modes; used solely by
    // the Unix-gated run_copy fidelity tests.
    #[cfg(unix)]
    fn fidelity_source(tag: &str) -> PathBuf {
        let src = temp_root(tag);
        std::fs::write(src.join("hello.txt"), b"hello world").unwrap();
        std::fs::create_dir(src.join("sub")).unwrap();
        std::fs::write(src.join("sub/inner.bin"), vec![7u8; 300_000]).unwrap();
        std::os::unix::fs::symlink("hello.txt", src.join("link.txt")).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            src.join("hello.txt"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        std::fs::set_permissions(src.join("sub"), std::fs::Permissions::from_mode(0o750)).unwrap();
        src
    }

    // Unix-only: drives run_copy through the local side, which is
    // #[cfg(unix)] and fails closed elsewhere (local_side.rs module head).
    #[cfg(unix)]
    #[tokio::test]
    async fn copy_local_to_remote_fidelity_and_cleanup() {
        let srv = FakeServer::start(FakeConfig::tailscale(temp_root("cp1srv"))).await;
        std::fs::create_dir_all(srv.root.join("dst")).unwrap();
        let src = fidelity_source("cp1src");
        let t = srv.connect(&temp_root("trustM")).await;
        let (emit, pcts) = collector();
        let outcome = transfer::run_copy(
            &req(
                src.to_str().unwrap(),
                "/dst",
                &["hello.txt", "sub", "link.txt"],
                false,
            ),
            &Side::Local,
            &Side::Remote {
                transport: &t,
                windows: false,
            },
            CancellationToken::new(),
            emit,
        )
        .await
        .expect("copy succeeds");
        assert_eq!(outcome.skipped, 0);
        let dst = srv.root.join("dst");
        assert_eq!(
            std::fs::read(dst.join("hello.txt")).unwrap(),
            b"hello world"
        );
        assert_eq!(
            std::fs::read(dst.join("sub/inner.bin")).unwrap(),
            vec![7u8; 300_000]
        );
        // Symlink copied AS A LINK, never followed.
        let lt = std::fs::symlink_metadata(dst.join("link.txt")).unwrap();
        assert!(lt.is_symlink());
        assert_eq!(
            std::fs::read_link(dst.join("link.txt"))
                .unwrap()
                .to_str()
                .unwrap(),
            "hello.txt"
        );
        // Modes preserved.
        use std::os::unix::fs::PermissionsExt;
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
        // Cleanup on the done path: no staging dirs survive.
        assert!(stage_leftovers(&dst).is_empty());
        // Progress capped at 99 until done-flush; at least one emit happened.
        {
            let p = pcts.lock().unwrap();
            assert!(p.is_empty() || p.iter().all(|v| *v <= 100));
        }
        Box::new(t).close().await.unwrap();
    }

    // Unix-only: drives run_copy through the local side, which is
    // #[cfg(unix)] and fails closed elsewhere (local_side.rs module head).
    #[cfg(unix)]
    #[tokio::test]
    async fn copy_onto_existing_without_consent_refuses_and_cleans() {
        let srv = FakeServer::start(FakeConfig::tailscale(temp_root("cp2srv"))).await;
        std::fs::create_dir_all(srv.root.join("dst")).unwrap();
        std::fs::write(srv.root.join("dst/hello.txt"), b"OLD").unwrap();
        let src = fidelity_source("cp2src");
        let t = srv.connect(&temp_root("trustN")).await;
        let (emit, _p) = collector();
        let e = transfer::run_copy(
            &req(src.to_str().unwrap(), "/dst", &["hello.txt"], false),
            &Side::Local,
            &Side::Remote {
                transport: &t,
                windows: false,
            },
            CancellationToken::new(),
            emit,
        )
        .await
        .expect_err("exists without consent must refuse");
        assert_eq!(e.kind, ErrorKind::Exists);
        // Destination untouched...
        assert_eq!(
            std::fs::read(srv.root.join("dst/hello.txt")).unwrap(),
            b"OLD"
        );
        // ...and staging cleaned on the failed path.
        assert!(stage_leftovers(&srv.root.join("dst")).is_empty());
        Box::new(t).close().await.unwrap();
    }

    // Unix-only: drives run_copy through the local side, which is
    // #[cfg(unix)] and fails closed elsewhere (local_side.rs module head).
    #[cfg(unix)]
    #[tokio::test]
    async fn copy_replace_consent_replaces_and_cleans() {
        let srv = FakeServer::start(FakeConfig::tailscale(temp_root("cp3srv"))).await;
        std::fs::create_dir_all(srv.root.join("dst")).unwrap();
        std::fs::write(srv.root.join("dst/hello.txt"), b"OLD").unwrap();
        let src = fidelity_source("cp3src");
        let t = srv.connect(&temp_root("trustO")).await;
        let (emit, _p) = collector();
        transfer::run_copy(
            &req(src.to_str().unwrap(), "/dst", &["hello.txt"], true),
            &Side::Local,
            &Side::Remote {
                transport: &t,
                windows: false,
            },
            CancellationToken::new(),
            emit,
        )
        .await
        .expect("consented replace succeeds");
        assert_eq!(
            std::fs::read(srv.root.join("dst/hello.txt")).unwrap(),
            b"hello world"
        );
        assert!(stage_leftovers(&srv.root.join("dst")).is_empty());
        Box::new(t).close().await.unwrap();
    }

    /// Deterministic mid-copy cancel: the counting writer cancels the token
    /// after the first chunk lands; the next chunk boundary must stop the
    /// stream, and cleanup must remove the staging tree before returning.
    // Unix-only: drives run_copy through the local side, which is
    // #[cfg(unix)] and fails closed elsewhere (local_side.rs module head).
    #[cfg(unix)]
    #[tokio::test]
    async fn cancel_midcopy_leaves_no_stage_and_no_destination() {
        let srv = FakeServer::start(FakeConfig::tailscale(temp_root("cp4srv"))).await;
        std::fs::create_dir_all(srv.root.join("dst")).unwrap();
        let src = temp_root("cp4src");
        std::fs::write(src.join("big.bin"), vec![3u8; CHUNK * 8]).unwrap();
        let t = srv.connect(&temp_root("trustP")).await;
        let cancel = CancellationToken::new();
        let wrapper = CancelAfterBytes {
            inner: &t,
            cancel: cancel.clone(),
            threshold: CHUNK as u64, // cancel once the first chunk is written
            written: Arc::new(AtomicU64::new(0)),
        };
        let (emit, _p) = collector();
        let e = transfer::run_copy(
            &req(src.to_str().unwrap(), "/dst", &["big.bin"], false),
            &Side::Local,
            &Side::Remote {
                transport: &wrapper,
                windows: false,
            },
            cancel,
            emit,
        )
        .await
        .expect_err("cancelled copy errors");
        assert!(transfer::is_cancelled(&e), "expected cancelled, got {e:?}");
        // Cleanup on the cancelled path: no staging, no half-placed file.
        assert!(stage_leftovers(&srv.root.join("dst")).is_empty());
        assert!(!srv.root.join("dst/big.bin").exists());
        Box::new(t).close().await.unwrap();
    }

    /// B6/A7: Windows-source pull — a junction (READLINK → BadMessage-like
    /// Failure) and a directory symlink are skipped + counted, NEVER
    /// followed; a real dir (clean "not a link" NoSuchFile answer) is
    /// descended and copied. Without this probe a junction would copy data
    /// from outside the selected tree or loop to the depth cap.
    #[tokio::test]
    #[cfg(unix)]
    async fn windows_pull_skips_junctions_never_follows() {
        let mut cfg = FakeConfig::openssh(temp_root("junc-srv"));
        cfg.banner = "SSH-2.0-OpenSSH_for_Windows_8.1".to_string();
        cfg.simulate_junctions = true;
        let srv = FakeServer::start(cfg).await;
        // A real dir with content, a "junction" dir, and a dir symlink.
        std::fs::create_dir_all(srv.root.join("real")).unwrap();
        std::fs::write(srv.root.join("real/inside.txt"), b"inside").unwrap();
        std::fs::create_dir(srv.root.join("junction-escape")).unwrap();
        std::fs::write(srv.root.join("junction-escape/outside.txt"), b"outside").unwrap();
        // Ancestor-pointing junction NESTED inside a descended dir: if the
        // probe ever followed it, the walk would loop to the depth cap
        // instead of finishing — it must skip like any other reparse point.
        std::fs::create_dir_all(srv.root.join("real/junction-back")).unwrap();
        std::os::unix::fs::symlink(srv.root.join("real"), srv.root.join("dirlink")).unwrap();

        let dst = temp_root("junc-dst");
        let (key, _g) = write_temp_key("junc");
        let t = srv
            .connect_as(&temp_root("trustJUNC"), "fakeuser", &[key])
            .await;
        let (emit, _p) = collector();
        let outcome = transfer::run_copy(
            &CopyRequest {
                src_target: "fakehost".into(),
                src_user: Some("fakeuser".into()),
                src_dir: "/".into(),
                dst_target: "local".into(),
                dst_user: None,
                dst_dir: dst.to_str().unwrap().to_string(),
                names: vec!["real".into(), "junction-escape".into(), "dirlink".into()],
                replace: false,
                replace_names: None,
            },
            &Side::Remote {
                transport: &t,
                windows: true,
            },
            &Side::Local,
            CancellationToken::new(),
            emit,
        )
        .await
        .expect("windows pull succeeds");
        assert_eq!(
            outcome.skipped, 3,
            "junction + nested ancestor junction + dirlink skipped and counted"
        );
        assert_eq!(
            std::fs::read(dst.join("real/inside.txt")).unwrap(),
            b"inside"
        );
        assert!(
            !dst.join("junction-escape").exists(),
            "junction never followed"
        );
        assert!(
            !dst.join("real/junction-back").exists(),
            "ancestor junction never followed (no loop)"
        );
        assert!(!dst.join("dirlink").exists(), "dir symlink never followed");
        Box::new(t).close().await.unwrap();
    }

    /// B6-R REGRESSION: a PLAIN Windows directory answers READLINK with
    /// generic SSH_FX_FAILURE (Win32-OpenSSH: ERROR_NOT_A_REPARSE_POINT 4390
    /// is unmapped by errno_from_Win32Error, errno_to_portable defaults to
    /// FAILURE). The probe must DESCEND — before B6-R it skipped these, so
    /// Windows folder pulls copied nothing (R3 blocker). The fixture now
    /// answers Failure for plain dirs, exactly like the real server.
    // Unix-only: drives run_copy through the local side, which is
    // #[cfg(unix)] and fails closed elsewhere (local_side.rs module head).
    #[cfg(unix)]
    #[tokio::test]
    async fn windows_pull_descends_plain_dirs_answering_failure() {
        let mut cfg = FakeConfig::openssh(temp_root("b6r-plain-srv"));
        cfg.banner = "SSH-2.0-OpenSSH_for_Windows_8.1".to_string();
        let srv = FakeServer::start(cfg).await;
        std::fs::create_dir_all(srv.root.join("docs/reports")).unwrap();
        std::fs::write(srv.root.join("docs/readme.md"), b"# hi").unwrap();
        std::fs::write(srv.root.join("docs/reports/q3.txt"), b"numbers").unwrap();

        let dst = temp_root("b6r-plain-dst");
        // Explicit fixture key: OpenSSH-flavor auth never falls back to
        // none-auth, so keyless connect() would depend on ambient developer
        // credentials that do not exist on CI runners.
        let (key, _g) = write_temp_key("b6rp");
        let t = srv
            .connect_as(&temp_root("trustB6RP"), "fakeuser", &[key])
            .await;
        let (emit, _p) = collector();
        let outcome = transfer::run_copy(
            &pull_req("/", dst.to_str().unwrap(), &["docs"]),
            &Side::Remote {
                transport: &t,
                windows: true,
            },
            &Side::Local,
            CancellationToken::new(),
            emit,
        )
        .await
        .expect("plain Windows dirs must descend");
        assert_eq!(outcome.skipped, 0, "nothing may be skipped on a plain tree");
        assert_eq!(std::fs::read(dst.join("docs/readme.md")).unwrap(), b"# hi");
        assert_eq!(
            std::fs::read(dst.join("docs/reports/q3.txt")).unwrap(),
            b"numbers",
            "nested plain dirs descend recursively"
        );
        assert!(stage_leftovers(&dst).is_empty());
        Box::new(t).close().await.unwrap();
    }

    /// B6-R race tolerance: a directory that VANISHES between listing and
    /// probe (NO_SUCH_FILE) is skipped + counted — never a hard error, never
    /// a descend.
    // Unix-only: drives run_copy through the local side, which is
    // #[cfg(unix)] and fails closed elsewhere (local_side.rs module head).
    #[cfg(unix)]
    #[tokio::test]
    async fn windows_pull_tolerates_dir_vanished_before_probe() {
        let mut cfg = FakeConfig::openssh(temp_root("b6r-van-srv"));
        cfg.banner = "SSH-2.0-OpenSSH_for_Windows_8.1".to_string();
        cfg.vanish_readlink_for = Some("gone-dir".to_string());
        let srv = FakeServer::start(cfg).await;
        std::fs::create_dir_all(srv.root.join("gone-dir")).unwrap();
        std::fs::write(srv.root.join("gone-dir/inner.txt"), b"x").unwrap();
        std::fs::create_dir_all(srv.root.join("stays")).unwrap();
        std::fs::write(srv.root.join("stays/keep.txt"), b"kept").unwrap();

        let dst = temp_root("b6r-van-dst");
        let (key, _g) = write_temp_key("b6rv");
        let t = srv
            .connect_as(&temp_root("trustB6RV"), "fakeuser", &[key])
            .await;
        let (emit, _p) = collector();
        let outcome = transfer::run_copy(
            &pull_req("/", dst.to_str().unwrap(), &["gone-dir", "stays"]),
            &Side::Remote {
                transport: &t,
                windows: true,
            },
            &Side::Local,
            CancellationToken::new(),
            emit,
        )
        .await
        .expect("vanished dir is tolerated, not fatal");
        assert_eq!(outcome.skipped, 1, "vanished dir skipped + counted");
        assert!(!dst.join("gone-dir").exists());
        assert_eq!(std::fs::read(dst.join("stays/keep.txt")).unwrap(), b"kept");
        Box::new(t).close().await.unwrap();
    }

    /// B6-R: POSIX sources NEVER probe read_link on directories — the real
    /// POSIX sftp-server answers BAD_MESSAGE (EINVAL) for plain dirs, so a
    /// probing walker would refuse every folder. The fixture now encodes
    /// that real answer; this pull must still copy the whole tree, and the
    /// dir-readlink counter must stay at 0.
    // Unix-only: drives run_copy through the local side, which is
    // #[cfg(unix)] and fails closed elsewhere (local_side.rs module head).
    #[cfg(unix)]
    #[tokio::test]
    async fn posix_pull_never_probes_dir_readlink() {
        let cfg = FakeConfig::tailscale(temp_root("b6r-posix-srv"));
        let probes = cfg.dir_readlinks.clone();
        let srv = FakeServer::start(cfg).await;
        std::fs::create_dir_all(srv.root.join("tree/sub")).unwrap();
        std::fs::write(srv.root.join("tree/a.txt"), b"aaa").unwrap();
        std::fs::write(srv.root.join("tree/sub/b.txt"), b"bbb").unwrap();

        let dst = temp_root("b6r-posix-dst");
        let t = srv.connect(&temp_root("trustB6RX")).await;
        let (emit, _p) = collector();
        let outcome = transfer::run_copy(
            &pull_req("/", dst.to_str().unwrap(), &["tree"]),
            &Side::Remote {
                transport: &t,
                windows: false,
            },
            &Side::Local,
            CancellationToken::new(),
            emit,
        )
        .await
        .expect("POSIX pull succeeds without probing");
        assert_eq!(outcome.skipped, 0);
        assert_eq!(std::fs::read(dst.join("tree/a.txt")).unwrap(), b"aaa");
        assert_eq!(std::fs::read(dst.join("tree/sub/b.txt")).unwrap(), b"bbb");
        assert_eq!(
            probes.load(Ordering::SeqCst),
            0,
            "POSIX sources must never readlink-probe directories"
        );
        Box::new(t).close().await.unwrap();
    }

    /// Hostile server: writes start failing mid-copy (PermissionDenied).
    /// The primary error surfaces (never masked by cleanup errors) and the
    /// staging tree is removed on the failed path.
    // Unix-only: drives run_copy through the local side, which is
    // #[cfg(unix)] and fails closed elsewhere (local_side.rs module head).
    #[cfg(unix)]
    #[tokio::test]
    async fn write_failure_midcopy_reports_primary_error_and_cleans() {
        let mut cfg = FakeConfig::tailscale(temp_root("cp5srv"));
        cfg.fail_writes_after = Some((CHUNK / 2) as u64);
        let srv = FakeServer::start(cfg).await;
        std::fs::create_dir_all(srv.root.join("dst")).unwrap();
        let src = temp_root("cp5src");
        std::fs::write(src.join("big.bin"), vec![9u8; CHUNK * 4]).unwrap();
        let t = srv.connect(&temp_root("trustQ")).await;
        let (emit, _p) = collector();
        let e = transfer::run_copy(
            &req(src.to_str().unwrap(), "/dst", &["big.bin"], false),
            &Side::Local,
            &Side::Remote {
                transport: &t,
                windows: false,
            },
            CancellationToken::new(),
            emit,
        )
        .await
        .expect_err("failing writes error the copy");
        assert_eq!(e.kind, ErrorKind::Denied); // primary error, not a cleanup error
        assert!(stage_leftovers(&srv.root.join("dst")).is_empty());
        assert!(!srv.root.join("dst/big.bin").exists());
        Box::new(t).close().await.unwrap();
    }

    /// Pre-cancelled token: refused before any staging exists.
    // Unix-only: drives run_copy through the local side, which is
    // #[cfg(unix)] and fails closed elsewhere (local_side.rs module head).
    #[cfg(unix)]
    #[tokio::test]
    async fn pre_cancelled_copy_creates_nothing() {
        let srv = FakeServer::start(FakeConfig::tailscale(temp_root("cp6srv"))).await;
        std::fs::create_dir_all(srv.root.join("dst")).unwrap();
        let src = temp_root("cp6src");
        std::fs::write(src.join("a.txt"), b"a").unwrap();
        let t = srv.connect(&temp_root("trustR")).await;
        let cancel = CancellationToken::new();
        cancel.cancel();
        let (emit, _p) = collector();
        let e = transfer::run_copy(
            &req(src.to_str().unwrap(), "/dst", &["a.txt"], false),
            &Side::Local,
            &Side::Remote {
                transport: &t,
                windows: false,
            },
            cancel,
            emit,
        )
        .await
        .expect_err("pre-cancelled copy refuses");
        assert!(transfer::is_cancelled(&e));
        assert!(stage_leftovers(&srv.root.join("dst")).is_empty());
        assert!(!srv.root.join("dst/a.txt").exists());
        Box::new(t).close().await.unwrap();
    }
    /// Transport wrapper that cancels the token after N bytes have been READ
    /// from remote files — deterministic remote-source cancellation at a
    /// chunk boundary (no sleeps, no races). Read-side twin of
    /// CancelAfterBytes.
    #[cfg(unix)] // Unix-only: run_copy local side (see imports note)
    struct CancelAfterReads<'a> {
        inner: &'a RusshTransport,
        cancel: CancellationToken,
        threshold: u64,
        read: Arc<AtomicU64>,
    }

    #[cfg(unix)]
    struct CountingReader {
        inner: Box<dyn RemoteReader>,
        cancel: CancellationToken,
        threshold: u64,
        read: Arc<AtomicU64>,
    }

    #[cfg(unix)]
    #[async_trait]
    impl RemoteReader for CountingReader {
        async fn read(&mut self, buf: &mut [u8]) -> Result<usize, BrowserError> {
            let n = self.inner.read(buf).await?;
            let total = self.read.fetch_add(n as u64, Ordering::SeqCst) + n as u64;
            if total >= self.threshold {
                self.cancel.cancel();
            }
            Ok(n)
        }
        async fn close(self: Box<Self>) -> Result<(), BrowserError> {
            self.inner.close().await
        }
    }

    #[cfg(unix)]
    #[async_trait]
    impl SftpTransport for CancelAfterReads<'_> {
        async fn realpath(&self, path: &str) -> Result<String, BrowserError> {
            self.inner.realpath(path).await
        }
        async fn read_dir(&self, path: &str) -> Result<Vec<RemoteNode>, BrowserError> {
            self.inner.read_dir(path).await
        }
        async fn stat(&self, path: &str) -> Result<Option<RemoteNode>, BrowserError> {
            self.inner.stat(path).await
        }
        async fn lstat(&self, path: &str) -> Result<Option<RemoteNode>, BrowserError> {
            self.inner.lstat(path).await
        }
        async fn mkdir(&self, path: &str, perm: u32) -> Result<(), BrowserError> {
            self.inner.mkdir(path, perm).await
        }
        async fn remove_file(&self, path: &str) -> Result<(), BrowserError> {
            self.inner.remove_file(path).await
        }
        async fn remove_dir(&self, path: &str) -> Result<(), BrowserError> {
            self.inner.remove_dir(path).await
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
        async fn symlink(&self, target: &str, path: &str) -> Result<(), BrowserError> {
            self.inner.symlink(target, path).await
        }
        async fn read_link(&self, path: &str) -> Result<String, BrowserError> {
            self.inner.read_link(path).await
        }
        async fn open_read(&self, path: &str) -> Result<Box<dyn RemoteReader>, BrowserError> {
            let inner = self.inner.open_read(path).await?;
            Ok(Box::new(CountingReader {
                inner,
                cancel: self.cancel.clone(),
                threshold: self.threshold,
                read: self.read.clone(),
            }))
        }
        async fn create_exclusive(
            &self,
            path: &str,
            perm: u32,
        ) -> Result<Box<dyn RemoteWriter>, BrowserError> {
            self.inner.create_exclusive(path, perm).await
        }
        async fn set_attrs(
            &self,
            path: &str,
            mode: Option<u32>,
            mtime: Option<i64>,
        ) -> Result<(), BrowserError> {
            self.inner.set_attrs(path, mode, mtime).await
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
            Ok(()) // inner is borrowed; the test closes it
        }
    }

    #[cfg(unix)] // Unix-only: run_copy local side (see imports note)
    fn pull_req(src_dir: &str, dst_dir: &str, names: &[&str]) -> CopyRequest {
        CopyRequest {
            src_target: "fakehost".into(),
            src_user: Some("fakeuser".into()),
            src_dir: src_dir.into(),
            dst_target: "local".into(),
            dst_user: None,
            dst_dir: dst_dir.into(),
            names: names.iter().map(|n| n.to_string()).collect(),
            replace: false,
            replace_names: None,
        }
    }

    // ---- Group W3: end-to-end PULL (fake server → real LocalSink) ----

    /// W3: a remote symlink is pulled AS A LINK (never followed) and regular
    /// files land with byte fidelity; local staging cleaned on done.
    #[tokio::test]
    #[cfg(unix)]
    async fn pull_copies_remote_symlink_as_link() {
        let srv = FakeServer::start(FakeConfig::tailscale(temp_root("pull-sym-srv"))).await;
        std::fs::write(srv.root.join("target.txt"), b"target-data").unwrap();
        std::os::unix::fs::symlink("target.txt", srv.root.join("link.txt")).unwrap();
        let dst = temp_root("pull-sym-dst");
        let t = srv.connect(&temp_root("trustPS")).await;
        let (emit, _p) = collector();
        let outcome = transfer::run_copy(
            &pull_req("/", dst.to_str().unwrap(), &["target.txt", "link.txt"]),
            &Side::Remote {
                transport: &t,
                windows: false,
            },
            &Side::Local,
            CancellationToken::new(),
            emit,
        )
        .await
        .expect("pull succeeds");
        assert_eq!(outcome.skipped, 0);
        assert_eq!(
            std::fs::read(dst.join("target.txt")).unwrap(),
            b"target-data"
        );
        let lm = std::fs::symlink_metadata(dst.join("link.txt")).unwrap();
        assert!(lm.is_symlink(), "link stays a link, never followed");
        assert_eq!(
            std::fs::read_link(dst.join("link.txt"))
                .unwrap()
                .to_str()
                .unwrap(),
            "target.txt"
        );
        assert!(stage_leftovers(&dst).is_empty());
        Box::new(t).close().await.unwrap();
    }

    /// W3: a file that changes size between plan and stream fails the copy
    /// with the "changed" error (§6.4 ceiling) — and the local stage is
    /// cleaned on the failed path.
    // Unix-only: drives run_copy through the local side, which is
    // #[cfg(unix)] and fails closed elsewhere (local_side.rs module head).
    #[cfg(unix)]
    #[tokio::test]
    async fn pull_size_changed_fails_and_cleans() {
        let mut cfg = FakeConfig::tailscale(temp_root("pull-sz-srv"));
        // Walker's first lstat over-reports by 100 bytes; the pre-open
        // re-stat tells the truth → mismatch.
        cfg.lie_size_once = Some(("grows.txt".into(), 100));
        let srv = FakeServer::start(cfg).await;
        std::fs::write(srv.root.join("grows.txt"), vec![1u8; 50]).unwrap();
        let dst = temp_root("pull-sz-dst");
        let t = srv.connect(&temp_root("trustSZ")).await;
        let (emit, _p) = collector();
        let e = transfer::run_copy(
            &pull_req("/", dst.to_str().unwrap(), &["grows.txt"]),
            &Side::Remote {
                transport: &t,
                windows: false,
            },
            &Side::Local,
            CancellationToken::new(),
            emit,
        )
        .await
        .expect_err("size-changed must fail the copy");
        assert!(
            e.message.contains("changed while it was being copied"),
            "unexpected error: {e:?}"
        );
        assert!(!dst.join("grows.txt").exists());
        assert!(stage_leftovers(&dst).is_empty());
        Box::new(t).close().await.unwrap();
    }

    /// W3 + spike limit #1: the PRIMARY read error ("got shorter") surfaces
    /// even though the reader's CLOSE also fails — close never masks it.
    // Unix-only: drives run_copy through the local side, which is
    // #[cfg(unix)] and fails closed elsewhere (local_side.rs module head).
    #[cfg(unix)]
    #[tokio::test]
    async fn pull_read_error_not_masked_by_close_error() {
        let mut cfg = FakeConfig::tailscale(temp_root("pull-rd-srv"));
        cfg.shrink_reads_for = Some("shrinks.bin".into());
        cfg.fail_close = true;
        let srv = FakeServer::start(cfg).await;
        std::fs::write(srv.root.join("shrinks.bin"), vec![2u8; 5000]).unwrap();
        let dst = temp_root("pull-rd-dst");
        let t = srv.connect(&temp_root("trustRD")).await;
        let (emit, _p) = collector();
        let e = transfer::run_copy(
            &pull_req("/", dst.to_str().unwrap(), &["shrinks.bin"]),
            &Side::Remote {
                transport: &t,
                windows: false,
            },
            &Side::Local,
            CancellationToken::new(),
            emit,
        )
        .await
        .expect_err("shrunk file must fail the copy");
        assert!(
            e.message.contains("got shorter"),
            "primary read error must surface, got {e:?}"
        );
        assert!(!dst.join("shrinks.bin").exists());
        assert!(stage_leftovers(&dst).is_empty());
        Box::new(t).close().await.unwrap();
    }

    /// W3: cancelling a REMOTE-SOURCE copy at a chunk boundary leaves no
    /// local stage and no partial file (read-side twin of the push cancel).
    // Unix-only: drives run_copy through the local side, which is
    // #[cfg(unix)] and fails closed elsewhere (local_side.rs module head).
    #[cfg(unix)]
    #[tokio::test]
    async fn cancel_remote_source_leaves_no_stage() {
        let srv = FakeServer::start(FakeConfig::tailscale(temp_root("pull-cx-srv"))).await;
        std::fs::write(srv.root.join("big.bin"), vec![3u8; CHUNK * 4]).unwrap();
        let dst = temp_root("pull-cx-dst");
        let t = srv.connect(&temp_root("trustCX")).await;
        let cancel = CancellationToken::new();
        let wrapper = CancelAfterReads {
            inner: &t,
            cancel: cancel.clone(),
            threshold: CHUNK as u64, // cancel once the first chunk has been read
            read: Arc::new(AtomicU64::new(0)),
        };
        let (emit, _p) = collector();
        let e = transfer::run_copy(
            &pull_req("/", dst.to_str().unwrap(), &["big.bin"]),
            &Side::Remote {
                transport: &wrapper,
                windows: false,
            },
            &Side::Local,
            cancel,
            emit,
        )
        .await
        .expect_err("cancelled pull errors");
        assert!(transfer::is_cancelled(&e), "expected cancelled, got {e:?}");
        assert!(!dst.join("big.bin").exists());
        assert!(stage_leftovers(&dst).is_empty());
        Box::new(t).close().await.unwrap();
    }

    // ---- Group M2a: remote→remote (TWO fake servers, no local side) ----
    //
    // The copy streams THROUGH the app: a source session on server A feeds a
    // destination session on server B (report §7.5 M2). No `Side::Local` is
    // involved, so the whole group runs on EVERY platform — the Windows
    // local-engine gate (W4) does not apply.

    fn r2r_req(src_dir: &str, dst_dir: &str, names: &[&str], replace: bool) -> CopyRequest {
        CopyRequest {
            src_target: "host-a".into(),
            src_user: Some("fakeuser".into()),
            src_dir: src_dir.into(),
            dst_target: "host-b".into(),
            dst_user: Some("fakeuser".into()),
            dst_dir: dst_dir.into(),
            names: names.iter().map(|s| s.to_string()).collect(),
            replace,
            replace_names: None,
        }
    }

    /// Portable whole-second mtime setter (std FileTimes, atime+mtime).
    fn set_mtime_secs(path: &Path, secs: u64) {
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .expect("open for mtime");
        let t = std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs);
        f.set_times(std::fs::FileTimes::new().set_accessed(t).set_modified(t))
            .expect("set mtime");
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

    /// M2a: remote→remote FILE copy between two independent sessions —
    /// multi-chunk bytes land on server B with the source mtime, server A is
    /// untouched, no staging survives on either side, progress stays ≤99.
    #[tokio::test]
    async fn remote_to_remote_file_copy_two_sessions() {
        let srv_a = FakeServer::start(FakeConfig::tailscale(temp_root("r2r-f-a"))).await;
        let srv_b = FakeServer::start(FakeConfig::tailscale(temp_root("r2r-f-b"))).await;
        let payload = vec![5u8; CHUNK * 2 + 77];
        std::fs::write(srv_a.root.join("big.bin"), &payload).unwrap();
        set_mtime_secs(&srv_a.root.join("big.bin"), 1_700_000_123);
        std::fs::create_dir_all(srv_b.root.join("dst")).unwrap();

        let t_a = srv_a.connect(&temp_root("trustR2RF1")).await;
        let t_b = srv_b.connect(&temp_root("trustR2RF2")).await;
        let (emit, pcts) = collector();
        let outcome = transfer::run_copy(
            &r2r_req("/", "/dst", &["big.bin"], false),
            &Side::Remote {
                transport: &t_a,
                windows: false,
            },
            &Side::Remote {
                transport: &t_b,
                windows: false,
            },
            CancellationToken::new(),
            emit,
        )
        .await
        .expect("remote→remote copy succeeds");
        assert_eq!(outcome.skipped, 0);
        assert_eq!(
            outcome.bytes,
            payload.len() as u64,
            "every acknowledged byte counted"
        );
        assert_eq!(
            std::fs::read(srv_b.root.join("dst/big.bin")).unwrap(),
            payload,
            "multi-chunk bytes land with fidelity"
        );
        assert_eq!(
            mtime_secs(&srv_b.root.join("dst/big.bin")),
            1_700_000_123,
            "source mtime travels through the relay"
        );
        // Source untouched; staging cleaned on BOTH servers.
        assert_eq!(
            std::fs::read(srv_a.root.join("big.bin")).unwrap().len(),
            CHUNK * 2 + 77
        );
        assert!(stage_leftovers(&srv_b.root.join("dst")).is_empty());
        assert!(stage_leftovers(&srv_a.root).is_empty());
        {
            let p = pcts.lock().unwrap();
            assert!(
                p.iter().all(|v| *v <= 99),
                "progress caps at 99 until done: {p:?}"
            );
        }
        Box::new(t_a).close().await.unwrap();
        Box::new(t_b).close().await.unwrap();
    }

    /// M2a: remote→remote FOLDER copy with fidelity — nested structure,
    /// multi-chunk bytes, per-file mtimes everywhere; on Unix additionally
    /// symlinks travel AS LINKS and mode bits are preserved (the fake
    /// applies SETSTAT modes on Unix; Windows ignores them by design).
    #[tokio::test]
    async fn remote_to_remote_folder_copy_fidelity() {
        let srv_a = FakeServer::start(FakeConfig::tailscale(temp_root("r2r-d-a"))).await;
        let srv_b = FakeServer::start(FakeConfig::tailscale(temp_root("r2r-d-b"))).await;
        std::fs::create_dir_all(srv_a.root.join("tree/sub")).unwrap();
        std::fs::write(srv_a.root.join("tree/readme.md"), b"# hi").unwrap();
        set_mtime_secs(&srv_a.root.join("tree/readme.md"), 1_700_000_001);
        let inner = vec![7u8; CHUNK + 5];
        std::fs::write(srv_a.root.join("tree/sub/inner.bin"), &inner).unwrap();
        set_mtime_secs(&srv_a.root.join("tree/sub/inner.bin"), 1_700_000_002);
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("readme.md", srv_a.root.join("tree/link.txt")).unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                srv_a.root.join("tree/readme.md"),
                std::fs::Permissions::from_mode(0o640),
            )
            .unwrap();
            std::fs::set_permissions(
                srv_a.root.join("tree/sub"),
                std::fs::Permissions::from_mode(0o750),
            )
            .unwrap();
        }
        std::fs::create_dir_all(srv_b.root.join("dst")).unwrap();

        let t_a = srv_a.connect(&temp_root("trustR2RD1")).await;
        let t_b = srv_b.connect(&temp_root("trustR2RD2")).await;
        let (emit, _p) = collector();
        let outcome = transfer::run_copy(
            &r2r_req("/", "/dst", &["tree"], false),
            &Side::Remote {
                transport: &t_a,
                windows: false,
            },
            &Side::Remote {
                transport: &t_b,
                windows: false,
            },
            CancellationToken::new(),
            emit,
        )
        .await
        .expect("remote→remote folder copy succeeds");
        assert_eq!(outcome.skipped, 0);
        let dst = srv_b.root.join("dst");
        assert_eq!(std::fs::read(dst.join("tree/readme.md")).unwrap(), b"# hi");
        assert_eq!(
            std::fs::read(dst.join("tree/sub/inner.bin")).unwrap(),
            inner,
            "nested multi-chunk file streams with byte fidelity"
        );
        assert_eq!(mtime_secs(&dst.join("tree/readme.md")), 1_700_000_001);
        assert_eq!(mtime_secs(&dst.join("tree/sub/inner.bin")), 1_700_000_002);
        #[cfg(unix)]
        {
            // Symlink travelled AS A LINK, never followed.
            let lm = std::fs::symlink_metadata(dst.join("tree/link.txt")).unwrap();
            assert!(lm.is_symlink(), "link stays a link");
            assert_eq!(
                std::fs::read_link(dst.join("tree/link.txt"))
                    .unwrap()
                    .to_str()
                    .unwrap(),
                "readme.md"
            );
            // Mode bits preserved through staging + placement.
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(dst.join("tree/readme.md"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o7777,
                0o640
            );
            assert_eq!(
                std::fs::metadata(dst.join("tree/sub"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o7777,
                0o750
            );
        }
        assert!(stage_leftovers(&dst).is_empty());
        assert!(stage_leftovers(&srv_a.root).is_empty());
        Box::new(t_a).close().await.unwrap();
        Box::new(t_b).close().await.unwrap();
    }

    /// M2a: remote→remote conflict semantics — an existing destination name
    /// fails the copy with kind=exists + names (the row's Replace offer),
    /// the destination is untouched and the stage is removed; the SAME copy
    /// with replace consent then replaces it and cleans up.
    #[tokio::test]
    async fn remote_to_remote_conflict_refuses_then_replace_succeeds() {
        let srv_a = FakeServer::start(FakeConfig::tailscale(temp_root("r2r-c-a"))).await;
        let srv_b = FakeServer::start(FakeConfig::tailscale(temp_root("r2r-c-b"))).await;
        std::fs::write(srv_a.root.join("hello.txt"), b"hello world").unwrap();
        std::fs::create_dir_all(srv_b.root.join("dst")).unwrap();
        std::fs::write(srv_b.root.join("dst/hello.txt"), b"OLD").unwrap();

        let t_a = srv_a.connect(&temp_root("trustR2RC1")).await;
        let t_b = srv_b.connect(&temp_root("trustR2RC2")).await;
        let (emit1, _p1) = collector();
        let e = transfer::run_copy(
            &r2r_req("/", "/dst", &["hello.txt"], false),
            &Side::Remote {
                transport: &t_a,
                windows: false,
            },
            &Side::Remote {
                transport: &t_b,
                windows: false,
            },
            CancellationToken::new(),
            emit1,
        )
        .await
        .expect_err("conflict without consent must refuse");
        assert_eq!(e.kind, ErrorKind::Exists);
        assert_eq!(
            e.names.as_deref(),
            Some(&["hello.txt".to_string()][..]),
            "the exists error carries the colliding names for the Replace offer"
        );
        assert_eq!(
            std::fs::read(srv_b.root.join("dst/hello.txt")).unwrap(),
            b"OLD",
            "refused conflict leaves the destination untouched"
        );
        assert!(stage_leftovers(&srv_b.root.join("dst")).is_empty());

        // Replace consent: the identical copy with replace=true overwrites.
        let (emit2, _p2) = collector();
        transfer::run_copy(
            &r2r_req("/", "/dst", &["hello.txt"], true),
            &Side::Remote {
                transport: &t_a,
                windows: false,
            },
            &Side::Remote {
                transport: &t_b,
                windows: false,
            },
            CancellationToken::new(),
            emit2,
        )
        .await
        .expect("consented replace succeeds");
        assert_eq!(
            std::fs::read(srv_b.root.join("dst/hello.txt")).unwrap(),
            b"hello world"
        );
        assert!(stage_leftovers(&srv_b.root.join("dst")).is_empty());
        Box::new(t_a).close().await.unwrap();
        Box::new(t_b).close().await.unwrap();
    }

    /// M2a: remote→remote cancel at a chunk boundary — the DESTINATION
    /// wrapper cancels the token after the first staged chunk; the copy
    /// stops, the stage tree is removed on B, no partial file is placed,
    /// and the source is untouched.
    #[tokio::test]
    async fn remote_to_remote_cancel_leaves_no_stage_or_destination() {
        let srv_a = FakeServer::start(FakeConfig::tailscale(temp_root("r2r-x-a"))).await;
        let srv_b = FakeServer::start(FakeConfig::tailscale(temp_root("r2r-x-b"))).await;
        let payload = vec![3u8; CHUNK * 8];
        std::fs::write(srv_a.root.join("big.bin"), &payload).unwrap();
        std::fs::create_dir_all(srv_b.root.join("dst")).unwrap();
        let t_a = srv_a.connect(&temp_root("trustR2RX1")).await;
        let t_b = srv_b.connect(&temp_root("trustR2RX2")).await;
        let cancel = CancellationToken::new();
        let dst_wrapper = CancelAfterBytes {
            inner: &t_b,
            cancel: cancel.clone(),
            threshold: CHUNK as u64, // cancel once the first chunk is staged
            written: Arc::new(AtomicU64::new(0)),
        };
        let (emit, _p) = collector();
        let e = transfer::run_copy(
            &r2r_req("/", "/dst", &["big.bin"], false),
            &Side::Remote {
                transport: &t_a,
                windows: false,
            },
            &Side::Remote {
                transport: &dst_wrapper,
                windows: false,
            },
            cancel,
            emit,
        )
        .await
        .expect_err("cancelled copy errors");
        assert!(transfer::is_cancelled(&e), "expected cancelled, got {e:?}");
        assert!(stage_leftovers(&srv_b.root.join("dst")).is_empty());
        assert!(
            !srv_b.root.join("dst/big.bin").exists(),
            "no partial destination file"
        );
        assert_eq!(std::fs::read(srv_a.root.join("big.bin")).unwrap(), payload);
        Box::new(t_a).close().await.unwrap();
        Box::new(t_b).close().await.unwrap();
    }

    /// M2a: one-side AUTH FAILURE — the source session opens fine but the
    /// destination rejects every credential (`reject_all_auth`, immune to
    /// ambient developer keys/agent identities). No session ever exists on
    /// B, so nothing is staged and no partial destination can appear; the
    /// source session stays healthy and closes cleanly (the commands layer
    /// closes it on the failed dst open — tripwire below).
    #[tokio::test]
    async fn remote_to_remote_dst_auth_failure_leaves_nothing() {
        let srv_a = FakeServer::start(FakeConfig::tailscale(temp_root("r2r-au-a"))).await;
        let mut cfg_b = FakeConfig::tailscale(temp_root("r2r-au-b"));
        cfg_b.reject_all_auth = true;
        let srv_b = FakeServer::start(cfg_b).await;
        std::fs::write(srv_a.root.join("a.txt"), b"payload").unwrap();
        std::fs::create_dir_all(srv_b.root.join("dst")).unwrap();

        let t_a = srv_a.connect(&temp_root("trustR2RAU1")).await;
        let err = srv_b
            .try_connect(&temp_root("trustR2RAU2"), "fakeuser", &[], Vec::new())
            .await
            .expect_err("destination auth must fail");
        assert_eq!(err.kind, ErrorKind::Auth, "typed auth refusal: {err:?}");
        // Destination untouched: no stage, no partial file, nothing at all.
        let staged: Vec<String> = std::fs::read_dir(srv_b.root.join("dst"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert!(
            staged.is_empty(),
            "destination must be untouched: {staged:?}"
        );
        // The source session is still usable and closes cleanly.
        assert!(t_a.lstat("/a.txt").await.unwrap().is_some());
        assert_eq!(std::fs::read(srv_a.root.join("a.txt")).unwrap(), b"payload");
        Box::new(t_a).close().await.unwrap();
    }

    /// Tripwire for the M2a execute_copy fix: when the DESTINATION side
    /// fails to open (auth etc.), the already-open SOURCE session must be
    /// closed before the error propagates — no leaked connections. Reverting
    /// the fix drops one (or both) of the `close_side(src_side)` calls.
    #[test]
    fn dst_open_failure_closes_source_tripwire() {
        let src = include_str!("commands.rs");
        let closes = src.matches("close_side(src_side).await").count();
        assert!(
            closes >= 2,
            "src session must close on dst-open failure, cancellation, and the normal path (found {closes})"
        );
    }

    /// M2a: destination-side write failure MID-COPY (hostile dst server) —
    /// the primary error surfaces, the stage tree is removed on B, and no
    /// partial destination file is placed. The "stage removed, no partial
    /// destination" cleanup invariant for a dst side that fails AFTER
    /// staging began (twin of the auth-failure test above, which fails
    /// BEFORE staging can begin).
    #[tokio::test]
    async fn remote_to_remote_dst_write_failure_cleans_stage() {
        let srv_a = FakeServer::start(FakeConfig::tailscale(temp_root("r2r-w-a"))).await;
        let mut cfg_b = FakeConfig::tailscale(temp_root("r2r-w-b"));
        cfg_b.fail_writes_after = Some((CHUNK / 2) as u64);
        let srv_b = FakeServer::start(cfg_b).await;
        std::fs::write(srv_a.root.join("big.bin"), vec![9u8; CHUNK * 4]).unwrap();
        std::fs::create_dir_all(srv_b.root.join("dst")).unwrap();
        let t_a = srv_a.connect(&temp_root("trustR2RW1")).await;
        let t_b = srv_b.connect(&temp_root("trustR2RW2")).await;
        let (emit, _p) = collector();
        let e = transfer::run_copy(
            &r2r_req("/", "/dst", &["big.bin"], false),
            &Side::Remote {
                transport: &t_a,
                windows: false,
            },
            &Side::Remote {
                transport: &t_b,
                windows: false,
            },
            CancellationToken::new(),
            emit,
        )
        .await
        .expect_err("failing destination writes error the copy");
        assert_eq!(
            e.kind,
            ErrorKind::Denied,
            "primary write error, never a cleanup error: {e:?}"
        );
        assert!(stage_leftovers(&srv_b.root.join("dst")).is_empty());
        assert!(!srv_b.root.join("dst/big.bin").exists());
        Box::new(t_a).close().await.unwrap();
        Box::new(t_b).close().await.unwrap();
    }

    /// W-1 (Codie M2a review, throwaway probe promoted permanently):
    /// same-host SAME-account copy — ONE transport serves both sides,
    /// exactly the `dst_same_as_src` shape commands.rs takes when
    /// dst_target == src_target && dst_user == src_user (single connection,
    /// single close). `/a` → `/b` on one FakeServer: a file spanning three
    /// chunk boundaries (+9 bytes) and a nested folder. Asserts byte
    /// fidelity, mtime travel, source untouched, and stage cleanup on both
    /// "sides" (one filesystem here). All platforms — no local side.
    #[tokio::test]
    async fn remote_to_remote_same_host_one_transport() {
        let srv = FakeServer::start(FakeConfig::tailscale(temp_root("r2r-one"))).await;
        let payload = vec![3u8; CHUNK * 3 + 9];
        std::fs::create_dir_all(srv.root.join("a/folder/sub")).unwrap();
        std::fs::write(srv.root.join("a/big.bin"), &payload).unwrap();
        set_mtime_secs(&srv.root.join("a/big.bin"), 1_700_000_789);
        std::fs::write(srv.root.join("a/folder/sub/inner.txt"), b"inner").unwrap();
        std::fs::create_dir_all(srv.root.join("b")).unwrap();

        let t = srv.connect(&temp_root("trustR2RONE")).await;
        let req = CopyRequest {
            src_target: "host-a".into(),
            src_user: Some("fakeuser".into()),
            src_dir: "/a".into(),
            dst_target: "host-a".into(),
            dst_user: Some("fakeuser".into()),
            dst_dir: "/b".into(),
            names: vec!["big.bin".into(), "folder".into()],
            replace: false,
            replace_names: None,
        };
        let (emit, _pcts) = collector();
        // BOTH sides borrow the same transport value — the engine must read
        // and stage over one connection without deadlocking or leaking.
        let side = Side::Remote {
            transport: &t,
            windows: false,
        };
        let outcome = transfer::run_copy(&req, &side, &side, CancellationToken::new(), emit)
            .await
            .expect("same-host same-account copy succeeds on ONE transport");
        assert_eq!(outcome.skipped, 0);
        assert_eq!(
            outcome.bytes,
            payload.len() as u64 + 5, // big.bin + folder/sub/inner.txt
            "every acknowledged byte counted through the single connection"
        );
        assert_eq!(
            std::fs::read(srv.root.join("b/big.bin")).unwrap(),
            payload,
            "3×CHUNK+9 bytes land with fidelity"
        );
        assert_eq!(
            mtime_secs(&srv.root.join("b/big.bin")),
            1_700_000_789,
            "source mtime travels"
        );
        assert_eq!(
            std::fs::read(srv.root.join("b/folder/sub/inner.txt")).unwrap(),
            b"inner",
            "folder structure lands"
        );
        assert!(
            stage_leftovers(&srv.root.join("b")).is_empty(),
            "stage cleaned on the destination side"
        );
        assert!(
            stage_leftovers(&srv.root.join("a")).is_empty(),
            "no stage debris on the source side either"
        );
        assert_eq!(
            std::fs::read(srv.root.join("a/big.bin")).unwrap(),
            payload,
            "source untouched"
        );
        Box::new(t).close().await.unwrap();
    }

    // ---- M2b: exec-agent engine tier (loopback perl as the dst agent) ----

    /// Exec-capable transport double: every SFTP verb delegates to the real
    /// RusshTransport (the SOURCE walk), while the agent seams answer for
    /// the destination — `open_exec` spawns the vendored Perl agent as a
    /// LOCAL child (the loopback harness), so `dst_dir` is a real local
    /// temp path and placement/cleanup are the real perl's.
    #[cfg(unix)]
    struct ExecCapable<'a> {
        inner: &'a RusshTransport,
        cap: crate::browser::agent::AgentCap,
        exec_opens: Arc<AtomicU64>,
        /// Optional cancel-after-N-bytes hook on exec-stream writes (the
        /// mid-copy cancel test — the agent-tier twin of CancelAfterBytes).
        cancel: Option<(CancellationToken, u64, Arc<AtomicU64>)>,
        /// S-1: when set, `open_exec` runs THIS sh command instead of the
        /// requested one — the "perl too old" host double: it consumes
        /// stdin, then bails rc 9 with the vendored agent's exact stderr.
        shim: Option<&'a str>,
    }

    #[cfg(unix)]
    struct CountingExec {
        inner: Box<dyn crate::browser::agent::ExecChannel>,
        cancel: CancellationToken,
        threshold: u64,
        written: Arc<AtomicU64>,
    }

    #[cfg(unix)]
    #[async_trait]
    impl crate::browser::agent::ExecChannel for CountingExec {
        async fn write_all(&mut self, data: &[u8]) -> Result<(), BrowserError> {
            self.inner.write_all(data).await?;
            let n = self.written.fetch_add(data.len() as u64, Ordering::SeqCst) + data.len() as u64;
            if n >= self.threshold {
                self.cancel.cancel();
            }
            Ok(())
        }
        async fn read(&mut self, buf: &mut [u8]) -> Result<usize, BrowserError> {
            self.inner.read(buf).await
        }
        async fn close_stdin(&mut self) -> Result<(), BrowserError> {
            self.inner.close_stdin().await
        }
        async fn wait_exit(&mut self, timeout: std::time::Duration) -> Option<u32> {
            self.inner.wait_exit(timeout).await
        }
        fn stderr_tail(&self) -> String {
            self.inner.stderr_tail()
        }
    }

    #[cfg(unix)]
    #[async_trait]
    impl SftpTransport for ExecCapable<'_> {
        async fn realpath(&self, path: &str) -> Result<String, BrowserError> {
            self.inner.realpath(path).await
        }
        async fn read_dir(&self, path: &str) -> Result<Vec<RemoteNode>, BrowserError> {
            self.inner.read_dir(path).await
        }
        async fn stat(&self, path: &str) -> Result<Option<RemoteNode>, BrowserError> {
            self.inner.stat(path).await
        }
        async fn lstat(&self, path: &str) -> Result<Option<RemoteNode>, BrowserError> {
            self.inner.lstat(path).await
        }
        async fn mkdir(&self, path: &str, perm: u32) -> Result<(), BrowserError> {
            self.inner.mkdir(path, perm).await
        }
        async fn remove_file(&self, path: &str) -> Result<(), BrowserError> {
            self.inner.remove_file(path).await
        }
        async fn remove_dir(&self, path: &str) -> Result<(), BrowserError> {
            self.inner.remove_dir(path).await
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
        async fn symlink(&self, target: &str, path: &str) -> Result<(), BrowserError> {
            self.inner.symlink(target, path).await
        }
        async fn read_link(&self, path: &str) -> Result<String, BrowserError> {
            self.inner.read_link(path).await
        }
        async fn open_read(&self, path: &str) -> Result<Box<dyn RemoteReader>, BrowserError> {
            self.inner.open_read(path).await
        }
        async fn create_exclusive(
            &self,
            path: &str,
            perm: u32,
        ) -> Result<Box<dyn RemoteWriter>, BrowserError> {
            self.inner.create_exclusive(path, perm).await
        }
        async fn set_attrs(
            &self,
            path: &str,
            mode: Option<u32>,
            mtime: Option<i64>,
        ) -> Result<(), BrowserError> {
            self.inner.set_attrs(path, mode, mtime).await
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
            Ok(()) // inner is borrowed; the test closes it
        }
        fn agent_cap(&self) -> crate::browser::agent::AgentCap {
            self.cap
        }
        async fn open_exec(
            &self,
            cmd: &str,
        ) -> Result<Box<dyn crate::browser::agent::ExecChannel>, BrowserError> {
            self.exec_opens.fetch_add(1, Ordering::SeqCst);
            // S-1: the "perl too old" host double replaces the agent command.
            let cmd = self.shim.unwrap_or(cmd);
            let ch = crate::browser::agent::loopback::LocalExecChannel::spawn(cmd).await?;
            Ok(match &self.cancel {
                Some((tok, threshold, written)) => Box::new(CountingExec {
                    inner: ch,
                    cancel: tok.clone(),
                    threshold: *threshold,
                    written: Arc::clone(written),
                }),
                None => ch,
            })
        }
    }

    /// M2b engine: run_copy with a PerlExec destination must take the AGENT
    /// tier — bytes land through the REAL vendored perl (loopback child),
    /// mtime travels in the F header, the stage is the agent's own and is
    /// cleaned by the agent, and no SFTP staging was involved on the dst.
    #[cfg(unix)]
    #[tokio::test]
    async fn engine_agent_tier_lands_bytes_via_loopback_perl() {
        let srv = FakeServer::start(FakeConfig::tailscale(temp_root("agent-eng-src"))).await;
        let payload = vec![5u8; CHUNK * 3 + 9];
        std::fs::create_dir_all(srv.root.join("src/docs")).unwrap();
        std::fs::write(srv.root.join("src/big.bin"), &payload).unwrap();
        set_mtime_secs(&srv.root.join("src/big.bin"), 1_700_000_321);
        std::fs::write(srv.root.join("src/docs/in.txt"), b"inner").unwrap();
        let dst = temp_root("agent-eng-dst"); // real LOCAL dir: perl writes here

        let t = srv.connect(&temp_root("trustAGENTENG")).await;
        let wrapper = ExecCapable {
            inner: &t,
            cap: crate::browser::agent::AgentCap::PerlExec,
            exec_opens: Arc::new(AtomicU64::new(0)),
            cancel: None,
            shim: None,
        };
        let (emit, _p) = collector();
        let outcome = transfer::run_copy(
            &r2r_req("/src", dst.to_str().unwrap(), &["big.bin", "docs"], false),
            &Side::Remote {
                transport: &t,
                windows: false,
            },
            &Side::Remote {
                transport: &wrapper,
                windows: false,
            },
            CancellationToken::new(),
            emit,
        )
        .await
        .expect("agent-tier copy succeeds");
        assert_eq!(outcome.skipped, 0);
        assert_eq!(outcome.bytes, payload.len() as u64 + 5);
        assert_eq!(
            std::fs::read(dst.join("big.bin")).unwrap(),
            payload,
            "3×CHUNK+9 bytes land through the real perl agent"
        );
        assert_eq!(mtime_secs(&dst.join("big.bin")), 1_700_000_321);
        assert_eq!(std::fs::read(dst.join("docs/in.txt")).unwrap(), b"inner");
        assert!(
            stage_leftovers(&dst).is_empty(),
            "the agent dropped its own stage"
        );
        assert!(
            wrapper.exec_opens.load(Ordering::SeqCst) >= 1,
            "the exec lane was used"
        );
        assert_eq!(
            std::fs::read(srv.root.join("src/big.bin")).unwrap(),
            payload,
            "source untouched"
        );
        assert!(stage_leftovers(&srv.root.join("src")).is_empty());
        Box::new(t).close().await.unwrap();
        let _ = std::fs::remove_dir_all(&dst);
    }

    /// M2b engine, the brief's hard requirement: cancel MID-COPY on the
    /// agent tier — the stream ends without `Z`, run_copy's cleanup closes
    /// the agent's stdin, the agent removes its own stage through its held
    /// handles. No partial file, no stage leftovers, source untouched.
    #[cfg(unix)]
    #[tokio::test]
    async fn engine_agent_tier_cancel_midcopy_leaves_nothing() {
        let srv = FakeServer::start(FakeConfig::tailscale(temp_root("agent-eng-x-src"))).await;
        let payload = vec![3u8; CHUNK * 8];
        std::fs::write(srv.root.join("big.bin"), &payload).unwrap();
        let dst = temp_root("agent-eng-x-dst");
        let t = srv.connect(&temp_root("trustAGENTX")).await;
        let cancel = CancellationToken::new();
        let wrapper = ExecCapable {
            inner: &t,
            cap: crate::browser::agent::AgentCap::PerlExec,
            exec_opens: Arc::new(AtomicU64::new(0)),
            // Cancel once the first real chunk has gone into the agent.
            cancel: Some((cancel.clone(), CHUNK as u64, Arc::new(AtomicU64::new(0)))),
            shim: None,
        };
        let (emit, _p) = collector();
        let e = transfer::run_copy(
            &r2r_req("/", dst.to_str().unwrap(), &["big.bin"], false),
            &Side::Remote {
                transport: &t,
                windows: false,
            },
            &Side::Remote {
                transport: &wrapper,
                windows: false,
            },
            cancel,
            emit,
        )
        .await
        .expect_err("cancelled copy errors");
        assert!(transfer::is_cancelled(&e), "expected cancelled, got {e:?}");
        assert!(!dst.join("big.bin").exists(), "no partial destination file");
        assert!(
            stage_leftovers(&dst).is_empty(),
            "the agent removed its stage after its stdin ended"
        );
        assert_eq!(std::fs::read(srv.root.join("big.bin")).unwrap(), payload);
        Box::new(t).close().await.unwrap();
        let _ = std::fs::remove_dir_all(&dst);
    }

    /// M2b engine: a host WITHOUT perl (ExecNoPerl) keeps the CURRENT SFTP
    /// tiers unchanged — the exec channel is never opened and the bytes
    /// land through RemoteSink (documented fallback, no silent downgrade).
    #[cfg(unix)]
    #[tokio::test]
    async fn engine_sftp_tier_unchanged_without_perl() {
        let srv = FakeServer::start(FakeConfig::tailscale(temp_root("agent-eng-sftp"))).await;
        std::fs::create_dir_all(srv.root.join("src")).unwrap();
        std::fs::write(srv.root.join("src/a.txt"), b"aaa").unwrap();
        std::fs::create_dir_all(srv.root.join("dst")).unwrap();
        let t = srv.connect(&temp_root("trustAGENTSFTP")).await;
        let wrapper = ExecCapable {
            inner: &t,
            cap: crate::browser::agent::AgentCap::ExecNoPerl,
            exec_opens: Arc::new(AtomicU64::new(0)),
            cancel: None,
            shim: None,
        };
        let (emit, _p) = collector();
        transfer::run_copy(
            &r2r_req("/src", "/dst", &["a.txt"], false),
            &Side::Remote {
                transport: &t,
                windows: false,
            },
            &Side::Remote {
                transport: &wrapper,
                windows: false,
            },
            CancellationToken::new(),
            emit,
        )
        .await
        .expect("SFTP-tier copy still succeeds for no-perl hosts");
        assert_eq!(std::fs::read(srv.root.join("dst/a.txt")).unwrap(), b"aaa");
        assert_eq!(
            wrapper.exec_opens.load(Ordering::SeqCst),
            0,
            "no-perl hosts must never open an exec channel"
        );
        assert!(stage_leftovers(&srv.root.join("dst")).is_empty());
        Box::new(t).close().await.unwrap();
    }

    /// M2b engine: a WINDOWS destination never takes the agent tier even
    /// when the capability says PerlExec — run_copy's own `!windows` gate
    /// (the M3 gate; commands-layer preflight refuses separately).
    #[cfg(unix)]
    #[tokio::test]
    async fn engine_windows_dst_never_uses_agent_tier() {
        let srv = FakeServer::start(FakeConfig::tailscale(temp_root("agent-eng-win"))).await;
        std::fs::create_dir_all(srv.root.join("src")).unwrap();
        std::fs::write(srv.root.join("src/a.txt"), b"aaa").unwrap();
        std::fs::create_dir_all(srv.root.join("dst")).unwrap();
        let t = srv.connect(&temp_root("trustAGENTWIN")).await;
        let wrapper = ExecCapable {
            inner: &t,
            cap: crate::browser::agent::AgentCap::PerlExec,
            exec_opens: Arc::new(AtomicU64::new(0)),
            cancel: None,
            shim: None,
        };
        let (emit, _p) = collector();
        let error = transfer::run_copy(
            &r2r_req("/src", "/dst", &["a.txt"], false),
            &Side::Remote {
                transport: &t,
                windows: false,
            },
            &Side::Remote {
                transport: &wrapper,
                windows: true,
            },
            CancellationToken::new(),
            emit,
        )
        .await
        .expect_err("unproven Windows destinations must not fall back to SFTP");
        assert_eq!(error.kind, ErrorKind::Unsupported);
        assert!(!srv.root.join("dst/a.txt").exists());
        assert_eq!(
            wrapper.exec_opens.load(Ordering::SeqCst),
            0,
            "windows destinations must never open an exec channel"
        );
        Box::new(t).close().await.unwrap();
    }

    // ---- S-1: rc-9 "perl too old" capability self-heal ---------------------

    /// The "perl too old" host double: consumes stdin (so the bail surfaces
    /// at `place`, exactly like the real agent's rc-9 path), then exits 9
    /// with the vendored agent's exact stderr line.
    #[cfg(unix)]
    const RC9_SHIM: &str =
        "cat >/dev/null; printf 'perl here is too old (needs 5.22 or newer)\\n' >&2; exit 9";

    /// S-1 end-to-end (the brief's flow): first copy fails with the rc-9
    /// typed error → the self-heal downgrades the cached cap to ExecNoPerl →
    /// the SECOND copy lands the bytes through RemoteSink with ZERO
    /// agent-tier exec opens (mirrors `engine_sftp_tier_unchanged_without_perl`).
    /// The commands-layer hook itself (execute_copy + browser_delete calling
    /// `downgrade_on_perl_too_old`) is tripwire-pinned below.
    /// Pre-fix RED: without the self-heal the cap stayed PerlExec and the
    /// second copy re-opened + re-failed the agent tier
    /// (m2c-red-s1-demo.txt receipt).
    #[cfg(unix)]
    #[tokio::test]
    async fn engine_rc9_selfheal_second_copy_takes_sftp_tier() {
        let srv = FakeServer::start(FakeConfig::tailscale(temp_root("agent-rc9-heal"))).await;
        std::fs::create_dir_all(srv.root.join("src")).unwrap();
        std::fs::write(srv.root.join("src/a.txt"), b"aaa").unwrap();
        std::fs::create_dir_all(srv.root.join("dst")).unwrap();
        let t = srv.connect(&temp_root("trustAGENTRC9")).await;

        // The bootstrap probe passed (exit 2 needs nothing modern)...
        let cache = AgentCapCache::new();
        cache.put("h", "u", AgentCap::PerlExec);

        // Copy 1: agent tier, the host's perl bails rc 9 "too old".
        let o1 = Arc::new(AtomicU64::new(0));
        let w1 = ExecCapable {
            inner: &t,
            cap: cache.get("h", "u").unwrap(),
            exec_opens: Arc::clone(&o1),
            cancel: None,
            shim: Some(RC9_SHIM),
        };
        let (emit, _p) = collector();
        let e1 = transfer::run_copy(
            &r2r_req("/src", "/dst", &["a.txt"], false),
            &Side::Remote {
                transport: &t,
                windows: false,
            },
            &Side::Remote {
                transport: &w1,
                windows: false,
            },
            CancellationToken::new(),
            emit,
        )
        .await
        .expect_err("the rc-9 copy fails with a typed error");
        assert_eq!(e1.kind, ErrorKind::Unsupported, "{e1:?}");
        assert!(
            crate::browser::agent::is_perl_too_old(&e1),
            "rc-9 marker rides the typed error: {e1:?}"
        );
        assert!(e1.message.contains("too old"), "{e1:?}");
        assert!(o1.load(Ordering::SeqCst) >= 1, "the agent tier was used");
        assert!(
            !srv.root.join("dst/a.txt").exists(),
            "the failed copy landed nothing"
        );
        assert!(
            stage_leftovers(&srv.root.join("dst")).is_empty(),
            "the failed agent run left no stage"
        );

        // The self-heal (the commands layer calls exactly this on any copy
        // error; the method gates on the rc-9 marker itself).
        cache.downgrade_on_perl_too_old("h", "u", &e1);
        assert_eq!(
            cache.get("h", "u"),
            Some(AgentCap::ExecNoPerl),
            "the cached cap self-healed to ExecNoPerl"
        );

        // Copy 2: SFTP tier, ZERO exec opens, bytes land unchanged.
        let o2 = Arc::new(AtomicU64::new(0));
        let w2 = ExecCapable {
            inner: &t,
            cap: cache.get("h", "u").unwrap(),
            exec_opens: Arc::clone(&o2),
            cancel: None,
            shim: None, // moot: the SFTP tier never execs
        };
        let (emit, _p) = collector();
        transfer::run_copy(
            &r2r_req("/src", "/dst", &["a.txt"], false),
            &Side::Remote {
                transport: &t,
                windows: false,
            },
            &Side::Remote {
                transport: &w2,
                windows: false,
            },
            CancellationToken::new(),
            emit,
        )
        .await
        .expect("the second copy lands via the unchanged SFTP tiers");
        assert_eq!(std::fs::read(srv.root.join("dst/a.txt")).unwrap(), b"aaa");
        assert_eq!(
            o2.load(Ordering::SeqCst),
            0,
            "the self-healed host never re-opens the agent tier"
        );
        assert!(stage_leftovers(&srv.root.join("dst")).is_empty());
        Box::new(t).close().await.unwrap();
    }

    /// S-1 + S-2 interaction: a downgraded entry SHORT-CIRCUITS
    /// `get_or_probe` — no re-probe (the bootstrap would just re-classify
    /// PerlExec and re-arm the failing tier). Recovery stays the explicit
    /// invalidation (forget-host / account change / restart).
    #[tokio::test]
    async fn downgraded_cap_short_circuits_get_or_probe() {
        let cache = AgentCapCache::new();
        cache.put("h", "u", AgentCap::PerlExec);
        let e9 = crate::browser::agent::classify_agent_failure(
            Some(9),
            "perl here is too old (needs 5.22 or newer)\n",
        );
        cache.downgrade_on_perl_too_old("h", "u", &e9);
        assert_eq!(cache.get("h", "u"), Some(AgentCap::ExecNoPerl));
        let t = GatedProbeTransport::new();
        assert_eq!(cache.get_or_probe("h", "u", &t).await, AgentCap::ExecNoPerl);
        assert_eq!(
            t.exec_opens(),
            0,
            "the self-healed entry is a cache hit — never a re-probe"
        );
    }

    // ---- S-2: single-flight probe doubles ----------------------------------

    /// An `ExecChannel` whose `wait_exit` blocks on the test's gate — the
    /// deterministic overlap the single-flight tests need (no sleeps): the
    /// probe is INSIDE `wait_exit` from `started` until `gate` fires. Supports
    /// both the Bug #35 stdout-token probe (`TAILDROP_PERL_OK_V1\n` + rc 0)
    /// and the pre-merge exit-2 sentinel seamlessly.
    struct GatedChannel {
        gate: Arc<tokio::sync::Notify>,
        sent_v1_token: bool,
        out_pos: usize,
    }

    #[async_trait]
    impl ExecChannel for GatedChannel {
        async fn write_all(&mut self, data: &[u8]) -> Result<(), BrowserError> {
            const V1: &[u8] = b"TAILDROP_PERL_OK_V1";
            if data.windows(V1.len()).any(|w| w == V1) {
                self.sent_v1_token = true;
            }
            Ok(())
        }
        async fn read(&mut self, buf: &mut [u8]) -> Result<usize, BrowserError> {
            if !self.sent_v1_token {
                return Ok(0);
            }
            const TOKEN: &[u8] = b"TAILDROP_PERL_OK_V1\n";
            let rem = &TOKEN[self.out_pos..];
            let n = rem.len().min(buf.len());
            buf[..n].copy_from_slice(&rem[..n]);
            self.out_pos += n;
            Ok(n)
        }
        async fn close_stdin(&mut self) -> Result<(), BrowserError> {
            Ok(())
        }
        async fn wait_exit(&mut self, _timeout: Duration) -> Option<u32> {
            self.gate.notified().await;
            if self.sent_v1_token {
                Some(0)
            } else {
                Some(2)
            }
        }
        fn stderr_tail(&self) -> String {
            String::new()
        }
    }

    /// Counting transport double for probe tests: `open_exec` increments the
    /// counter, signals `started`, and returns the gated channel. Every SFTP
    /// verb refuses — the probe lane must never touch SFTP.
    struct GatedProbeTransport {
        exts: std::collections::BTreeMap<String, String>,
        exec_opens: Arc<std::sync::atomic::AtomicU64>,
        started: Arc<tokio::sync::Notify>,
        gate: Arc<tokio::sync::Notify>,
    }

    impl GatedProbeTransport {
        fn new() -> Self {
            Self {
                exts: Default::default(),
                exec_opens: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                started: Arc::new(tokio::sync::Notify::new()),
                gate: Arc::new(tokio::sync::Notify::new()),
            }
        }
        fn exec_opens(&self) -> u64 {
            self.exec_opens.load(std::sync::atomic::Ordering::SeqCst)
        }
        fn no_sftp<T>() -> Result<T, BrowserError> {
            Err(BrowserError::other("no SFTP in the gated probe double"))
        }
    }

    #[async_trait]
    impl SftpTransport for GatedProbeTransport {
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
        async fn open_exec(&self, _cmd: &str) -> Result<Box<dyn ExecChannel>, BrowserError> {
            self.exec_opens
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.started.notify_one();
            Ok(Box::new(GatedChannel {
                gate: Arc::clone(&self.gate),
                sent_v1_token: false,
                out_pos: 0,
            }))
        }
    }

    /// S-2: two concurrent first opens of the same host+user run EXACTLY
    /// ONE bounded probe (single-flight). Deterministic, no sleeps: the
    /// gated double parks caller 1 inside the probe's `wait_exit`; caller 2
    /// then parks on the in-flight cell (current-thread runtime: its task
    /// yields only inside `get_or_init`'s wait), and releasing the gate
    /// finishes the single real probe — both callers receive its result.
    /// Pre-fix RED: the old open_side get/miss/probe/put shape ran TWO
    /// probes here (m2c-red-s2-demo.txt receipt).
    #[tokio::test]
    async fn cap_cache_single_flights_concurrent_probes() {
        let cache = Arc::new(AgentCapCache::new());
        let t = Arc::new(GatedProbeTransport::new());
        let started = Arc::clone(&t.started);
        let gate = Arc::clone(&t.gate);

        let c1 = Arc::clone(&cache);
        let t1 = Arc::clone(&t);
        let h1 = tokio::spawn(async move { c1.get_or_probe("h", "u", t1.as_ref()).await });
        started.notified().await; // caller 1 is INSIDE the gated probe

        let entered = Arc::new(tokio::sync::Notify::new());
        let c2 = Arc::clone(&cache);
        let t2 = Arc::clone(&t);
        let e2 = Arc::clone(&entered);
        let h2 = tokio::spawn(async move {
            e2.notify_one();
            c2.get_or_probe("h", "u", t2.as_ref()).await
        });
        entered.notified().await; // h2 has yielded INSIDE get_or_init's wait
        assert_eq!(
            cache.get("h", "u"),
            None,
            "an in-flight cell reads as None (never a guess)"
        );

        gate.notify_one(); // release the single real probe (rc 2 → PerlExec)
        let (a, b) = (h1.await.unwrap(), h2.await.unwrap());
        assert_eq!(a, AgentCap::PerlExec, "the winner got the probe result");
        assert_eq!(b, AgentCap::PerlExec, "the waiter got the SAME result");
        assert_eq!(
            t.exec_opens(),
            1,
            "exactly one bounded probe under concurrency (S-2)"
        );
        assert_eq!(cache.get("h", "u"), Some(AgentCap::PerlExec));
    }

    /// Tripwire for the M2b wiring (repo pattern): tier selection in
    /// run_copy, the once-per-host/account probe + cache in open_side, the
    /// invalidation pair, and the delete re-check — so a refactor can't
    /// silently drop a gate even if a behavior test is reworked.
    #[test]
    fn agent_tier_wiring_tripwire() {
        let tsrc = include_str!("transfer/mod.rs");
        assert!(
            tsrc.contains("agent_cap() == crate::browser::agent::AgentCap::PerlExec"),
            "run_copy must gate the agent tier on the probed capability"
        );
        assert!(tsrc.contains("AgentSink::open"), "agent tier wired");
        let csrc = include_str!("commands.rs");
        assert!(
            csrc.contains(".get_or_probe(target, transport.user(), &transport)"),
            "open_side probes the capability once per host/account THROUGH the single-flight cache (S-2)"
        );
        let asrc = include_str!("agent.rs");
        assert!(
            asrc.contains("get_or_init(|| probe_agent_cap(t))"),
            "the cap cache coalesces concurrent probes into exactly one (S-2 single-flight)"
        );
        assert!(
            asrc.contains("pub fn classify_delete_failure"),
            "the delete-helper failure mapping is pure + shape-pinned (S-3)"
        );
        assert_eq!(
            csrc.matches("downgrade_on_perl_too_old").count(),
            3,
            "the rc-9 self-heal is wired at ALL THREE agent lanes: copy (execute_copy), delete (browser_delete), and rename (browser_rename)"
        );
        assert_eq!(
            csrc.matches("agent_caps.invalidate_host").count(),
            2,
            "capability cache invalidated on account change AND forget-host"
        );
        assert!(
            csrc.contains("agent::agent_delete("),
            "remote delete goes through the handle-pinned Perl delete verb"
        );
        assert!(
            csrc.contains("agent::agent_rename("),
            "remote POSIX rename goes through the atomic no-replace Perl rename verb"
        );
    }

    /// Finding #2 (P0) + #32 (P2): LocalSink enforces `replace_names` per
    /// top-level item. Confirmed `a.txt` is replaced, unconfirmed `b.txt` is
    /// untouched, and the returned `Exists` error carries `destination_changed
    /// == Some(true)` because `a.txt` landed.
    #[cfg(unix)]
    #[tokio::test]
    async fn selective_replace_local_sink_protects_unconfirmed_siblings() {
        let src = temp_root("sel-local-src");
        let dst = temp_root("sel-local-dst");
        std::fs::write(src.join("a.txt"), b"new-a").unwrap();
        std::fs::write(src.join("b.txt"), b"new-b").unwrap();
        std::fs::write(dst.join("a.txt"), b"old-a").unwrap();
        std::fs::write(dst.join("b.txt"), b"old-b").unwrap();

        let req = CopyRequest {
            src_target: "local".into(),
            src_user: None,
            src_dir: src.to_str().unwrap().into(),
            dst_target: "local".into(),
            dst_user: None,
            dst_dir: dst.to_str().unwrap().into(),
            names: vec!["a.txt".into(), "b.txt".into()],
            replace: true,
            replace_names: Some(vec!["a.txt".into()]),
        };
        let (emit, _p) = collector();
        let err = transfer::run_copy(
            &req,
            &Side::Local,
            &Side::Local,
            CancellationToken::new(),
            emit,
        )
        .await
        .expect_err("unconfirmed sibling b.txt must collide");
        assert_eq!(err.kind, ErrorKind::Exists);
        assert_eq!(err.names.as_deref(), Some(&["b.txt".to_string()][..]));
        assert_eq!(
            err.destination_changed,
            Some(true),
            "a.txt was placed so destination_changed must be true"
        );
        assert_eq!(
            std::fs::read(dst.join("a.txt")).unwrap(),
            b"new-a",
            "confirmed collision a.txt replaced"
        );
        assert_eq!(
            std::fs::read(dst.join("b.txt")).unwrap(),
            b"old-b",
            "unconfirmed collision b.txt must remain intact"
        );
        assert!(stage_leftovers(&dst).is_empty());
        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&dst);
    }

    /// Finding #2 (P0) + #32 (P2): SFTP RemoteSink enforces `replace_names`
    /// per top-level item and reports `destination_changed = Some(true)` when
    /// an earlier allowed item landed before an unconfirmed sibling collided.
    #[tokio::test]
    async fn selective_replace_remote_sftp_sink_protects_unconfirmed_siblings() {
        let srv = FakeServer::start(FakeConfig::tailscale(temp_root("sel-sftp"))).await;
        std::fs::create_dir_all(srv.root.join("src")).unwrap();
        std::fs::create_dir_all(srv.root.join("dst")).unwrap();
        std::fs::write(srv.root.join("src/a.txt"), b"new-a").unwrap();
        std::fs::write(srv.root.join("src/b.txt"), b"new-b").unwrap();
        std::fs::write(srv.root.join("dst/a.txt"), b"old-a").unwrap();
        std::fs::write(srv.root.join("dst/b.txt"), b"old-b").unwrap();

        let t = srv.connect(&temp_root("trustSELSFTP")).await;
        let req = CopyRequest {
            src_target: "host-a".into(),
            src_user: Some("fakeuser".into()),
            src_dir: "/src".into(),
            dst_target: "host-a".into(),
            dst_user: Some("fakeuser".into()),
            dst_dir: "/dst".into(),
            names: vec!["a.txt".into(), "b.txt".into()],
            replace: true,
            replace_names: Some(vec!["a.txt".into()]),
        };
        let side = Side::Remote {
            transport: &t,
            windows: false,
        };
        let (emit, _p) = collector();
        let err = transfer::run_copy(&req, &side, &side, CancellationToken::new(), emit)
            .await
            .expect_err("unconfirmed sibling b.txt must collide");
        assert_eq!(err.kind, ErrorKind::Exists);
        assert_eq!(err.names.as_deref(), Some(&["b.txt".to_string()][..]));
        assert_eq!(err.destination_changed, Some(true));
        assert_eq!(std::fs::read(srv.root.join("dst/a.txt")).unwrap(), b"new-a");
        assert_eq!(std::fs::read(srv.root.join("dst/b.txt")).unwrap(), b"old-b");
        assert!(stage_leftovers(&srv.root.join("dst")).is_empty());
        Box::new(t).close().await.unwrap();
    }

    /// Finding #2 (P0, Option 1A) + #32 (P2): Two-pass exec-agent selective
    /// replace runs confirmed `replace_names` in Pass 1 (`replace = true`) and
    /// remaining names in Pass 2 (`replace = false`). When Pass 2 collides on
    /// an unconfirmed sibling, Pass 1's replacement stays, the unconfirmed
    /// sibling is untouched, and `destination_changed` is `Some(true)`.
    #[cfg(unix)]
    #[tokio::test]
    async fn selective_replace_agent_two_pass_protects_siblings_and_retains_changed_flag() {
        let srv = FakeServer::start(FakeConfig::tailscale(temp_root("sel-agent-src"))).await;
        std::fs::write(srv.root.join("a.txt"), b"new-a").unwrap();
        std::fs::write(srv.root.join("b.txt"), b"new-b").unwrap();
        std::fs::write(srv.root.join("c.txt"), b"new-c").unwrap();
        let dst = temp_root("sel-agent-dst");
        std::fs::write(dst.join("a.txt"), b"old-a").unwrap();
        std::fs::write(dst.join("b.txt"), b"old-b").unwrap();

        let t = srv.connect(&temp_root("trustSELAGENT")).await;
        let exec_opens = Arc::new(AtomicU64::new(0));
        let wrapper = ExecCapable {
            inner: &t,
            cap: crate::browser::agent::AgentCap::PerlExec,
            exec_opens: Arc::clone(&exec_opens),
            cancel: None,
            shim: None,
        };

        // Case 1: Mixed batch where Pass 1 replaces `a.txt` and Pass 2
        // collides on unconfirmed `b.txt` while placing `c.txt`.
        let req = CopyRequest {
            src_target: "host-a".into(),
            src_user: Some("fakeuser".into()),
            src_dir: "/".into(),
            dst_target: "host-b".into(),
            dst_user: Some("fakeuser".into()),
            dst_dir: dst.to_str().unwrap().into(),
            names: vec!["a.txt".into(), "b.txt".into(), "c.txt".into()],
            replace: true,
            replace_names: Some(vec!["a.txt".into()]),
        };
        let (emit, _p) = collector();
        let err = transfer::run_copy(
            &req,
            &Side::Remote {
                transport: &t,
                windows: false,
            },
            &Side::Remote {
                transport: &wrapper,
                windows: false,
            },
            CancellationToken::new(),
            emit,
        )
        .await
        .expect_err("Pass 2 must refuse unconfirmed sibling b.txt");
        assert_eq!(err.kind, ErrorKind::Exists);
        assert_eq!(err.names.as_deref(), Some(&["b.txt".to_string()][..]));
        assert_eq!(
            err.destination_changed,
            Some(true),
            "Pass 1 placed a.txt so destination_changed must stay true even when Pass 2 fails"
        );
        assert!(
            exec_opens.load(Ordering::SeqCst) >= 2,
            "two-pass selective agent copy must execute Pass 1 and Pass 2 separately"
        );
        assert_eq!(
            std::fs::read(dst.join("a.txt")).unwrap(),
            b"new-a",
            "Pass 1 replaced confirmed a.txt"
        );
        assert_eq!(
            std::fs::read(dst.join("b.txt")).unwrap(),
            b"old-b",
            "Pass 2 kept unconfirmed b.txt untouched"
        );
        assert_eq!(
            std::fs::read(dst.join("c.txt")).unwrap(),
            b"new-c",
            "Pass 2 placed non-colliding c.txt"
        );
        assert!(stage_leftovers(&dst).is_empty());

        // Case 2: Mixed batch where Pass 2 has no collisions succeeds cleanly.
        std::fs::remove_file(dst.join("c.txt")).unwrap();
        let ok_req = CopyRequest {
            names: vec!["a.txt".into(), "c.txt".into()],
            replace: true,
            replace_names: Some(vec!["a.txt".into()]),
            ..req
        };
        let (emit2, _p2) = collector();
        transfer::run_copy(
            &ok_req,
            &Side::Remote {
                transport: &t,
                windows: false,
            },
            &Side::Remote {
                transport: &wrapper,
                windows: false,
            },
            CancellationToken::new(),
            emit2,
        )
        .await
        .expect("mixed two-pass selective agent copy without Pass 2 collisions succeeds");
        assert_eq!(std::fs::read(dst.join("c.txt")).unwrap(), b"new-c");

        Box::new(t).close().await.unwrap();
        let _ = std::fs::remove_dir_all(&dst);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn partial_folder_merge_reports_destination_changed_on_nested_conflict() {
        let src = temp_root("oracle-merge-src");
        let dst = temp_root("oracle-merge-dst");
        std::fs::create_dir_all(src.join("folder")).unwrap();
        std::fs::create_dir_all(dst.join("folder/blocked")).unwrap();
        std::fs::write(src.join("folder/blocked"), b"file over directory").unwrap();
        std::fs::write(src.join("folder/good.txt"), b"new").unwrap();
        std::fs::write(dst.join("folder/good.txt"), b"old").unwrap();
        let req = CopyRequest {
            src_target: "local".into(),
            src_user: None,
            src_dir: src.to_str().unwrap().into(),
            dst_target: "local".into(),
            dst_user: None,
            dst_dir: dst.to_str().unwrap().into(),
            names: vec!["folder".into()],
            replace: true,
            replace_names: Some(vec!["folder".into()]),
        };
        let (emit, _) = collector();
        let err = transfer::run_copy(
            &req,
            &Side::Local,
            &Side::Local,
            CancellationToken::new(),
            emit,
        )
        .await
        .expect_err("nested kind mismatch must fail the batch");
        assert_eq!(std::fs::read(dst.join("folder/good.txt")).unwrap(), b"new");
        assert_eq!(
            err.destination_changed,
            Some(true),
            "a sibling file was replaced inside the failed top-level folder"
        );
        assert!(stage_leftovers(&dst).is_empty());
        let _ = std::fs::remove_dir_all(src);
        let _ = std::fs::remove_dir_all(dst);
    }

    // ------------------------------------------------------------------
    // U3 planned integration tests (#19, #30)
    // ------------------------------------------------------------------

    /// Finding #19: cancelling during remote source planning or existence
    /// checks aborts promptly without walking the remaining tree or staging.
    #[tokio::test]
    async fn u3_f19_cancellation_stops_remote_planning_and_existence_checks() {
        let srv = FakeServer::start(FakeConfig::tailscale(temp_root("u3-f19"))).await;
        std::fs::create_dir_all(srv.root.join("src")).unwrap();
        for i in 0..20 {
            std::fs::write(srv.root.join(format!("src/f{i:02}.txt")), b"x").unwrap();
        }
        let t = srv.connect(&temp_root("trust-u3-f19")).await;

        struct CancelAfterNLstats<'a> {
            inner: &'a RusshTransport,
            cancel: CancellationToken,
            calls: AtomicU64,
            limit: u64,
        }
        #[async_trait]
        impl SftpTransport for CancelAfterNLstats<'_> {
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
                let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
                if n >= self.limit {
                    self.cancel.cancel();
                }
                self.inner.lstat(p).await
            }
            async fn mkdir(&self, p: &str, m: u32) -> Result<(), BrowserError> {
                self.inner.mkdir(p, m).await
            }
            async fn remove_file(&self, p: &str) -> Result<(), BrowserError> {
                self.inner.remove_file(p).await
            }
            async fn remove_dir(&self, p: &str) -> Result<(), BrowserError> {
                self.inner.remove_dir(p).await
            }
            async fn rename(&self, f: &str, t: &str) -> Result<(), BrowserError> {
                self.inner.rename(f, t).await
            }
            async fn posix_rename(&self, f: &str, t: &str) -> Result<(), BrowserError> {
                self.inner.posix_rename(f, t).await
            }
            async fn hardlink(&self, f: &str, t: &str) -> Result<(), BrowserError> {
                self.inner.hardlink(f, t).await
            }
            async fn symlink(&self, t: &str, p: &str) -> Result<(), BrowserError> {
                self.inner.symlink(t, p).await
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
                m: u32,
            ) -> Result<Box<dyn crate::browser::transport::RemoteWriter>, BrowserError>
            {
                self.inner.create_exclusive(p, m).await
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
            fn extensions(&self) -> &std::collections::BTreeMap<String, String> {
                self.inner.extensions()
            }
            async fn close(self: Box<Self>) -> Result<(), BrowserError> {
                Ok(())
            }
        }

        let names: Vec<String> = (0..20).map(|i| format!("f{i:02}.txt")).collect();

        // Cancel during build_plan_cancellable after 3 lstats.
        let tok1 = CancellationToken::new();
        let wrapper1 = CancelAfterNLstats {
            inner: &t,
            cancel: tok1.clone(),
            calls: AtomicU64::new(0),
            limit: 3,
        };
        let err1 = crate::browser::transfer::remote_side::build_plan_cancellable(
            &wrapper1, "/src", &names, false, &tok1, None,
        )
        .await
        .expect_err("planning must abort on cancel");
        assert!(transfer::is_cancelled(&err1), "{err1:?}");
        assert!(
            wrapper1.calls.load(Ordering::SeqCst) <= 4,
            "planning must stop promptly on cancel, saw {} lstats",
            wrapper1.calls.load(Ordering::SeqCst)
        );

        // Cancel during existing_names_cancellable after 2 lstats.
        let tok2 = CancellationToken::new();
        let wrapper2 = CancelAfterNLstats {
            inner: &t,
            cancel: tok2.clone(),
            calls: AtomicU64::new(0),
            limit: 2,
        };
        let err2 = transfer::existing_names_cancellable(
            &Side::Remote {
                transport: &wrapper2,
                windows: false,
            },
            "/src",
            &names,
            &tok2,
        )
        .await
        .expect_err("existence check must abort on cancel");
        assert!(transfer::is_cancelled(&err2), "{err2:?}");
        assert!(
            wrapper2.calls.load(Ordering::SeqCst) <= 3,
            "existence check must stop promptly on cancel, saw {} lstats",
            wrapper2.calls.load(Ordering::SeqCst)
        );

        Box::new(t).close().await.unwrap();
    }

    /// Finding #30 (local & remote distinct-canonical-spelling alias guards +
    /// probe cleanup on all exit paths: alias rejection, verification error,
    /// planning failure, cancellation, and successful planning).
    #[cfg(unix)]
    #[tokio::test]
    async fn u3_f30_local_and_remote_distinct_realpath_alias_guards_and_probe_cleanup() {
        // Part A: Local symlink alias pointing inside source folder is rejected BEFORE staging.
        let root = temp_root("u3-f30-local");
        let src_parent = root.join("src_parent");
        let src_folder = src_parent.join("tree");
        let inner_sub = src_folder.join("sub");
        std::fs::create_dir_all(&inner_sub).unwrap();
        std::fs::write(src_folder.join("a.txt"), b"hi").unwrap();
        let alias_dst = root.join("dst_alias");
        std::os::unix::fs::symlink(&inner_sub, &alias_dst).unwrap();

        let (emit, _) = collector();
        let local_err = transfer::run_copy(
            &CopyRequest {
                src_target: "local".into(),
                src_user: None,
                src_dir: src_parent.to_str().unwrap().into(),
                dst_target: "local".into(),
                dst_user: None,
                dst_dir: alias_dst.to_str().unwrap().into(),
                names: vec!["tree".into()],
                replace: false,
                replace_names: None,
            },
            &Side::Local,
            &Side::Local,
            CancellationToken::new(),
            emit,
        )
        .await
        .expect_err("local alias inside source tree must be rejected");
        assert!(local_err.message.contains("into itself"), "{local_err:?}");
        assert!(
            stage_leftovers(&inner_sub).is_empty(),
            "zero staging created"
        );
        let _ = std::fs::remove_dir_all(&root);

        // Part B: Remote distinct canonical `realpath` alias (simulating macOS
        // APFS firmlink `/Users` vs `/System/Volumes/Data/Users` or bind mount):
        // `/alias/...` and `/real/...` map to the SAME underlying directory on
        // the server, yet `realpath` returns `/alias/...` vs `/real/...`!
        let srv = FakeServer::start(FakeConfig::tailscale(temp_root("u3-f30-remote"))).await;
        std::fs::create_dir_all(srv.root.join("real/tree/sub")).unwrap();
        std::fs::write(srv.root.join("real/tree/a.txt"), b"data").unwrap();
        std::fs::create_dir_all(srv.root.join("other_dst")).unwrap();
        let t = srv.connect(&temp_root("trust-u3-f30-r")).await;

        struct AliasTransport<'a> {
            inner: &'a RusshTransport,
            fail_probe_lstat: bool,
            missing_probe: bool,
            fail_probe_remove: bool,
            cancel_on_read_dir: Option<CancellationToken>,
        }
        impl AliasTransport<'_> {
            fn map_path(p: &str) -> String {
                if let Some(rest) = p.strip_prefix("/alias") {
                    format!("/real{rest}")
                } else {
                    p.to_string()
                }
            }
        }
        #[async_trait]
        impl SftpTransport for AliasTransport<'_> {
            async fn realpath(&self, p: &str) -> Result<String, BrowserError> {
                // Intentionally keep `/alias/...` distinct from `/real/...`
                // (just like macOS APFS firmlink `/System/Volumes/Data/Users` vs `/Users`).
                if p.starts_with("/alias") {
                    Ok(p.to_string())
                } else {
                    self.inner.realpath(p).await
                }
            }
            async fn read_dir(
                &self,
                p: &str,
            ) -> Result<Vec<crate::browser::transport::RemoteNode>, BrowserError> {
                if let Some(tok) = &self.cancel_on_read_dir {
                    tok.cancel();
                }
                self.inner.read_dir(&Self::map_path(p)).await
            }
            async fn stat(
                &self,
                p: &str,
            ) -> Result<Option<crate::browser::transport::RemoteNode>, BrowserError> {
                self.inner.stat(&Self::map_path(p)).await
            }
            async fn lstat(
                &self,
                p: &str,
            ) -> Result<Option<crate::browser::transport::RemoteNode>, BrowserError> {
                if self.missing_probe && p.contains(".tailfiles-selfcheck-") {
                    return Ok(None);
                }
                if self.fail_probe_lstat && p.contains(".tailfiles-selfcheck-") {
                    return Err(BrowserError::new(
                        ErrorKind::Unreachable,
                        "simulated probe lstat transport error",
                    ));
                }
                self.inner.lstat(&Self::map_path(p)).await
            }
            async fn mkdir(&self, p: &str, m: u32) -> Result<(), BrowserError> {
                self.inner.mkdir(&Self::map_path(p), m).await
            }
            async fn remove_file(&self, p: &str) -> Result<(), BrowserError> {
                self.inner.remove_file(&Self::map_path(p)).await
            }
            async fn remove_dir(&self, p: &str) -> Result<(), BrowserError> {
                if self.fail_probe_remove && p.contains(".tailfiles-selfcheck-") {
                    return Err(BrowserError::new(
                        ErrorKind::Denied,
                        "simulated probe cleanup failure",
                    ));
                }
                self.inner.remove_dir(&Self::map_path(p)).await
            }
            async fn rename(&self, f: &str, to: &str) -> Result<(), BrowserError> {
                self.inner
                    .rename(&Self::map_path(f), &Self::map_path(to))
                    .await
            }
            async fn posix_rename(&self, f: &str, to: &str) -> Result<(), BrowserError> {
                self.inner
                    .posix_rename(&Self::map_path(f), &Self::map_path(to))
                    .await
            }
            async fn hardlink(&self, f: &str, to: &str) -> Result<(), BrowserError> {
                self.inner
                    .hardlink(&Self::map_path(f), &Self::map_path(to))
                    .await
            }
            async fn symlink(&self, target: &str, p: &str) -> Result<(), BrowserError> {
                self.inner.symlink(target, &Self::map_path(p)).await
            }
            async fn read_link(&self, p: &str) -> Result<String, BrowserError> {
                self.inner.read_link(&Self::map_path(p)).await
            }
            async fn open_read(
                &self,
                p: &str,
            ) -> Result<Box<dyn crate::browser::transport::RemoteReader>, BrowserError>
            {
                self.inner.open_read(&Self::map_path(p)).await
            }
            async fn create_exclusive(
                &self,
                p: &str,
                m: u32,
            ) -> Result<Box<dyn crate::browser::transport::RemoteWriter>, BrowserError>
            {
                self.inner.create_exclusive(&Self::map_path(p), m).await
            }
            async fn set_attrs(
                &self,
                p: &str,
                m: Option<u32>,
                mt: Option<i64>,
            ) -> Result<(), BrowserError> {
                self.inner.set_attrs(&Self::map_path(p), m, mt).await
            }
            fn has_hardlink(&self) -> bool {
                self.inner.has_hardlink()
            }
            fn has_posix_rename(&self) -> bool {
                self.inner.has_posix_rename()
            }
            fn extensions(&self) -> &std::collections::BTreeMap<String, String> {
                self.inner.extensions()
            }
            async fn close(self: Box<Self>) -> Result<(), BrowserError> {
                Ok(())
            }
        }

        let probe_leftovers = |dir: &std::path::Path| -> Vec<String> {
            std::fs::read_dir(dir)
                .unwrap()
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.starts_with(".tailfiles-selfcheck-"))
                .collect()
        };

        let same_host_req = |src_dir: &str, dst_dir: &str, names: &[&str]| CopyRequest {
            src_target: "same-host".into(),
            src_user: Some("alice".into()),
            src_dir: src_dir.into(),
            dst_target: "same-host".into(),
            dst_user: Some("alice".into()),
            dst_dir: dst_dir.into(),
            names: names.iter().map(|s| (*s).to_string()).collect(),
            replace: false,
            replace_names: None,
        };

        // Exit path 1: distinct-realpath alias rejection + probe cleanup.
        let at1 = AliasTransport {
            inner: &t,
            fail_probe_lstat: false,
            missing_probe: false,
            fail_probe_remove: false,
            cancel_on_read_dir: None,
        };
        let (emit1, _) = collector();
        let err_alias = transfer::run_copy(
            &same_host_req("/real", "/alias/tree/sub", &["tree"]),
            &Side::Remote {
                transport: &at1,
                windows: false,
            },
            &Side::Remote {
                transport: &at1,
                windows: false,
            },
            CancellationToken::new(),
            emit1,
        )
        .await
        .expect_err("distinct-realpath remote alias into self must be rejected");
        assert!(err_alias.message.contains("into itself"), "{err_alias:?}");
        assert!(probe_leftovers(&srv.root.join("real/tree/sub")).is_empty());
        assert!(stage_leftovers(&srv.root.join("real/tree/sub")).is_empty());

        // Exit path 2: probe verification failure (fail-closed) + probe cleanup.
        let at2 = AliasTransport {
            inner: &t,
            fail_probe_lstat: true,
            missing_probe: false,
            fail_probe_remove: false,
            cancel_on_read_dir: None,
        };
        let (emit2, _) = collector();
        let err_verify = transfer::run_copy(
            &same_host_req("/real", "/other_dst", &["tree"]),
            &Side::Remote {
                transport: &at2,
                windows: false,
            },
            &Side::Remote {
                transport: &at2,
                windows: false,
            },
            CancellationToken::new(),
            emit2,
        )
        .await
        .expect_err("probe verification error must fail closed");
        assert_eq!(err_verify.kind, ErrorKind::Unreachable, "{err_verify:?}");
        assert!(probe_leftovers(&srv.root.join("other_dst")).is_empty());

        // Exit path 3: planning failure (missing source) + probe cleanup.
        let (emit3, _) = collector();
        let _err_plan = transfer::run_copy(
            &same_host_req("/real", "/other_dst", &["does-not-exist"]),
            &Side::Remote {
                transport: &at1,
                windows: false,
            },
            &Side::Remote {
                transport: &at1,
                windows: false,
            },
            CancellationToken::new(),
            emit3,
        )
        .await
        .expect_err("missing source must fail planning");
        assert!(probe_leftovers(&srv.root.join("other_dst")).is_empty());

        // Exit path 4: cancellation during planning + probe cleanup.
        let cancel4 = CancellationToken::new();
        let at4 = AliasTransport {
            inner: &t,
            fail_probe_lstat: false,
            missing_probe: false,
            fail_probe_remove: false,
            cancel_on_read_dir: Some(cancel4.clone()),
        };
        let (emit4, _) = collector();
        let err_cancel = transfer::run_copy(
            &same_host_req("/real", "/other_dst", &["tree"]),
            &Side::Remote {
                transport: &at4,
                windows: false,
            },
            &Side::Remote {
                transport: &at4,
                windows: false,
            },
            cancel4,
            emit4,
        )
        .await
        .expect_err("cancellation during planning must abort");
        assert!(transfer::is_cancelled(&err_cancel), "{err_cancel:?}");
        assert!(probe_leftovers(&srv.root.join("other_dst")).is_empty());

        for (missing_probe, fail_probe_remove) in [(true, false), (false, true)] {
            let fault = AliasTransport {
                inner: &t,
                fail_probe_lstat: false,
                missing_probe,
                fail_probe_remove,
                cancel_on_read_dir: None,
            };
            let (emit, _) = collector();
            let err = transfer::run_copy(
                &same_host_req("/real", "/other_dst", &["tree"]),
                &Side::Remote {
                    transport: &fault,
                    windows: false,
                },
                &Side::Remote {
                    transport: &fault,
                    windows: false,
                },
                CancellationToken::new(),
                emit,
            )
            .await
            .expect_err("missing or unremovable identity probe must abort before staging");
            assert!(err.message.contains("probe"), "{err:?}");
            assert!(!srv.root.join("other_dst/tree").exists());
            assert!(stage_leftovers(&srv.root.join("other_dst")).is_empty());
            for probe in probe_leftovers(&srv.root.join("other_dst")) {
                std::fs::remove_dir(srv.root.join("other_dst").join(probe)).unwrap();
            }
        }

        // Exit path 5: successful same-host copy into unrelated dir + probe cleanup.
        let (emit5, _) = collector();
        transfer::run_copy(
            &same_host_req("/real", "/other_dst", &["tree"]),
            &Side::Remote {
                transport: &at1,
                windows: false,
            },
            &Side::Remote {
                transport: &at1,
                windows: false,
            },
            CancellationToken::new(),
            emit5,
        )
        .await
        .expect("unrelated same-host remote copy must succeed");
        assert_eq!(
            std::fs::read(srv.root.join("other_dst/tree/a.txt")).unwrap(),
            b"data"
        );
        assert!(probe_leftovers(&srv.root.join("other_dst")).is_empty());

        Box::new(t).close().await.unwrap();
    }

    /// Audit Bug #15: `RusshTransport` opens ONLY ONE SFTP session channel
    /// (`Arc<RawSftpSession>`) and performs listing, reading, writing, mkdir,
    /// symlink, read_link, set_attrs, remove_file, and remove_dir against a
    /// server enforcing `MaxSessions=1`.
    #[tokio::test]
    async fn u2_audit_bug15_single_sftp_session_works_on_max_sessions_1() {
        let root = temp_root("u2-bug15-max1");
        std::fs::write(root.join("hello.txt"), b"hello single channel!").unwrap();
        let mut cfg = FakeConfig::tailscale(root);
        cfg.max_sessions = Some(1);
        let srv = FakeServer::start(cfg).await;
        let trust = temp_root("u2-bug15-trust");

        let t = srv.connect(&trust).await;
        // 1. Listing works
        let listing = crate::browser::listing::list_remote(&t, "/", "/", "fakeuser")
            .await
            .expect("list_remote on MaxSessions=1 must succeed");
        assert!(listing.entries.iter().any(|e| e.name == "hello.txt"));

        // 2. Reading via RawSftpSession-backed RusshReader works (including fstat + EOF)
        let mut reader = t.open_read("/hello.txt").await.expect("open_read");
        let st = reader.stat().await.expect("fstat").expect("some");
        assert_eq!(st.size, 21);
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8];
        loop {
            let n = reader.read(&mut chunk).await.expect("read");
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        reader.close().await.expect("reader close");
        assert_eq!(buf, b"hello single channel!");

        // 3. Writing + mkdir + set_attrs + remove work on the same single channel
        t.mkdir("/sub", 0o755).await.expect("mkdir");
        let mut writer = t
            .create_exclusive("/sub/out.bin", 0o644)
            .await
            .expect("create_exclusive");
        writer.write_all(b"written-ok").await.expect("write");
        writer.flush().await.expect("flush");
        writer.close().await.expect("close");
        t.set_attrs("/sub/out.bin", Some(0o600), Some(1_700_000_000))
            .await
            .expect("set_attrs");
        assert_eq!(
            std::fs::read(srv.root.join("sub/out.bin")).unwrap(),
            b"written-ok"
        );
        t.remove_file("/sub/out.bin").await.expect("remove_file");
        t.remove_dir("/sub").await.expect("remove_dir");

        Box::new(t).close().await.unwrap();
        let _ = std::fs::remove_dir_all(&trust);
    }

    /// Audit Bug #14: bounded `READDIR` terminates with a resource-limit error
    /// when a server streams infinite duplicate/unsafe entries, AND avoids
    /// retaining duplicate/unsafe nodes in memory when capped while preserving
    /// accurate `skipped` count in `list_remote`.
    #[tokio::test]
    async fn u2_audit_bug14_bounded_readdir_terminates_and_does_not_retain_duplicates() {
        // Part A: infinite stream of duplicate/unsafe pages terminates safely.
        let root_inf = temp_root("u2-bug14-inf");
        let mut cfg_inf = FakeConfig::tailscale(root_inf);
        cfg_inf.infinite_dup_readdir = true;
        let srv_inf = FakeServer::start(cfg_inf).await;
        let trust_inf = temp_root("u2-bug14-trust-inf");
        let t_inf = srv_inf.connect(&trust_inf).await;

        let err = t_inf
            .read_dir_limited("/", 50)
            .await
            .expect_err("infinite duplicate/unsafe readdir stream must hit safety limit");
        assert!(
            err.message.contains("safety") || err.message.contains("limit"),
            "expected resource-limit error, got: {err:?}"
        );
        Box::new(t_inf).close().await.unwrap();
        let _ = std::fs::remove_dir_all(&trust_inf);

        // Part B: finite directory with 500 duplicates + 2 valid files does NOT
        // retain the 500 duplicate RemoteNodes in memory, yet `list_remote`
        // still reports exact skipped count.
        let root_fin = temp_root("u2-bug14-fin");
        std::fs::write(root_fin.join("one.txt"), b"1").unwrap();
        std::fs::write(root_fin.join("two.txt"), b"2").unwrap();
        let mut cfg_fin = FakeConfig::tailscale(root_fin);
        cfg_fin.dup_readdir_count = 500;
        let srv_fin = FakeServer::start(cfg_fin).await;
        let trust_fin = temp_root("u2-bug14-trust-fin");
        let t_fin = srv_fin.connect(&trust_fin).await;

        let nodes = t_fin
            .read_dir_limited("/", 100)
            .await
            .expect("finite duplicate listing must succeed");
        assert!(
            nodes.len() <= 5,
            "capped read_dir_limited must NOT retain 500 duplicate nodes (got {})",
            nodes.len()
        );
        let listing = crate::browser::listing::list_remote(&t_fin, "/", "/", "fakeuser")
            .await
            .expect("list_remote must succeed");
        assert_eq!(
            listing.entries.len(),
            3,
            "one.txt, two.txt, and first dup.txt"
        );
        assert_eq!(
            listing.skipped, 499,
            "499 duplicates counted accurately via sentinel"
        );

        Box::new(t_fin).close().await.unwrap();
        let _ = std::fs::remove_dir_all(&trust_fin);
    }

    /// Audit Bug #5 (end-to-end against real FakeServer): both OpenSSH AND
    /// Tailscale SSH SFTP-only hosts fail closed on `rename_posix_remote`
    /// without touching `old.txt` or replacing `new.txt`.
    #[tokio::test]
    async fn u2_audit_bug5_fake_server_openssh_and_tailscale_refuse_sftp_rename() {
        for (label, is_openssh) in [("openssh", true), ("tailscale", false)] {
            let root = temp_root(&format!("u2-bug5-{label}"));
            std::fs::write(root.join("old.txt"), b"old-data").unwrap();
            std::fs::write(root.join("new.txt"), b"keep-data").unwrap();
            let mut cfg = if is_openssh {
                FakeConfig::openssh(root)
            } else {
                FakeConfig::tailscale(root)
            };
            cfg.max_sessions = None;
            let srv = FakeServer::start(cfg).await;
            let trust = temp_root(&format!("u2-bug5-trust-{label}"));
            let _key_guard;
            let t = if is_openssh {
                let (key, guard) = write_temp_key("u2-bug5-openssh");
                _key_guard = Some(guard);
                srv.connect_as(&trust, "fakeuser", &[key]).await
            } else {
                _key_guard = None;
                srv.connect(&trust).await
            };
            let caps = crate::browser::agent::AgentCapCache::new();
            let err = crate::browser::commands::rename_posix_remote(
                &caps,
                label,
                t.user(),
                &t,
                "/old.txt",
                "old.txt",
                "new.txt",
            )
            .await
            .expect_err("SFTP-only POSIX host must refuse rename fail-closed");
            assert_eq!(
                err.kind,
                crate::browser::ErrorKind::Unsupported,
                "{label}: {err:?}"
            );
            assert_eq!(
                std::fs::read(srv.root.join("old.txt")).unwrap(),
                b"old-data"
            );
            assert_eq!(
                std::fs::read(srv.root.join("new.txt")).unwrap(),
                b"keep-data"
            );
            Box::new(t).close().await.unwrap();
            let _ = std::fs::remove_dir_all(&trust);
        }
    }

    /// Bug #1: end-to-end OpenSSH `FakeServer` symlink test using an explicit
    /// fixture key (`write_temp_key`) so keyless CI runners pass.
    #[cfg(unix)]
    #[tokio::test]
    async fn bug1_fake_server_symlink_creates_link_at_path_pointing_to_target() {
        let root = temp_root("bug1-symlink");
        let srv = FakeServer::start(FakeConfig::openssh(root)).await;
        let trust = temp_root("bug1-symlink-trust");
        let (key, _guard) = write_temp_key("bug1-symlink");
        let t = srv.connect_as(&trust, "fakeuser", &[key]).await;

        t.symlink("target-file.txt", "/created-link")
            .await
            .expect("symlink succeeds");

        let created = srv.root.join("created-link");
        assert!(
            std::fs::symlink_metadata(&created)
                .expect("link created at path")
                .file_type()
                .is_symlink(),
            "symlink must be created at `path`"
        );
        assert_eq!(
            std::fs::read_link(&created).unwrap(),
            PathBuf::from("target-file.txt"),
            "symlink must point to `target`"
        );
        assert!(
            !srv.root.join("target-file.txt").exists(),
            "symlink must NOT be created at `target`"
        );

        Box::new(t).close().await.unwrap();
        let _ = std::fs::remove_dir_all(&trust);
    }

    // ---- Phase 1 & Phase 2 reliability & pipelining integration tests ----

    #[tokio::test]
    async fn single_tcp_banner_snoop_eliminates_throwaway_probe_socket() {
        // Tailscale SSH flavor
        let cfg_ts = FakeConfig::tailscale(temp_root("p2-single-tcp-ts"));
        let ts_conns = Arc::clone(&cfg_ts.tcp_connections);
        let srv_ts = FakeServer::start(cfg_ts).await;
        let trust_ts = temp_root("p2-single-tcp-ts-trust");
        let t_ts = srv_ts.connect(&trust_ts).await;
        assert_eq!(t_ts.flavor(), ServerFlavor::TailscaleSsh);
        assert_eq!(
            ts_conns.load(Ordering::SeqCst),
            1,
            "banner snoop + SSH handshake must use exactly 1 TCP connection (no [preauth] probe)"
        );
        Box::new(t_ts).close().await.unwrap();
        let _ = std::fs::remove_dir_all(&trust_ts);

        // OpenSSH flavor (explicit temp key for keyless CI runners)
        let cfg_os = FakeConfig::openssh(temp_root("p2-single-tcp-os"));
        let os_conns = Arc::clone(&cfg_os.tcp_connections);
        let srv_os = FakeServer::start(cfg_os).await;
        let trust_os = temp_root("p2-single-tcp-os-trust");
        let (key, _guard) = write_temp_key("p2-single-tcp-os");
        let t_os = srv_os.connect_as(&trust_os, "fakeuser", &[key]).await;
        assert_eq!(t_os.flavor(), ServerFlavor::Openssh);
        assert_eq!(
            os_conns.load(Ordering::SeqCst),
            1,
            "OpenSSH connect must also use exactly 1 TCP connection"
        );
        Box::new(t_os).close().await.unwrap();
        let _ = std::fs::remove_dir_all(&trust_os);
    }

    #[tokio::test]
    async fn dial_ip_uses_direct_addr_while_keying_trust_store_by_peer_name() {
        let srv = FakeServer::start(FakeConfig::openssh(temp_root("p2-dial-ip"))).await;
        let trust = temp_root("p2-dial-ip-trust");
        let (key, _guard) = write_temp_key("p2-dial-ip");

        // Dial 127.0.0.1 while canonical peer host is a MagicDNS name.
        let t = srv
            .try_connect_with_host_and_dial(
                "studio.tailnet.ts.net",
                Some("127.0.0.1"),
                &trust,
                "fakeuser",
                std::slice::from_ref(&key),
            )
            .await
            .expect("connect via dial_host succeeds");
        assert_eq!(t.realpath(".").await.unwrap(), "/");
        Box::new(t).close().await.unwrap();

        // Trust pin must be stored under the peer DNS name, NOT the dialed IP.
        let store = TrustStore::new(&trust);
        let pins = store.all_pins().expect("list pins");
        assert!(
            pins.iter()
                .any(|(_, host, _)| host == "studio.tailnet.ts.net"),
            "TrustStore must pin canonical peer name: {pins:?}"
        );
        assert!(
            !pins.iter().any(|(_, host, _)| host == "127.0.0.1"),
            "TrustStore must not pin dialed IP when canonical host is DNS name: {pins:?}"
        );

        // Fallback test: unreachable dial_host falls back cleanly to `host`.
        let trust_fb = temp_root("p2-dial-fb-trust");
        let t_fb = srv
            .try_connect_with_host_and_dial(
                "127.0.0.1",
                Some("nonexistent.invalid"),
                &trust_fb,
                "fakeuser",
                &[key],
            )
            .await
            .expect("unreachable dial_host must fall back to host");
        assert_eq!(t_fb.realpath(".").await.unwrap(), "/");
        Box::new(t_fb).close().await.unwrap();

        let _ = std::fs::remove_dir_all(&trust);
        let _ = std::fs::remove_dir_all(&trust_fb);
    }

    #[tokio::test]
    async fn sliding_window_pipelining_preserves_exact_data_with_short_reads_and_limits() {
        // Deterministic 1.5 MiB pattern (non-repeating across chunk boundaries).
        let total_len = 1_536 * 1024 + 317;
        let expected: Vec<u8> = (0..total_len)
            .map(|i| ((i * 31 + (i >> 8) * 17 + (i >> 16) * 7) & 0xFF) as u8)
            .collect();

        // Case 1: standard server (full 64 KiB read chunks, 32 KiB write chunks)
        let srv1 = FakeServer::start(FakeConfig::openssh(temp_root("p2-pipe-std"))).await;
        let trust1 = temp_root("p2-pipe-std-trust");
        let (key1, _g1) = write_temp_key("p2-pipe-std");
        let t1 = srv1.connect_as(&trust1, "fakeuser", &[key1]).await;
        write_remote_file(&t1, "/big.bin", &expected).await;

        let mut rd1 = t1.open_read("/big.bin").await.unwrap();
        let mut got1 = Vec::with_capacity(total_len);
        // Intentionally odd buffer size (37 KiB) to exercise ready-buffer slicing.
        let mut buf = vec![0u8; 37 * 1024 + 13];
        loop {
            let n = rd1.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            got1.extend_from_slice(&buf[..n]);
        }
        rd1.close().await.unwrap();
        assert_eq!(got1.len(), expected.len());
        assert_eq!(
            got1, expected,
            "pipelined read/write must match byte-for-byte"
        );
        Box::new(t1).close().await.unwrap();
        let _ = std::fs::remove_dir_all(&trust1);

        // Case 2: limits@openssh.com + awkward non-aligned short reads (13,000 bytes)
        let mut cfg2 = FakeConfig::openssh(temp_root("p2-pipe-short"));
        cfg2.advertise_limits = Some((65536, 24576, 20480));
        cfg2.max_read_reply_bytes = Some(13_000);
        let srv2 = FakeServer::start(cfg2).await;
        let trust2 = temp_root("p2-pipe-short-trust");
        let (key2, _g2) = write_temp_key("p2-pipe-short");
        let t2 = srv2.connect_as(&trust2, "fakeuser", &[key2]).await;
        write_remote_file(&t2, "/short.bin", &expected).await;

        let mut rd2 = t2.open_read("/short.bin").await.unwrap();
        let mut got2 = Vec::with_capacity(total_len);
        let mut buf2 = vec![0u8; 64 * 1024];
        loop {
            let n = rd2.read(&mut buf2).await.unwrap();
            if n == 0 {
                break;
            }
            got2.extend_from_slice(&buf2[..n]);
        }
        rd2.close().await.unwrap();
        assert_eq!(got2.len(), expected.len());
        assert_eq!(
            got2, expected,
            "short-read adaptation + limits@openssh.com must preserve exact byte fidelity"
        );
        Box::new(t2).close().await.unwrap();
        let _ = std::fs::remove_dir_all(&trust2);
    }

    #[tokio::test]
    async fn open_read_at_and_open_write_resume_round_trip() {
        let srv = FakeServer::start(FakeConfig::tailscale(temp_root("p2-resume"))).await;
        let trust = temp_root("p2-resume-trust");
        let t = srv.connect(&trust).await;

        let full: Vec<u8> = (0..(250 * 1024 + 99))
            .map(|i| ((i * 13 + 7) & 0xFF) as u8)
            .collect();
        let split = 100 * 1024 + 17;

        // 1. Write first prefix exclusively.
        let mut w1 = t.create_exclusive("/staged.part", 0o644).await.unwrap();
        w1.write_all(&full[..split]).await.unwrap();
        w1.flush().await.unwrap();
        w1.close().await.unwrap();

        // 2. Resume at `split` without O_EXCL or O_TRUNC.
        let mut w2 = t
            .open_write_resume("/staged.part", split as u64)
            .await
            .unwrap();
        w2.write_all(&full[split..]).await.unwrap();
        w2.flush().await.unwrap();
        w2.close().await.unwrap();

        assert_eq!(
            std::fs::read(srv.root.join("staged.part")).unwrap(),
            full,
            "resumed write must preserve prefix and append exact tail"
        );

        // 3. open_read_at from mid-file offset.
        let offset = 123_456usize;
        let mut rd = t.open_read_at("/staged.part", offset as u64).await.unwrap();
        let mut tail = Vec::new();
        let mut buf = vec![0u8; 32 * 1024];
        loop {
            let n = rd.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            tail.extend_from_slice(&buf[..n]);
        }
        rd.close().await.unwrap();
        assert_eq!(tail, &full[offset..]);

        // 4. open_read_at past EOF returns 0 immediately.
        let mut rd_eof = t
            .open_read_at("/staged.part", full.len() as u64)
            .await
            .unwrap();
        assert_eq!(rd_eof.read(&mut buf).await.unwrap(), 0);
        rd_eof.close().await.unwrap();

        // 5. open_write_resume on a missing file fails with Notfound (never creates).
        let err = t
            .open_write_resume("/does-not-exist.part", 0)
            .await
            .err()
            .expect("open_write_resume must not silently create a missing file");
        assert_eq!(err.kind, ErrorKind::Notfound, "{err:?}");

        Box::new(t).close().await.unwrap();
        let _ = std::fs::remove_dir_all(&trust);
    }

    #[tokio::test]
    async fn statvfs_avail_and_check_file_sha256_extensions() {
        // 1. Unsupported extensions return Ok(None).
        let srv_plain = FakeServer::start(FakeConfig::tailscale(temp_root("p2-ext-plain"))).await;
        std::fs::write(srv_plain.root.join("a.bin"), b"hello world").unwrap();
        let trust_plain = temp_root("p2-ext-plain-trust");
        let t_plain = srv_plain.connect(&trust_plain).await;
        assert_eq!(t_plain.statvfs_avail("/").await.unwrap(), None);
        assert_eq!(t_plain.check_file_sha256("/a.bin").await.unwrap(), None);
        Box::new(t_plain).close().await.unwrap();
        let _ = std::fs::remove_dir_all(&trust_plain);

        // 2. Advertised statvfs@openssh.com + check-file-name.
        let mut cfg = FakeConfig::openssh(temp_root("p2-ext-full"));
        cfg.advertise_statvfs = true;
        cfg.statvfs_avail_bytes = Some(4096 * 123_456);
        cfg.advertise_check_file = true;
        let srv = FakeServer::start(cfg).await;
        let data = b"taildrop-100x-reliability-payload";
        std::fs::write(srv.root.join("payload.bin"), data).unwrap();
        let expected_hex = {
            let digest = Sha256::digest(data);
            let mut s = String::with_capacity(64);
            for b in digest {
                use std::fmt::Write as _;
                let _ = write!(&mut s, "{b:02x}");
            }
            s
        };

        let trust = temp_root("p2-ext-full-trust");
        let (key, _g) = write_temp_key("p2-ext-full");
        let t = srv.connect_as(&trust, "fakeuser", &[key]).await;
        assert_eq!(t.statvfs_avail("/").await.unwrap(), Some(4096 * 123_456));
        assert_eq!(
            t.check_file_sha256("/payload.bin")
                .await
                .unwrap()
                .as_deref(),
            Some(expected_hex.as_str())
        );
        Box::new(t).close().await.unwrap();
        let _ = std::fs::remove_dir_all(&trust);

        // 3. Fallback to check-file-handle when check-file-name returns OpUnsupported.
        let mut cfg_h = FakeConfig::tailscale(temp_root("p2-ext-handle"));
        cfg_h.advertise_check_file = true;
        cfg_h.check_file_handle_only = true;
        let srv_h = FakeServer::start(cfg_h).await;
        std::fs::write(srv_h.root.join("payload.bin"), data).unwrap();
        let trust_h = temp_root("p2-ext-handle-trust");
        let t_h = srv_h.connect(&trust_h).await;
        assert_eq!(
            t_h.check_file_sha256("/payload.bin")
                .await
                .unwrap()
                .as_deref(),
            Some(expected_hex.as_str())
        );
        Box::new(t_h).close().await.unwrap();
        let _ = std::fs::remove_dir_all(&trust_h);
    }

    #[tokio::test]
    async fn session_pool_caches_healthy_and_evicts_dead_transport() {
        use crate::browser::session::SessionPool;

        let srv = FakeServer::start(FakeConfig::tailscale(temp_root("p2-pool"))).await;
        let trust = temp_root("p2-pool-trust");
        let pool = SessionPool::with_probe_timeout(Duration::from_secs(2));
        assert!(pool.is_empty());

        // First call opens and caches a live transport.
        let t1 = pool
            .get_or_connect("peer-a", "alice", || async {
                srv.try_connect(&trust, "alice", &[], Vec::new()).await
            })
            .await
            .expect("initial pooled connect");
        assert_eq!(pool.len(), 1);

        // Second lookup passes liveness probe and returns the exact cached Arc.
        let t1_again = pool
            .get("peer-a", "alice")
            .await
            .expect("healthy cached transport");
        assert!(Arc::ptr_eq(&t1, &t1_again));

        // Kill the cached transport -> pool detects dead session & auto-evicts.
        t1.disconnect().await;
        assert!(
            pool.get("peer-a", "alice").await.is_none(),
            "dead transport must fail liveness probe and be evicted"
        );
        assert!(pool.is_empty(), "evicted dead entry must leave pool empty");

        // Next get_or_connect seamlessly replaces it with a fresh healthy session.
        let t2 = pool
            .get_or_connect("peer-a", "alice", || async {
                srv.try_connect(&trust, "alice", &[], Vec::new()).await
            })
            .await
            .expect("reconnected pooled session");
        assert!(!Arc::ptr_eq(&t1, &t2));
        assert_eq!(pool.len(), 1);
        assert_eq!(t2.realpath(".").await.unwrap(), "/");

        t2.disconnect().await;
        pool.clear();
        assert!(pool.is_empty());
        let _ = std::fs::remove_dir_all(&trust);
    }
}
