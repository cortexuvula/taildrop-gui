//! All-platform wire/cache/guard tests. Windows filesystem tests live separately.
use super::*;
use crate::browser::transport::{RemoteNode, RemoteReader, RemoteWriter};
use std::collections::BTreeMap;
use std::sync::atomic::AtomicUsize;

fn proven() -> WinAgent {
    WinAgent::new(format!(
        r"C:\Users\alice\AppData\Local\TailFiles\agent-{SOURCE_HASH}.exe"
    ))
}

#[derive(Default)]
struct Wire {
    input: Vec<u8>,
    closed: bool,
    waits: usize,
}
struct MockChannel {
    wire: Arc<Mutex<Wire>>,
    out: Vec<u8>,
    offset: usize,
    rc: Option<u32>,
    err: String,
    hang_read: bool,
    fail_io: bool,
}
impl MockChannel {
    fn boxed(out: &[u8], rc: Option<u32>) -> (Box<dyn ExecChannel>, Arc<Mutex<Wire>>) {
        let wire = Arc::new(Mutex::new(Wire::default()));
        (
            Box::new(Self {
                wire: wire.clone(),
                out: out.to_vec(),
                offset: 0,
                rc,
                err: String::new(),
                hang_read: false,
                fail_io: false,
            }),
            wire,
        )
    }
}
#[async_trait]
impl ExecChannel for MockChannel {
    async fn write_all(&mut self, d: &[u8]) -> Result<(), BrowserError> {
        if self.fail_io {
            return Err(BrowserError::other("broken write pipe"));
        }
        self.wire.lock().unwrap().input.extend_from_slice(d);
        Ok(())
    }
    async fn read(&mut self, b: &mut [u8]) -> Result<usize, BrowserError> {
        assert!(
            self.wire.lock().unwrap().closed,
            "stdin EOF must precede reply reading"
        );
        if self.hang_read {
            std::future::pending::<()>().await;
        }
        let n = b.len().min(self.out.len() - self.offset);
        b[..n].copy_from_slice(&self.out[self.offset..self.offset + n]);
        self.offset += n;
        Ok(n)
    }
    async fn close_stdin(&mut self) -> Result<(), BrowserError> {
        self.wire.lock().unwrap().closed = true;
        if self.fail_io {
            return Err(BrowserError::other("broken EOF pipe"));
        }
        Ok(())
    }
    async fn wait_exit(&mut self, _: Duration) -> Option<u32> {
        let mut w = self.wire.lock().unwrap();
        assert!(w.closed);
        w.waits += 1;
        self.rc
    }
    fn stderr_tail(&self) -> String {
        if self.fail_io && self.wire.lock().unwrap().waits == 0 {
            return String::new();
        }
        self.err.clone()
    }
}

/// Every destination SFTP operation panics, except the explicit installer fixture.
/// This is shared by all-platform mock channels and the real Windows local child.
struct TestTransport {
    agent: Option<WinAgent>,
    exts: BTreeMap<String, String>,
    opens: AtomicUsize,
    commands: Mutex<Vec<String>>,
    wires: Mutex<Vec<Arc<Mutex<Wire>>>>,
    proof: Vec<u8>,
    installed: bool,
    mkdir_exists: bool,
    dir_stat: Option<RemoteNode>,
    dir_lstat: Option<RemoteNode>,
    compile_failures: AtomicUsize,
    source_paths: Mutex<HashSet<String>>,
    broken_pipes: bool,
    uploaded: Arc<Mutex<Vec<u8>>>,
    mutations: AtomicUsize,
    gate: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
    hang: bool,
    #[cfg(windows)]
    local_exe: Option<String>,
}
impl Default for TestTransport {
    fn default() -> Self {
        Self {
            agent: None,
            exts: Default::default(),
            opens: AtomicUsize::new(0),
            commands: Mutex::new(Vec::new()),
            wires: Mutex::new(Vec::new()),
            proof: b"1".to_vec(),
            installed: true,
            mkdir_exists: false,
            dir_stat: None,
            dir_lstat: None,
            compile_failures: AtomicUsize::new(0),
            source_paths: Mutex::default(),
            broken_pipes: false,
            uploaded: Arc::default(),
            mutations: AtomicUsize::new(0),
            gate: None,
            hang: false,
            #[cfg(windows)]
            local_exe: None,
        }
    }
}
impl TestTransport {
    fn agent() -> Self {
        Self {
            agent: Some(proven()),
            ..Self::default()
        }
    }
}
struct SourceWriter(Arc<Mutex<Vec<u8>>>);
#[async_trait]
impl RemoteWriter for SourceWriter {
    async fn write_all(&mut self, d: &[u8]) -> Result<(), BrowserError> {
        self.0.lock().unwrap().extend_from_slice(d);
        Ok(())
    }
    async fn flush(&mut self) -> Result<(), BrowserError> {
        Ok(())
    }
    async fn close(self: Box<Self>) -> Result<(), BrowserError> {
        Ok(())
    }
}
#[async_trait]
impl SftpTransport for TestTransport {
    async fn realpath(&self, _: &str) -> Result<String, BrowserError> {
        panic!("destination SFTP realpath not expected")
    }
    async fn read_dir(&self, _: &str) -> Result<Vec<RemoteNode>, BrowserError> {
        panic!("destination SFTP read_dir not expected")
    }
    async fn stat(&self, p: &str) -> Result<Option<RemoteNode>, BrowserError> {
        if let Some(node) = &self.dir_stat {
            assert_eq!(p, "/C:/Users/alice/AppData/Local/TailFiles");
            return Ok(Some(node.clone()));
        }
        panic!("destination SFTP stat not expected")
    }
    async fn lstat(&self, p: &str) -> Result<Option<RemoteNode>, BrowserError> {
        if let Some(node) = &self.dir_lstat {
            assert_eq!(p, "/C:/Users/alice/AppData/Local/TailFiles");
            return Ok(Some(node.clone()));
        }
        panic!("destination SFTP lstat not expected")
    }
    async fn mkdir(&self, p: &str, _: u32) -> Result<(), BrowserError> {
        assert!(!self.installed);
        assert_eq!(p, "/C:/Users/alice/AppData/Local/TailFiles");
        if self.mkdir_exists {
            return Err(BrowserError::new(
                ErrorKind::Exists,
                "TailFiles already exists",
            ));
        }
        self.mutations.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    async fn remove_file(&self, _: &str) -> Result<(), BrowserError> {
        panic!("Windows destination SFTP remove_file forbidden")
    }
    async fn remove_dir(&self, _: &str) -> Result<(), BrowserError> {
        panic!("Windows destination SFTP remove_dir forbidden")
    }
    async fn rename(&self, _: &str, _: &str) -> Result<(), BrowserError> {
        panic!("Windows destination SFTP rename forbidden")
    }
    async fn posix_rename(&self, _: &str, _: &str) -> Result<(), BrowserError> {
        panic!("Windows destination SFTP posix rename forbidden")
    }
    async fn hardlink(&self, _: &str, _: &str) -> Result<(), BrowserError> {
        panic!("Windows destination SFTP hardlink forbidden")
    }
    async fn symlink(&self, _: &str, _: &str) -> Result<(), BrowserError> {
        panic!("Windows destination SFTP symlink forbidden")
    }
    async fn read_link(&self, _: &str) -> Result<String, BrowserError> {
        panic!("destination SFTP readlink not expected")
    }
    async fn open_read(&self, _: &str) -> Result<Box<dyn RemoteReader>, BrowserError> {
        panic!("destination SFTP read not expected")
    }
    async fn create_exclusive(
        &self,
        p: &str,
        _: u32,
    ) -> Result<Box<dyn RemoteWriter>, BrowserError> {
        assert!(!self.installed);
        assert!(p.starts_with(&format!(
            "/C:/Users/alice/AppData/Local/TailFiles/agent-{SOURCE_HASH}"
        )));
        assert!(p.ends_with(".cs"));
        if !self.source_paths.lock().unwrap().insert(p.to_string()) {
            return Err(BrowserError::new(
                ErrorKind::Exists,
                "installer source already exists",
            ));
        }
        self.mutations.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(SourceWriter(self.uploaded.clone())))
    }
    async fn set_attrs(&self, _: &str, _: Option<u32>, _: Option<i64>) -> Result<(), BrowserError> {
        panic!("Windows destination SFTP attrs forbidden")
    }
    fn has_hardlink(&self) -> bool {
        true
    }
    fn has_posix_rename(&self) -> bool {
        true
    }
    fn extensions(&self) -> &BTreeMap<String, String> {
        &self.exts
    }
    fn win_agent(&self) -> Option<WinAgent> {
        self.agent.clone().filter(|a| a.proven())
    }
    async fn close(self: Box<Self>) -> Result<(), BrowserError> {
        Ok(())
    }
    async fn open_exec(&self, cmd: &str) -> Result<Box<dyn ExecChannel>, BrowserError> {
        self.opens.fetch_add(1, Ordering::SeqCst);
        self.commands.lock().unwrap().push(cmd.to_owned());
        #[cfg(windows)]
        if let Some(exe) = &self.local_exe {
            assert_eq!(cmd, format!("cmd /c \"{exe}\""));
            return windows::ChildChannel::spawn(exe).await;
        }
        if let Some((entered, release)) = &self.gate {
            entered.notify_one();
            release.notified().await;
        }
        tokio::task::yield_now().await;
        let mut rc = Some(0);
        let out = if cmd.starts_with("powershell ") {
            let script = decode_ps(cmd);
            if script.contains("GetFolderPath") {
                format!(
                    "C:\\Users\\alice\\AppData\\Local\r\n{}\r\n",
                    if self.installed { "True" } else { "False" }
                )
                .into_bytes()
            } else {
                assert!(script.contains("Add-Type"));
                if self
                    .compile_failures
                    .compare_exchange(1, 0, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
                {
                    rc = Some(1);
                    b"compile refused".to_vec()
                } else {
                    b"installed\r\n".to_vec()
                }
            }
        } else {
            self.proof.clone()
        };
        let (mut ch, wire) = MockChannel::boxed(&out, rc);
        self.wires.lock().unwrap().push(wire);
        if self.hang {
            ch = Box::new(MockChannel {
                wire: Arc::new(Mutex::new(Wire::default())),
                out,
                offset: 0,
                rc: Some(0),
                err: String::new(),
                hang_read: true,
                fail_io: false,
            });
        }
        if self.broken_pipes {
            ch = Box::new(MockChannel {
                wire: self.wires.lock().unwrap().last().unwrap().clone(),
                out: Vec::new(),
                offset: 0,
                rc: Some(9009),
                err: "is not recognized as an internal or external command".to_string(),
                hang_read: false,
                fail_io: true,
            });
        }
        Ok(ch)
    }
}
fn decode_ps(cmd: &str) -> String {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(cmd.split_whitespace().last().unwrap())
        .unwrap();
    String::from_utf16(
        &bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
            .collect::<Vec<_>>(),
    )
    .unwrap()
}

/// Upstream reference: the exact WIN_AGENT_CS runtime body vendored from
/// omarchy-tailnet-files c95f1b7 (bin/tailfiles:1495–2216). Immutable; the
/// active `agent.cs` is a reviewed successor that intentionally diverges.
const UPSTREAM_AGENT_CS: &str = include_str!("../../../agents/agent.upstream-c95f1b7.cs");
const UPSTREAM_SOURCE_HASH: &str = "cfa1c1af6b161718";
const UPSTREAM_AGENT_SHA256: &str =
    "cfa1c1af6b1617180b3297d5e0f69b8c6dc322ce85807aba1ab47099fdaa5133";
/// Pin of the ACTIVE successor bytes (owner-approved busy-file replacement
/// divergence + Agent Protocol v2; see agents/THIRD_PARTY.md for the reviewed delta).
const AGENT_CS_SHA256: &str = "b2cf945f53d86dc11c0b4ce84f9fb5bf72d69b2637b71bf51756b6e7b8da4262";

#[test]
fn vendored_csharp_upstream_reference_is_immutable() {
    use sha2::{Digest, Sha256};
    let hash = format!("{:x}", Sha256::digest(UPSTREAM_AGENT_CS.as_bytes()));
    assert_eq!(hash, UPSTREAM_AGENT_SHA256);
    assert_eq!(&hash[..16], UPSTREAM_SOURCE_HASH);
    assert!(UPSTREAM_AGENT_CS.contains("public class Pipe : Stream"));
    assert!(!UPSTREAM_AGENT_CS.contains('\r'));
    // The legacy replacement rename (classic FileRenameInformation, boolean
    // ReplaceIfExists) is preserved verbatim in the reference payload.
    assert!(UPSTREAM_AGENT_CS.contains("Marshal.WriteByte(buf, 0, (byte)(replace ? 1 : 0));"));
    assert!(UPSTREAM_AGENT_CS.contains("(uint)size, 10);"));
}

#[test]
fn vendored_csharp_active_successor_is_pinned_divergence() {
    use sha2::{Digest, Sha256};
    let hash = format!("{:x}", Sha256::digest(AGENT_CS.as_bytes()));
    assert_eq!(hash, AGENT_CS_SHA256);
    assert_eq!(&hash[..16], SOURCE_HASH);
    assert!(AGENT_CS.contains("public class Pipe : Stream"));
    assert!(!AGENT_CS.contains('\r'));
    // The reviewed delta, source-bound: a replacing rename requests
    // FileRenameInformationEx with REPLACE_IF_EXISTS|POSIX_SEMANTICS as a
    // DWORD at offset 0; a non-replacing rename keeps class 10 and flags 0.
    assert!(AGENT_CS.contains("Marshal.WriteInt32(buf, 0, replace ? 3 : 0);"));
    assert!(AGENT_CS.contains("(uint)size, replace ? 65 : 10);"));
    // Audit Bug #21: Top and CmdDelete convert validated absolute drive paths
    // to extended-length DOS spelling (`\\?\C:\...`) and avoid .NET 4.x
    // System.IO.Path MAX_PATH APIs on long paths.
    assert!(AGENT_CS.contains("ExtendedWinPath(norm)"));
    assert!(AGENT_CS.contains("NormalizeDrivePath("));
    assert!(AGENT_CS.contains("SplitDriveParentLeaf("));
    assert!(!AGENT_CS.contains("Path.GetFullPath("));
    assert!(!AGENT_CS.contains("Path.GetDirectoryName("));
    assert!(!AGENT_CS.contains("Path.GetFileName("));
    // Audit Bug #14: CmdDelete resolves USERPROFILE via Top() + GetFinalPathNameByHandleW
    // and enforces both resolved path and FileId (Same) checks.
    assert!(AGENT_CS.contains("FinalPath(homeHandle"));
    assert!(AGENT_CS.contains("ProtectsHome("));
    assert!(AGENT_CS.contains("Same(targetInfo, homeInfo)"));
    // Audit Bug #62: SetTime clamps mtime into valid Win32 FILETIME range.
    assert!(AGENT_CS.contains("910692730085L"));
    // Never disguise the active divergence as upstream byte equivalence.
    assert_ne!(AGENT_CS.as_bytes(), UPSTREAM_AGENT_CS.as_bytes());
}
#[test]
fn fixed_loader_is_utf16le_and_installer_has_pid_publish() {
    let script = "$d = 'café'; '😀'";
    let cmd = win_ps(script);
    assert_eq!(decode_ps(&cmd), script);
    assert!(
        cmd.starts_with("powershell -NoProfile -NonInteractive -InputFormat None -EncodedCommand ")
    );
    let s = compile_script(r"C:\Users\alice\AppData\Local\TailFiles", "agent-test.cs");
    for marker in [
        "$PID",
        "Add-Type -OutputAssembly $tmp -OutputType ConsoleApplication",
        "Move-Item -LiteralPath $tmp",
        "Remove-Item -LiteralPath $tmp",
    ] {
        assert!(s.contains(marker));
    }
}
#[test]
fn windows_absolute_and_nested_names_refuse_devices_and_shell_paths() {
    for p in ["/C:/Users/alice", r"C:\Users\alice", "C:/"] {
        validate_absolute(p).unwrap();
    }
    for p in [
        "/tmp/x",
        "/C:/CON/x",
        "C:/safe/AUX.txt",
        r"C:\safe\..\x",
        "C:/safe//x",
        "C:/safe/x.",
        "C:/safe/x ",
    ] {
        assert!(validate_absolute(p).is_err(), "{p}");
    }
    for p in [
        "x/CON/a",
        "x/aux.txt",
        "../x",
        "x/./y",
        "x//y",
        "x/a:b",
        r"x/a\b",
        "x/COM1.ext",
    ] {
        assert!(validate_relative(p).is_err(), "{p}");
    }
    for s in ["%", "$", "`", "&", ";", "!", "(", ")", "\n", "\""] {
        assert!(shell_path(&format!("C:\\Users\\a{s}b\\AppData")).is_err());
    }
    assert!(validate_exe(r"C:\TailFiles\agent-wrong.exe").is_err());
}
#[test]
fn protocol_exact_no_perl_prefix_or_shell_data() {
    assert_eq!(
        fields("exists", &["C:/data", "2", "one", "two"]).unwrap(),
        b"exists\0C:/data\x002\0one\0two\0"
    );
    assert_eq!(
        fields(
            "recv",
            &["C:/data", ".tailfiles-incoming-0123456789abcdef", "keep"]
        )
        .unwrap(),
        b"recv\0C:/data\0.tailfiles-incoming-0123456789abcdef\0keep\0"
    );
    assert!(fields("recv", &["bad\0field"]).is_err());
}
#[test]
fn failure_taxonomy_and_shared_revocation() {
    for (rc, kind) in [
        (17, ErrorKind::Exists),
        (4, ErrorKind::Notfound),
        (3, ErrorKind::Denied),
        (5, ErrorKind::Denied),
        (2, ErrorKind::Other),
    ] {
        assert_eq!(classify_failure(Some(rc), "short input").kind, kind);
    }
    assert_eq!(classify_failure(None, "").kind, ErrorKind::Unreachable);
    let a = proven();
    let b = a.clone();
    assert_eq!(
        a.failure(
            Some(1),
            "is not recognized as an internal or external command"
        )
        .kind,
        ErrorKind::Unsupported
    );
    assert!(!b.proven());
    assert!(b.command().is_err());
}
#[tokio::test]
async fn existing_exe_needs_exact_known_answer_and_account_singleflight() {
    let cache = WinAgentCache::default();
    let t = TestTransport::default();
    let (a, b) = tokio::join!(
        cache.get_or_probe("h", "alice", &t),
        cache.get_or_probe("h", "alice", &t)
    );
    assert!(a.unwrap().proven());
    assert!(b.unwrap().proven());
    assert_eq!(t.opens.load(Ordering::SeqCst), 2);
    assert!(cache.get("h", "bob").is_none());
    assert!(cache.get("other", "alice").is_none());
    let wires = t.wires.lock().unwrap();
    assert_eq!(
        wires[1].lock().unwrap().input,
        fields(
            "exists",
            &[
                r"C:\Users\alice\AppData\Local\TailFiles",
                "1",
                &format!("agent-{SOURCE_HASH}.exe")
            ]
        )
        .unwrap()
    );
    drop(wires);
    let a = cache.get("h", "alice").unwrap();
    cache.invalidate_host("h");
    assert!(!a.proven());
    assert!(cache.get("h", "alice").is_none());
    assert_eq!(t.mutations.load(Ordering::SeqCst), 0);
}
#[tokio::test]
async fn forged_existing_exe_and_installed_marker_never_grant_capability() {
    for proof in [b"".as_slice(), b"0", b"11", b"1\n", b"installed"] {
        let t = TestTransport {
            proof: proof.to_vec(),
            ..TestTransport::default()
        };
        assert!(WinAgentCache::default()
            .get_or_probe("h", "u", &t)
            .await
            .is_none());
        assert_eq!(t.mutations.load(Ordering::SeqCst), 0);
    }
    let t = TestTransport {
        installed: false,
        proof: b"0".to_vec(),
        ..TestTransport::default()
    };
    assert!(WinAgentCache::default()
        .get_or_probe("h", "u", &t)
        .await
        .is_none());
    assert_eq!(*t.uploaded.lock().unwrap(), AGENT_CS.as_bytes());
    assert_eq!(t.mutations.load(Ordering::SeqCst), 2);
}
#[tokio::test]
async fn installer_source_is_the_only_sftp_write_and_is_hash_bound() {
    let t = TestTransport {
        installed: false,
        ..TestTransport::default()
    };
    let a = WinAgentCache::default()
        .get_or_probe("h", "u", &t)
        .await
        .unwrap();
    assert!(a.proven());
    assert_eq!(t.opens.load(Ordering::SeqCst), 3);
    assert_eq!(*t.uploaded.lock().unwrap(), AGENT_CS.as_bytes());
    assert_eq!(t.mutations.load(Ordering::SeqCst), 2);
}
#[tokio::test]
async fn invalidate_inflight_probe_does_not_resurrect_or_retarget() {
    let cache = Arc::new(WinAgentCache::default());
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let t = Arc::new(TestTransport {
        gate: Some((entered.clone(), release.clone())),
        ..TestTransport::default()
    });
    let c = cache.clone();
    let tt = t.clone();
    let task = tokio::spawn(async move { c.get_or_probe("h", "alice", tt.as_ref()).await });
    entered.notified().await;
    cache.invalidate_host("h");
    release.notify_one();
    entered.notified().await;
    release.notify_one();
    assert!(task.await.unwrap().is_none());
    assert!(cache.get("h", "alice").is_none());
}
#[tokio::test]
async fn cache_is_bounded_and_missing_helper_requires_reproof() {
    let cache = WinAgentCache::default();
    let t = TestTransport::default();
    let a = cache.get_or_probe("h", "u", &t).await.unwrap();
    a.failure(Some(1), "not recognized");
    assert!(cache.get("h", "u").is_none());
    assert!(cache.get_or_probe("h", "u", &t).await.is_some());
    assert_eq!(t.opens.load(Ordering::SeqCst), 4);
    for i in 1..CACHE_CAP {
        cache.inner.lock().unwrap().insert(
            format!("{i}\0u"),
            CacheEntry {
                at: Instant::now(),
                active: Arc::new(AtomicBool::new(true)),
                cell: Arc::new(OnceCell::new()),
            },
        );
    }
    assert!(cache.get_or_probe("overflow", "u", &t).await.is_none());
    assert_eq!(cache.inner.lock().unwrap().len(), CACHE_CAP);
    assert_eq!(t.opens.load(Ordering::SeqCst), 4);
}
#[tokio::test]
async fn capture_caps_while_reading_and_times_out_before_wait_exit() {
    let t = TestTransport {
        proof: vec![b'x'; 8192],
        ..TestTransport::default()
    };
    let e = capture(&t, "agent", b"", Duration::from_millis(100), 16)
        .await
        .unwrap_err();
    assert!(e.message.contains("cap"));
    assert!(t.wires.lock().unwrap()[0].lock().unwrap().closed);
    let t = TestTransport {
        hang: true,
        ..TestTransport::default()
    };
    let e = capture(&t, "agent", b"", Duration::from_millis(20), 16)
        .await
        .unwrap_err();
    assert_eq!(e.kind, ErrorKind::Unreachable);
}
#[tokio::test]
async fn sink_validates_every_component_and_skips_links_without_l() {
    let (ch, w) = MockChannel::boxed(b"Z", Some(0));
    let mut sink = WinAgentSink::start(ch, proven(), "C:/data", "0123456789abcdef", true)
        .await
        .unwrap();
    let prefix = w.lock().unwrap().input.len();
    for p in ["x/CON/a", "x/AUX.txt", "x/../a", "x/a."] {
        assert!(sink.dir_begin(p, 0, 0).await.is_err());
        assert_eq!(w.lock().unwrap().input.len(), prefix);
    }
    assert!(!sink.symlink("safe-link", "whatever").await.unwrap());
    assert_eq!(w.lock().unwrap().input.len(), prefix);
    sink.dir_begin("folder", 0o755, 123).await.unwrap();
    let meta = FileMeta {
        size: 3,
        mode: 0o644,
        mtime: 123,
    };
    sink.file_begin("folder/a", &meta).await.unwrap();
    sink.file_chunk(b"abc").await.unwrap();
    sink.file_end(0, 0).await.unwrap();
    sink.dir_end().await.unwrap();
    sink.place(&[], true).await.unwrap();
    sink.remove().await.unwrap();
    let wire = w.lock().unwrap();
    let mut expected = fields(
        "recv",
        &["C:/data", ".tailfiles-incoming-0123456789abcdef", "replace"],
    )
    .unwrap();
    expected.extend(agent::d_record("folder", 0o755, 123).unwrap());
    expected.extend(agent::f_record("folder/a", 0o644, 123, 3).unwrap());
    expected.extend(b"abcZ");
    assert_eq!(wire.input, expected);
    assert!(wire.closed);
}
#[tokio::test]
async fn replace_merge_rejects_case_variants_before_second_header() {
    for (first, second) in [
        ("A", "a"),
        ("folder/A", "folder/a"),
        ("Folder/a", "folder/b"),
    ] {
        let (ch, w) = MockChannel::boxed(b"Z", Some(0));
        let mut s = WinAgentSink::start(ch, proven(), "C:/data", "0123456789abcdef", true)
            .await
            .unwrap();
        let meta = FileMeta {
            size: 0,
            mode: 0,
            mtime: 0,
        };
        s.file_begin(first, &meta).await.unwrap();
        s.file_end(0, 0).await.unwrap();
        let before = w.lock().unwrap().input.len();
        assert_eq!(
            s.file_begin(second, &meta).await.unwrap_err().kind,
            ErrorKind::Denied
        );
        assert_eq!(w.lock().unwrap().input.len(), before);
        s.remove().await.unwrap();
    }
}
#[tokio::test]
async fn w3_overflow_remote_child_is_refused_before_any_offending_header() {
    let child = "a".repeat(32_769);
    // Source-side names may be legal on a non-Windows server; destination
    // admission must independently reject before C#'s ushort length conversion.
    assert!(super::super::listing::safe_remote_name(&child));
    let rel = format!("tree/{child}");
    for directory in [false, true] {
        let (ch, wire) = MockChannel::boxed(b"Z", Some(0));
        let mut sink = WinAgentSink::start(ch, proven(), "C:/data", "0123456789abcdef", false)
            .await
            .unwrap();
        sink.dir_begin("tree", 0o755, 123).await.unwrap();
        let before = wire.lock().unwrap().input.clone();
        let result = if directory {
            sink.dir_begin(&rel, 0o755, 123).await
        } else {
            sink.file_begin(
                &rel,
                &FileMeta {
                    size: 0,
                    mode: 0o644,
                    mtime: 123,
                },
            )
            .await
        };
        assert_eq!(result.unwrap_err().kind, ErrorKind::Denied);
        assert_eq!(
            wire.lock().unwrap().input,
            before,
            "offending header emitted"
        );
        assert!(sink.symlink(&rel, "target").await.is_err());
        sink.remove().await.unwrap();
    }
}

#[tokio::test]
async fn w3_overlong_components_are_refused_by_absolute_paths_and_every_verb() {
    for name in ["a".repeat(256), "😀".repeat(128), "a".repeat(32_769)] {
        let t = TestTransport::agent();
        let path = format!("C:/data/{name}");
        assert!(validate_absolute(&path).is_err());
        assert!(WinAgentSink::open(&t, &path, "0123456789abcdef", false)
            .await
            .is_err());
        assert!(exists(&t, "C:/data", std::slice::from_ref(&name))
            .await
            .is_err());
        assert!(rename(&t, "C:/data", &name, "ok").await.is_err());
        assert!(rename(&t, "C:/data", "ok", &name).await.is_err());
        assert!(delete(&t, &[path]).await.is_err());
        assert!(mkdir(&t, "C:/data", &name).await.is_err());
        assert_eq!(t.opens.load(Ordering::SeqCst), 0);
        assert!(t.wires.lock().unwrap().is_empty());
        assert_eq!(t.mutations.load(Ordering::SeqCst), 0);
    }
    for name in ["a".repeat(255), format!("{}a", "😀".repeat(127))] {
        validate_absolute(&format!("C:/{name}")).unwrap();
        validate_relative(&format!("tree/{name}")).unwrap();
    }
}

#[tokio::test]
async fn short_and_oversize_payloads_fail_and_cleanup_is_eof_only() {
    let (ch, w) = MockChannel::boxed(b"", Some(2));
    let mut s = WinAgentSink::start(ch, proven(), "C:/data", "0123456789abcdef", false)
        .await
        .unwrap();
    s.file_begin(
        "a",
        &FileMeta {
            size: 4,
            mode: 0,
            mtime: 0,
        },
    )
    .await
    .unwrap();
    assert!(s.file_chunk(b"12345").await.is_err());
    s.file_chunk(b"1").await.unwrap();
    assert!(s.file_end(0, 0).await.is_err());
    assert!(s.place(&[], false).await.is_err());
    s.remove().await.unwrap();
    assert!(w.lock().unwrap().closed);
    assert!(!w.lock().unwrap().input.ends_with(b"Z"));
}
#[tokio::test]
async fn unproven_windows_writes_never_open_exec_or_mutate_sftp() {
    let t = TestTransport::default();
    assert!(WinAgentSink::open(&t, "C:/data", "0123456789abcdef", false)
        .await
        .is_err());
    assert!(mkdir(&t, "C:/data", "x").await.is_err());
    assert!(rename(&t, "C:/data", "x", "y").await.is_err());
    assert!(delete(&t, &["C:/data/x".into()]).await.is_err());
    assert!(exists(&t, "C:/data", &["x".into()]).await.is_err());
    assert_eq!(t.opens.load(Ordering::SeqCst), 0);
    assert_eq!(t.mutations.load(Ordering::SeqCst), 0);
}
#[tokio::test]
async fn w1_mkdir_command_adapter_keeps_drive_root_absolute() {
    for parent in ["/C:/", "C:/", "/C:/nested/", "C:/nested/"] {
        let t = TestTransport {
            proof: b"Z".to_vec(),
            ..TestTransport::agent()
        };
        let path = format!("{parent}folder");
        super::super::commands::mkdir_windows_remote(&t, &path, "folder")
            .await
            .unwrap_or_else(|e| panic!("mkdir {path}: {e}"));
        let wire = t.wires.lock().unwrap()[0].lock().unwrap().input.clone();
        let expected_parent = if parent.ends_with("nested/") {
            parent.trim_end_matches('/')
        } else {
            parent
        };
        assert!(wire.starts_with(format!("recv\0{expected_parent}\0").as_bytes()));
        assert_eq!(t.mutations.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn w1_rename_command_adapter_keeps_drive_root_absolute() {
    for parent in ["/C:/", "C:/", "/C:/nested/", "C:/nested/"] {
        let t = TestTransport::agent();
        let old = format!("{parent}old");
        let new = format!("{parent}new");
        super::super::commands::rename_windows_remote(&t, &old, &new, "old", "new")
            .await
            .unwrap_or_else(|e| panic!("rename {old}: {e}"));
        let wire = t.wires.lock().unwrap()[0].lock().unwrap().input.clone();
        let expected_parent = if parent.ends_with("nested/") {
            parent.trim_end_matches('/')
        } else {
            parent
        };
        assert_eq!(
            wire,
            format!("rename\0{expected_parent}\0old\0new\0").as_bytes()
        );
        assert_eq!(t.mutations.load(Ordering::SeqCst), 0);
    }
    assert!(validate_absolute("/C:").is_err());
    assert!(validate_absolute("C:").is_err());
}

#[tokio::test]
async fn proven_windows_mutations_use_only_native_verbs_and_mkdir_d_z() {
    let t = TestTransport {
        proof: b"Z".to_vec(),
        ..TestTransport::agent()
    };
    let before = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    mkdir(&t, "C:/data", "folder").await.unwrap();
    let after = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let input = t.wires.lock().unwrap()[0].lock().unwrap().input.clone();
    assert!(input.starts_with(b"recv\0C:/data\0.tailfiles-incoming-"));
    let parts: Vec<_> = input.split(|b| *b == 0).collect();
    assert_eq!(parts.len(), 8);
    assert_eq!(parts[7], b"Z");
    assert_eq!(parts[3], b"keep");
    assert_eq!(parts[4], b"Dfolder");
    assert_eq!(parts[5], b"493");
    let tail = std::str::from_utf8(parts[6]).unwrap();
    let mtime: u64 = tail.parse().unwrap();
    assert!(
        (before..=after).contains(&mtime),
        "mkdir mtime {mtime} outside [{before}, {after}]"
    );
    rename(&t, "C:/data", "a", "b").await.unwrap();
    delete(&t, &["C:/data/x".into()]).await.unwrap();
    {
        let wires = t.wires.lock().unwrap();
        assert_eq!(wires[1].lock().unwrap().input, b"rename\0C:/data\0a\0b\0");
        assert_eq!(wires[2].lock().unwrap().input, b"delete\x001\0C:/data/x\0");
    }
    assert_eq!(t.mutations.load(Ordering::SeqCst), 0);
    let t = TestTransport::agent();
    assert_eq!(
        exists(&t, "C:/data", &["x".into()]).await.unwrap(),
        vec!["x"]
    );
}
#[test]
fn probe_wire_defaults_false_and_preflight_requires_matching_capability() {
    let p = super::super::probe::build_probe_info(
        "/C:/Users/alice".into(),
        "windows".into(),
        super::super::ServerFlavor::OpensshWindows,
        "alice".into(),
        BTreeMap::new(),
    );
    let mut v = serde_json::to_value(&p).unwrap();
    assert_eq!(v["winAgent"], false);
    v.as_object_mut().unwrap().remove("winAgent");
    assert!(
        !serde_json::from_value::<super::super::ProbeInfo>(v)
            .unwrap()
            .win_agent
    );
    let mut req = super::super::CopyRequest {
        src_target: "local".into(),
        src_user: None,
        src_dir: "/src".into(),
        dst_target: "h".into(),
        dst_user: Some("alice".into()),
        dst_dir: "C:/data".into(),
        names: vec!["a".into()],
        replace: false,
        replace_names: None,
    };
    assert_eq!(
        super::super::transfer::preflight_with_cap(&req, true, false)
            .unwrap_err()
            .kind,
        ErrorKind::Unsupported
    );
    super::super::transfer::preflight_with_cap(&req, true, true).unwrap();
    req.names = vec!["CON".into()];
    assert_eq!(
        super::super::transfer::preflight_with_cap(&req, true, true)
            .unwrap_err()
            .kind,
        ErrorKind::Denied
    );
    req.names = vec!["a".into()];
    req.src_target = "h".into();
    req.src_user = Some("bob".into());
    assert_eq!(
        super::super::transfer::preflight_with_cap(&req, true, true)
            .unwrap_err()
            .kind,
        ErrorKind::Account
    );
}

#[tokio::test]
async fn sink_parses_conflicts_errors_and_final_z_with_bounded_exit() {
    let (ch, wire) = MockChannel::boxed(b"Cexists\0Ebad\0Z", Some(0));
    let mut sink = WinAgentSink::start(ch, proven(), "C:/data", "0123456789abcdef", false)
        .await
        .unwrap();
    let (conflicts, errors) = sink.place(&[], false).await.unwrap();
    assert_eq!(conflicts, vec!["exists"]);
    assert_eq!(
        errors,
        vec![(
            "bad".to_string(),
            "Windows helper placement failed".to_string()
        )]
    );
    sink.remove().await.unwrap();
    assert!(wire.lock().unwrap().closed);
    assert_eq!(wire.lock().unwrap().waits, 1);
}

#[tokio::test]
async fn failed_install_source_cannot_poison_next_attempt() {
    let t = TestTransport {
        installed: false,
        compile_failures: AtomicUsize::new(1),
        ..TestTransport::default()
    };
    assert!(install_and_prove(&t).await.is_err());
    // Preserve the failed attempt's source, just as an interrupted remote
    // compile may. The next attempt must not overwrite or unlink that name.
    let prior = t.source_paths.lock().unwrap().clone();
    assert_eq!(prior.len(), 1);
    assert!(install_and_prove(&t).await.unwrap().proven());
    let paths = t.source_paths.lock().unwrap();
    assert_eq!(paths.len(), 2);
    assert!(prior.is_subset(&paths));
}

#[tokio::test]
async fn installer_refuses_symlinked_tailfiles_dir_and_accepts_real_dir() {
    let followed_real_dir = RemoteNode {
        name: String::new(),
        is_dir: true,
        is_symlink: false,
        is_regular: false,
        is_unknown: false,
        size: 0,
        mtime: 0,
        perm: 0o700,
    };
    // Both symlink shapes (standard POSIX symlink with is_dir=false, and a
    // Windows-style directory symlink with is_dir=true + is_symlink=true)
    // must be refused even when stat() would follow to a real directory.
    for is_dir in [false, true] {
        let symlink_node = RemoteNode {
            name: String::new(),
            is_dir,
            is_symlink: true,
            is_regular: false,
            is_unknown: false,
            size: 0,
            mtime: 0,
            perm: 0o777,
        };
        let t = TestTransport {
            installed: false,
            mkdir_exists: true,
            dir_stat: Some(followed_real_dir.clone()),
            dir_lstat: Some(symlink_node),
            ..TestTransport::default()
        };
        let err = install_and_prove(&t)
            .await
            .expect_err("symlinked TailFiles dir must be refused");
        assert_eq!(err.kind, ErrorKind::Exists);
        assert!(
            t.uploaded.lock().unwrap().is_empty(),
            "installer must not upload source into a symlinked TailFiles dir"
        );
        assert_eq!(t.mutations.load(Ordering::SeqCst), 0);
    }

    // A genuine existing TailFiles directory (non-symlink) still succeeds.
    let t = TestTransport {
        installed: false,
        mkdir_exists: true,
        dir_lstat: Some(followed_real_dir),
        ..TestTransport::default()
    };
    assert!(install_and_prove(&t).await.unwrap().proven());
    assert_eq!(*t.uploaded.lock().unwrap(), AGENT_CS.as_bytes());
    assert_eq!(t.mutations.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn missing_helper_revokes_proof_even_when_write_and_eof_both_fail() {
    let a = proven();
    let t = TestTransport {
        agent: Some(a.clone()),
        broken_pipes: true,
        ..TestTransport::default()
    };
    assert!(WinAgentSink::open(&t, "C:/data", "0123456789abcdef", false)
        .await
        .is_err());
    assert!(
        !a.proven(),
        "EOF failure must not bypass missing-helper diagnostics"
    );
    assert!(t.wires.lock().unwrap()[0].lock().unwrap().waits > 0);

    let a = proven();
    let t = TestTransport {
        agent: Some(a.clone()),
        broken_pipes: true,
        ..TestTransport::default()
    };
    assert!(rename(&t, "C:/data", "a", "b").await.is_err());
    assert!(
        !a.proven(),
        "verb EOF failure must still consume exit diagnostics"
    );
}

#[tokio::test]
async fn proven_windows_engine_streams_remote_source_only_through_csharp_sink() {
    use crate::browser::fake::{temp_root, write_temp_key, FakeConfig, FakeServer};
    use crate::browser::transfer::{run_copy, Side};
    let root = temp_root("m3-engine");
    std::fs::create_dir_all(root.join("source/nested")).unwrap();
    std::fs::write(root.join("source/nested/a"), b"actual source bytes").unwrap();
    let srv = FakeServer::start(FakeConfig::openssh(root)).await;
    // OpenSSH requires publickey auth, even on loopback. Never depend on
    // the developer's default key files or ssh-agent being available.
    let (key, _key_guard) = write_temp_key("m3-engine");
    let src = srv
        .connect_as(&srv.root.join("trust"), "fakeuser", &[key])
        .await;
    let dst = TestTransport {
        proof: b"Z".to_vec(),
        ..TestTransport::agent()
    };
    let req = crate::browser::CopyRequest {
        src_target: "source".into(),
        src_user: Some("fakeuser".into()),
        src_dir: "/source".into(),
        dst_target: "windows".into(),
        dst_user: Some("alice".into()),
        dst_dir: "C:/data".into(),
        names: vec!["nested".into()],
        replace: false,
        replace_names: None,
    };
    let outcome = run_copy(
        &req,
        &Side::Remote {
            transport: &src,
            windows: false,
        },
        &Side::Remote {
            transport: &dst,
            windows: true,
        },
        tokio_util::sync::CancellationToken::new(),
        Arc::new(|_, _, _| {}),
    )
    .await
    .unwrap();
    assert_eq!(outcome.bytes, b"actual source bytes".len() as u64);
    assert_eq!(outcome.skipped, 0);
    assert_eq!(dst.opens.load(Ordering::SeqCst), 1);
    assert_eq!(dst.mutations.load(Ordering::SeqCst), 0);
    let input = dst.wires.lock().unwrap()[0].lock().unwrap().input.clone();
    assert!(input.starts_with(b"recv\0C:/data\0.tailfiles-incoming-"));
    assert!(input
        .windows(b"Fnested/a\0".len())
        .any(|w| w == b"Fnested/a\0"));
    assert!(input.ends_with(b"actual source bytesZ"));
    Box::new(src).close().await.unwrap();
}

/// Finding #8 (P1): `WinAgentSink` commits completed files during streaming, so
/// cancelling or failing after records have been streamed MUST report
/// `destination_changed = Some(true)` so the UI refreshes the destination pane.
#[cfg(unix)]
#[tokio::test]
async fn u2_f8_win_agent_sink_marks_destination_changed_on_stream_cancel() {
    use crate::browser::transfer::{run_copy, Side};

    let src = std::env::temp_dir().join(format!(
        "taildrop-u2-f8-src-{}",
        crate::browser::transfer::new_stage_tag()
    ));
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("a.txt"), b"first").unwrap();
    std::fs::write(
        src.join("b.txt"),
        vec![b'b'; crate::browser::transfer::CHUNK + 16],
    )
    .unwrap();
    let dst = TestTransport {
        proof: b"Z".to_vec(),
        ..TestTransport::agent()
    };
    let cancel = tokio_util::sync::CancellationToken::new();
    let cancel_trigger = cancel.clone();
    struct CancelAfterFirstFile {
        inner: Box<dyn crate::browser::agent::ExecChannel>,
        cancel: tokio_util::sync::CancellationToken,
        writes: usize,
    }
    #[async_trait]
    impl crate::browser::agent::ExecChannel for CancelAfterFirstFile {
        async fn write_all(&mut self, data: &[u8]) -> Result<(), BrowserError> {
            self.inner.write_all(data).await?;
            self.writes += 1;
            // Write 1 = recv prefix, Write 2 = F header for a.txt, Write 3 = a.txt payload.
            // Cancel right after a.txt has been streamed so WinAgentSink has already
            // transmitted committed-capable records before b.txt starts.
            if self.writes >= 3 {
                self.cancel.cancel();
            }
            Ok(())
        }
        async fn close_stdin(&mut self) -> Result<(), BrowserError> {
            self.inner.close_stdin().await
        }
        async fn read(&mut self, buf: &mut [u8]) -> Result<usize, BrowserError> {
            self.inner.read(buf).await
        }
        async fn wait_exit(&mut self, timeout: std::time::Duration) -> Option<u32> {
            self.inner.wait_exit(timeout).await
        }
        fn stderr_tail(&self) -> String {
            self.inner.stderr_tail()
        }
    }
    struct CancelTransport {
        inner: TestTransport,
        cancel: tokio_util::sync::CancellationToken,
    }
    #[async_trait]
    impl SftpTransport for CancelTransport {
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
        async fn open_read(&self, p: &str) -> Result<Box<dyn RemoteReader>, BrowserError> {
            self.inner.open_read(p).await
        }
        async fn create_exclusive(
            &self,
            p: &str,
            m: u32,
        ) -> Result<Box<dyn RemoteWriter>, BrowserError> {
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
        fn win_agent(&self) -> Option<WinAgent> {
            self.inner.win_agent()
        }
        fn extensions(&self) -> &BTreeMap<String, String> {
            self.inner.extensions()
        }
        async fn open_exec(
            &self,
            cmd: &str,
        ) -> Result<Box<dyn crate::browser::agent::ExecChannel>, BrowserError> {
            let inner = self.inner.open_exec(cmd).await?;
            Ok(Box::new(CancelAfterFirstFile {
                inner,
                cancel: self.cancel.clone(),
                writes: 0,
            }))
        }
        async fn close(self: Box<Self>) -> Result<(), BrowserError> {
            Ok(())
        }
    }
    let dst = CancelTransport {
        inner: dst,
        cancel: cancel_trigger,
    };
    let emit: Arc<dyn Fn(u8, String, String) + Send + Sync> = Arc::new(|_, _, _| {});
    let req = crate::browser::CopyRequest {
        src_target: "local".into(),
        src_user: None,
        src_dir: src.to_str().unwrap().into(),
        dst_target: "windows".into(),
        dst_user: Some("alice".into()),
        dst_dir: "C:/data".into(),
        names: vec!["a.txt".into(), "b.txt".into()],
        replace: true,
        replace_names: None,
    };
    let err = run_copy(
        &req,
        &Side::Local,
        &Side::Remote {
            transport: &dst,
            windows: true,
        },
        cancel,
        emit,
    )
    .await
    .expect_err("cancel during second file must return Cancelled error");
    assert_eq!(
        err.destination_changed,
        Some(true),
        "Windows copy cancelled after first file streamed must mark destination_changed=true: {err:?}"
    );
    let _ = std::fs::remove_dir_all(&src);
}

/// Holistic U2 (#15): a transient Windows helper probe failure must NOT be
/// cached as `None` for CACHE_TTL (600s); the next `get_or_probe` retries.
#[tokio::test]
async fn holistic_u2_f15_failed_probe_evicted_immediately_and_retries() {
    let t = TestTransport {
        proof: b"wrong-answer".to_vec(),
        ..Default::default()
    };
    let cache = WinAgentCache::default();
    let first = cache.get_or_probe("win-host", "alice", &t).await;
    let opens_after_first = t.opens.load(Ordering::SeqCst);
    let second = cache.get_or_probe("win-host", "alice", &t).await;
    let opens_after_second = t.opens.load(Ordering::SeqCst);
    assert!(first.is_none());
    assert!(second.is_none());
    assert!(
        opens_after_second > opens_after_first,
        "completed failed probe must be evicted so refresh retries immediately ({opens_after_first} -> {opens_after_second})"
    );
}

/// Holistic U3 (#6, Option A): `WinAgentSink` checks cancellation before every
/// `D`/`F`/`Z` record, transmits `X` (never `Z`) + closes stdin on cancel, and
/// awaits helper settlement with accurate `destination_changed`.
#[tokio::test]
async fn holistic_u3_f6_win_agent_cancel_before_z_sends_x_and_settles() {
    // Source-bound check of Option A in vendored `agent.cs`.
    assert!(AGENT_CS.contains("if (t == 'X') throw new Stop(\"cancelled\", 3);"));
    assert!(AGENT_CS.contains("for (int i = stack.Count - 1; i >= 1; i--)"));

    let written = Arc::new(Mutex::new(Vec::<u8>::new()));
    let stdin_closed = Arc::new(AtomicBool::new(false));
    struct RecChannel {
        written: Arc<Mutex<Vec<u8>>>,
        stdin_closed: Arc<AtomicBool>,
    }
    #[async_trait]
    impl ExecChannel for RecChannel {
        async fn write_all(&mut self, data: &[u8]) -> Result<(), BrowserError> {
            self.written.lock().unwrap().extend_from_slice(data);
            Ok(())
        }
        async fn read(&mut self, _: &mut [u8]) -> Result<usize, BrowserError> {
            Ok(0)
        }
        async fn close_stdin(&mut self) -> Result<(), BrowserError> {
            self.stdin_closed.store(true, Ordering::SeqCst);
            Ok(())
        }
        async fn wait_exit(&mut self, _: Duration) -> Option<u32> {
            Some(3) // agent.cs Stop("cancelled", 3)
        }
        fn stderr_tail(&self) -> String {
            "cancelled\n".to_string()
        }
    }

    let cancel = tokio_util::sync::CancellationToken::new();
    let ch = Box::new(RecChannel {
        written: Arc::clone(&written),
        stdin_closed: Arc::clone(&stdin_closed),
    });
    let mut sink = WinAgentSink::start_with_cancel(
        ch,
        WinAgent::new(r"C:\TailFiles\agent.exe".into()),
        "C:/data",
        "0123456789abcdef",
        false,
        cancel.clone(),
    )
    .await
    .unwrap();
    sink.dir_begin("pending_dir", 0o755, 1_700_000_000)
        .await
        .unwrap();
    sink.file_begin(
        "pending_dir/inside.txt",
        &FileMeta {
            size: 5,
            mode: 0o644,
            mtime: 1_700_000_000,
        },
    )
    .await
    .unwrap();
    sink.file_chunk(b"hello").await.unwrap();
    sink.file_end(0o644, 1_700_000_000).await.unwrap();

    // Cancel before `Z` while `pending_dir` is still pending `Finish` placement.
    cancel.cancel();
    let err = sink
        .place_selective(&["pending_dir".into()], false, None, &cancel)
        .await
        .expect_err("cancel before Z must return Cancelled");
    assert!(crate::browser::transfer::is_cancelled(&err), "{err:?}");
    assert_eq!(err.destination_changed, Some(true));
    assert!(stdin_closed.load(Ordering::SeqCst));
    let wire = written.lock().unwrap();
    assert_eq!(
        wire.last().copied(),
        Some(b'X'),
        "WinAgentSink must send X (never Z) on cancel before Z"
    );
}

#[tokio::test]
async fn cancelled_windows_placement_preserves_reported_errors() {
    struct CancelOnErrorChannel {
        cancel: CancellationToken,
        pos: usize,
    }
    #[async_trait]
    impl ExecChannel for CancelOnErrorChannel {
        async fn write_all(&mut self, _: &[u8]) -> Result<(), BrowserError> {
            Ok(())
        }
        async fn read(&mut self, buf: &mut [u8]) -> Result<usize, BrowserError> {
            let reply = b"Efailed.txt\0Z";
            let n = buf.len().min(reply.len() - self.pos);
            buf[..n].copy_from_slice(&reply[self.pos..self.pos + n]);
            self.pos += n;
            if self.pos == b"Efailed.txt\0".len() {
                self.cancel.cancel();
            }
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
    let cancel = CancellationToken::new();
    let mut sink = WinAgentSink::start_with_cancel(
        Box::new(CancelOnErrorChannel {
            cancel: cancel.clone(),
            pos: 0,
        }),
        proven(),
        "C:/data",
        "0123456789abcdef",
        false,
        cancel.clone(),
    )
    .await
    .unwrap();
    let err = sink
        .place_selective(&["failed.txt".into()], false, None, &cancel)
        .await
        .expect_err("cancelled placement must preserve the earlier helper error");
    assert!(crate::browser::transfer::is_cancelled(&err), "{err:?}");
    assert!(err.message.contains("failed.txt"), "{err:?}");
    assert!(err.message.contains("placement failed"), "{err:?}");
    sink.remove().await.unwrap();
}

/// Audit Bug #4 (P0): mid-write cancellation during `file_begin` (including a
/// 1-byte file) or `dir_begin` MUST NOT inject `'X'` into the channel (which
/// `agent.cs` would consume as the 1-byte file payload and commit), must close
/// stdin for EOF cleanup, and must classify `rc=2` + `"short input"` cleanly as
/// `Cancelled`.
#[tokio::test]
async fn audit_bug4_mid_write_cancel_never_injects_x_into_inflight_record() {
    struct CancelMidWriteChannel {
        written: Arc<Mutex<Vec<u8>>>,
        closed: Arc<AtomicBool>,
        cancel: CancellationToken,
        trigger_on_write: usize,
        writes: usize,
    }
    #[async_trait]
    impl ExecChannel for CancelMidWriteChannel {
        async fn write_all(&mut self, data: &[u8]) -> Result<(), BrowserError> {
            self.writes += 1;
            self.written.lock().unwrap().extend_from_slice(data);
            if self.writes == self.trigger_on_write {
                // Simulate bytes already hitting the channel while write_all is
                // still pending flush/window, then cancellation fires.
                self.cancel.cancel();
                std::future::pending::<()>().await;
            }
            Ok(())
        }
        async fn read(&mut self, _: &mut [u8]) -> Result<usize, BrowserError> {
            Ok(0)
        }
        async fn close_stdin(&mut self) -> Result<(), BrowserError> {
            self.closed.store(true, Ordering::SeqCst);
            Ok(())
        }
        async fn wait_exit(&mut self, _: Duration) -> Option<u32> {
            Some(2)
        }
        fn stderr_tail(&self) -> String {
            "short input\n".to_string()
        }
    }

    // 1. Mid-write cancel during `file_begin` for a 1-byte file: must NOT append `'X'`.
    {
        let written = Arc::new(Mutex::new(Vec::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let cancel = CancellationToken::new();
        let ch = Box::new(CancelMidWriteChannel {
            written: Arc::clone(&written),
            closed: Arc::clone(&closed),
            cancel: cancel.clone(),
            trigger_on_write: 2, // 1 = recv prefix, 2 = F header
            writes: 0,
        });
        let mut sink = WinAgentSink::start_with_cancel(
            ch,
            proven(),
            "C:/data",
            "0123456789abcdef",
            false,
            cancel.clone(),
        )
        .await
        .unwrap();
        let err = sink
            .file_begin(
                "flag.txt",
                &FileMeta {
                    size: 1,
                    mode: 0o644,
                    mtime: 1_700_000_000,
                },
            )
            .await
            .expect_err("mid-write cancel must fail with Cancelled");
        assert_eq!(err.message, "Cancelled", "{err:?}");
        assert!(closed.load(Ordering::SeqCst));
        let wire = written.lock().unwrap();
        assert!(
            !wire.ends_with(b"X"),
            "mid-write cancel in file_begin MUST NOT inject 'X' as 1-byte payload (wire tail={:?})",
            &wire[wire.len().saturating_sub(8)..]
        );
        assert!(
            wire.ends_with(b"1\0"),
            "wire must end at the F record without appended X"
        );
    }

    // 2. Mid-write cancel during `dir_begin`: must NOT append `'X'`, and rc=2
    //    "short input" must classify as clean `"Cancelled"`.
    {
        let written = Arc::new(Mutex::new(Vec::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let cancel = CancellationToken::new();
        let ch = Box::new(CancelMidWriteChannel {
            written: Arc::clone(&written),
            closed: Arc::clone(&closed),
            cancel: cancel.clone(),
            trigger_on_write: 2, // 1 = recv prefix, 2 = D header
            writes: 0,
        });
        let mut sink = WinAgentSink::start_with_cancel(
            ch,
            proven(),
            "C:/data",
            "0123456789abcdef",
            false,
            cancel.clone(),
        )
        .await
        .unwrap();
        let err = sink
            .dir_begin("sub", 0o755, 1_700_000_000)
            .await
            .expect_err("mid-write dir cancel must fail with Cancelled");
        assert_eq!(err.message, "Cancelled", "{err:?}");
        assert!(closed.load(Ordering::SeqCst));
        let wire = written.lock().unwrap();
        assert!(
            !wire.ends_with(b"X"),
            "mid-write cancel in dir_begin MUST NOT inject 'X'"
        );
    }
}

/// Audit Bug #34: `WinAgentSink::write` collects bounded `wait_exit` + stderr
/// on `write_all` failure so early bails surface typed `Denied` / `Unsupported`
/// and real stderr instead of generic `ErrorKind::Other("agent stream write: ...")`.
#[tokio::test]
async fn audit_bug34_win_agent_sink_write_preserves_exit_code_and_stderr() {
    struct EarlyBailChannel {
        fail_on_write: usize,
        writes: usize,
        rc: Option<u32>,
        stderr: &'static str,
    }
    #[async_trait]
    impl ExecChannel for EarlyBailChannel {
        async fn write_all(&mut self, _: &[u8]) -> Result<(), BrowserError> {
            self.writes += 1;
            if self.writes == self.fail_on_write {
                return Err(BrowserError::other("agent stream write: channel closed"));
            }
            Ok(())
        }
        async fn read(&mut self, _: &mut [u8]) -> Result<usize, BrowserError> {
            Ok(0)
        }
        async fn close_stdin(&mut self) -> Result<(), BrowserError> {
            Ok(())
        }
        async fn wait_exit(&mut self, _: Duration) -> Option<u32> {
            self.rc
        }
        fn stderr_tail(&self) -> String {
            self.stderr.to_string()
        }
    }

    // Streaming write EPIPE with rc=3 Access is denied -> ErrorKind::Denied + stderr
    let mut sink = WinAgentSink::start(
        Box::new(EarlyBailChannel {
            fail_on_write: 2,
            writes: 0,
            rc: Some(3),
            stderr: "Can't open C:\\data: Access is denied.\n",
        }),
        proven(),
        "C:/data",
        "0123456789abcdef",
        false,
    )
    .await
    .unwrap();
    let err = sink
        .dir_begin("sub", 0o755, 1_700_000_000)
        .await
        .expect_err("early bail must fail");
    assert_eq!(err.kind, ErrorKind::Denied, "{err:?}");
    assert!(err.message.contains("Access is denied"), "{err:?}");
    assert_eq!(err.agent_rc, Some(3), "{err:?}");
    sink.remove().await.unwrap();

    // Startup write failure with helper missing -> ErrorKind::Unsupported + revokes agent
    let a = proven();
    let err_missing = WinAgentSink::start(
        Box::new(EarlyBailChannel {
            fail_on_write: 1,
            writes: 0,
            rc: Some(9009),
            stderr: "'agent.exe' is not recognized as an internal or external command\n",
        }),
        a.clone(),
        "C:/data",
        "0123456789abcdef",
        false,
    )
    .await
    .err()
    .expect("missing helper must fail");
    assert_eq!(err_missing.kind, ErrorKind::Unsupported, "{err_missing:?}");
    assert!(!a.proven(), "missing helper must revoke WinAgent proof");
}

/// Audit Bug #39 (WinAgentSink): when startup write fails and `sink.remove()`
/// fails/times out, `start_with_cancel` MUST preserve `destination_changed(true)`
/// and append cleanup failure detail.
#[tokio::test]
async fn audit_bug39_win_agent_start_propagates_cleanup_failure() {
    struct StartupFailCleanupTimeoutChannel;
    #[async_trait]
    impl ExecChannel for StartupFailCleanupTimeoutChannel {
        async fn write_all(&mut self, _: &[u8]) -> Result<(), BrowserError> {
            Err(BrowserError::other("agent stream write: channel closed"))
        }
        async fn read(&mut self, _: &mut [u8]) -> Result<usize, BrowserError> {
            Ok(0)
        }
        async fn close_stdin(&mut self) -> Result<(), BrowserError> {
            Err(BrowserError::other("agent stdin close: broken pipe"))
        }
        async fn wait_exit(&mut self, _: Duration) -> Option<u32> {
            None
        }
        fn stderr_tail(&self) -> String {
            String::new()
        }
    }

    let err = WinAgentSink::start(
        Box::new(StartupFailCleanupTimeoutChannel),
        proven(),
        "C:/data",
        "0123456789abcdef",
        false,
    )
    .await
    .err()
    .expect("startup write failure must fail");
    assert_eq!(
        err.destination_changed,
        Some(true),
        "cleanup failure in start_with_cancel must set destination_changed=true: {err:?}"
    );
    assert!(
        err.message.contains("cleanup"),
        "cleanup failure detail must be surfaced: {err:?}"
    );
}

/// Audit Bug #62: pre-1970 (`mtime < 0`) and far-future (`mtime > 910_692_730_085`)
/// timestamps clamp to `[0, 910_692_730_085]` instead of hard-failing Windows copies.
#[tokio::test]
async fn audit_bug62_win_agent_sink_clamps_pre_1970_and_far_future_mtimes() {
    let (ch, w) = MockChannel::boxed(b"Z", Some(0));
    let mut sink = WinAgentSink::start(ch, proven(), "C:/data", "0123456789abcdef", false)
        .await
        .unwrap();
    sink.dir_begin("old_dir", 0o755, -86_400).await.unwrap();
    sink.file_begin(
        "old_dir/ancient.txt",
        &FileMeta {
            size: 1,
            mode: 0o644,
            mtime: -1,
        },
    )
    .await
    .unwrap();
    sink.file_chunk(b"a").await.unwrap();
    sink.file_end(0o644, -1).await.unwrap();
    sink.file_begin(
        "old_dir/future.txt",
        &FileMeta {
            size: 1,
            mode: 0o644,
            mtime: i64::MAX,
        },
    )
    .await
    .unwrap();
    sink.file_chunk(b"b").await.unwrap();
    sink.file_end(0o644, i64::MAX).await.unwrap();
    sink.dir_end().await.unwrap();
    sink.place(&[], false).await.unwrap();
    sink.remove().await.unwrap();

    let wire = w.lock().unwrap().input.clone();
    let expected_d = agent::d_record("old_dir", 0o755, 0).unwrap();
    let expected_f1 = agent::f_record("old_dir/ancient.txt", 0o644, 0, 1).unwrap();
    let expected_f2 = agent::f_record("old_dir/future.txt", 0o644, MAX_WINDOWS_MTIME, 1).unwrap();
    assert!(wire.windows(expected_d.len()).any(|s| s == expected_d));
    assert!(wire.windows(expected_f1.len()).any(|s| s == expected_f1));
    assert!(wire.windows(expected_f2.len()).any(|s| s == expected_f2));
}

#[tokio::test]
async fn v2_win_agent_sink_resumable_r_h_inline_acks_and_explicit_cancel_wire() {
    let prefix_sha = "a".repeat(64);
    let full_sha = "b".repeat(64);

    // 1. Resumable v2 mode with inline ACKs (`O`), offset resume (`R`), and SHA-256 (`H`).
    let reply = b"Oresumed.bin\0P4096\0Oresumed.bin\0Z".to_vec();
    struct InlineAckChannel {
        wire: Arc<Mutex<Wire>>,
        out: Vec<u8>,
        pos: usize,
        rc: Option<u32>,
    }
    #[async_trait]
    impl ExecChannel for InlineAckChannel {
        async fn write_all(&mut self, d: &[u8]) -> Result<(), BrowserError> {
            self.wire.lock().unwrap().input.extend_from_slice(d);
            Ok(())
        }
        async fn read(&mut self, b: &mut [u8]) -> Result<usize, BrowserError> {
            let n = b.len().min(self.out.len() - self.pos);
            b[..n].copy_from_slice(&self.out[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
        async fn close_stdin(&mut self) -> Result<(), BrowserError> {
            self.wire.lock().unwrap().closed = true;
            Ok(())
        }
        async fn wait_exit(&mut self, _: Duration) -> Option<u32> {
            self.rc
        }
        fn stderr_tail(&self) -> String {
            String::new()
        }
    }

    let wire = Arc::new(Mutex::new(Wire::default()));
    let ch = Box::new(InlineAckChannel {
        wire: wire.clone(),
        out: reply,
        pos: 0,
        rc: Some(0),
    });
    let opts = AgentRecvOptions {
        v2: true,
        resumable_txid: Some("tx-win-v2-0001".to_string()),
        stream_acks: true,
    };
    let mut sink = WinAgentSink::start_v2_with_timeouts(
        ch,
        proven(),
        "C:/data",
        "0123456789abcdef",
        true,
        opts,
        CancellationToken::new(),
        Duration::from_secs(5),
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    sink.file_resume_begin(
        "resumed.bin",
        &FileMeta {
            size: 10,
            mode: 0o644,
            mtime: 123,
        },
        6,
        &prefix_sha,
    )
    .await
    .unwrap();
    // In resumable mode, destination is NOT yet mutated before `Z`.
    assert!(!sink.may_have_changed_destination());
    sink.file_chunk(b"tail").await.unwrap();
    sink.file_end(0o644, 123).await.unwrap();
    sink.file_verify_sha256(&full_sha).await.unwrap();
    assert_eq!(sink.acked_files(), &["resumed.bin"]);
    let (conflicts, errors) = sink.place(&["resumed.bin".into()], true).await.unwrap();
    assert!(conflicts.is_empty());
    assert!(errors.is_empty());
    assert_eq!(sink.last_progress_bytes(), 4096);
    sink.remove().await.unwrap();

    let sent = wire.lock().unwrap().input.clone();
    let expected_prefix = fields(
        "recv",
        &[
            "C:/data",
            ".tailfiles-incoming-0123456789abcdef",
            "replace:v2,ack,resumable=tx-win-v2-0001",
        ],
    )
    .unwrap();
    assert!(sent.starts_with(&expected_prefix));
    let expected_r = agent::r_record("resumed.bin", 0o644, 123, 6, 4, &prefix_sha).unwrap();
    let expected_h = agent::h_record(&full_sha).unwrap();
    assert!(sent.windows(expected_r.len()).any(|w| w == expected_r));
    assert!(sent.windows(expected_h.len()).any(|w| w == expected_h));

    // 2. Inline NACK on `H` checksum mismatch surfaces typed rc 11.
    let wire_bad = Arc::new(Mutex::new(Wire::default()));
    let ch_bad = Box::new(InlineAckChannel {
        wire: wire_bad,
        out: b"Nbad.bin\0sha256 mismatch\0".to_vec(),
        pos: 0,
        rc: Some(agent::AGENT_RC_CHECKSUM_MISMATCH),
    });
    let mut bad_sink = WinAgentSink::start_v2_with_timeouts(
        ch_bad,
        proven(),
        "C:/data",
        "0123456789abcdef",
        false,
        AgentRecvOptions {
            v2: true,
            resumable_txid: Some("tx-win-v2-0002".into()),
            stream_acks: true,
        },
        CancellationToken::new(),
        Duration::from_secs(5),
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    bad_sink
        .file_begin(
            "bad.bin",
            &FileMeta {
                size: 3,
                mode: 0o644,
                mtime: 1,
            },
        )
        .await
        .unwrap();
    bad_sink.file_chunk(b"xyz").await.unwrap();
    bad_sink.file_end(0o644, 1).await.unwrap();
    let err = bad_sink
        .file_verify_sha256(&full_sha)
        .await
        .expect_err("NACK must reject corrupt checksum");
    assert!(agent::is_checksum_mismatch(&err), "{err:?}");
    assert_eq!(
        bad_sink.nacked_files(),
        &[("bad.bin".to_string(), "sha256 mismatch".to_string())]
    );

    // 3. `disconnect_preserve_stage` closes stdin WITHOUT `X`; `cancel_explicit` sends `X`.
    let (ch_disc, w_disc) = MockChannel::boxed(b"", Some(2));
    let mut s_disc = WinAgentSink::start_v2_with_timeouts(
        ch_disc,
        proven(),
        "C:/data",
        "0123456789abcdef",
        false,
        AgentRecvOptions {
            v2: true,
            resumable_txid: Some("tx-win-v2-0003".into()),
            stream_acks: false,
        },
        CancellationToken::new(),
        Duration::from_secs(5),
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    s_disc.disconnect_preserve_stage().await.unwrap();
    assert!(w_disc.lock().unwrap().closed);
    assert!(!w_disc.lock().unwrap().input.ends_with(b"X"));

    let (ch_can, w_can) = MockChannel::boxed(b"", Some(3));
    let mut s_can = WinAgentSink::start_v2_with_timeouts(
        ch_can,
        proven(),
        "C:/data",
        "0123456789abcdef",
        false,
        AgentRecvOptions {
            v2: true,
            resumable_txid: Some("tx-win-v2-0004".into()),
            stream_acks: false,
        },
        CancellationToken::new(),
        Duration::from_secs(5),
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    s_can.cancel_explicit().await.unwrap();
    assert!(w_can.lock().unwrap().closed);
    assert!(w_can.lock().unwrap().input.ends_with(b"X"));
}

#[tokio::test]
async fn v2_win_agent_placement_heartbeats_reset_io_wait_timeout() {
    struct DelayedReplyChannel {
        steps: std::collections::VecDeque<(Duration, Vec<u8>)>,
        cur: Vec<u8>,
        pos: usize,
    }
    #[async_trait]
    impl ExecChannel for DelayedReplyChannel {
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

    let ch = Box::new(DelayedReplyChannel {
        steps: vec![
            (Duration::from_millis(40), b"P512\0".to_vec()),
            (Duration::from_millis(40), b"Oa.txt\0".to_vec()),
            (Duration::from_millis(40), b"P1024\0".to_vec()),
            (Duration::from_millis(40), b"Z".to_vec()),
        ]
        .into(),
        cur: Vec::new(),
        pos: 0,
    });
    let mut sink = WinAgentSink::start_v2_with_timeouts(
        ch,
        proven(),
        "C:/data",
        "0123456789abcdef",
        false,
        AgentRecvOptions {
            v2: true,
            resumable_txid: None,
            stream_acks: false,
        },
        CancellationToken::new(),
        Duration::from_millis(90),
        Duration::from_millis(600),
    )
    .await
    .unwrap();
    let (c, e) = sink.place(&["a.txt".into()], false).await.unwrap();
    assert!(c.is_empty());
    assert!(e.is_empty());
    assert_eq!(sink.last_progress_bytes(), 1024);
    assert_eq!(sink.acked_files(), &["a.txt"]);
}

#[tokio::test]
async fn v2_win_agent_free_space_and_crisp_probe_bounds() {
    assert!(CONNECT_WAIT <= Duration::from_secs(5));
    assert!(PROBE_WAIT <= Duration::from_secs(5));

    let t = TestTransport {
        proof: b"53687091200\x00107374182400\0".to_vec(),
        ..TestTransport::agent()
    };
    let info = win_agent_space_info(&t, "C:/Users/alice").await.unwrap();
    assert_eq!(info.available_bytes, 53_687_091_200);
    assert_eq!(info.total_bytes, 107_374_182_400);
    assert_eq!(
        win_agent_free_space(&t, "C:/Users/alice").await.unwrap(),
        53_687_091_200
    );
    let sent = t.wires.lock().unwrap()[0].lock().unwrap().input.clone();
    assert_eq!(sent, fields("space", &["C:/Users/alice"]).unwrap());

    // Relative / invalid Windows paths refused before exec.
    assert!(win_agent_free_space(&t, "/tmp/not-win").await.is_err());

    // Quick attach probe validates exe path and known-answer reply `1`.
    let t_probe = TestTransport {
        proof: b"1".to_vec(),
        ..TestTransport::default()
    };
    let exe = format!(r"C:\Users\alice\AppData\Local\TailFiles\agent-{SOURCE_HASH}.exe");
    let attached = quick_attach_probe(&t_probe, &exe).await.unwrap();
    assert!(attached.proven());
    assert!(quick_attach_probe(&t_probe, r"C:\Bad\agent-wrong.exe")
        .await
        .is_err());
}

#[test]
fn v2_csharp_source_is_strict_csharp5_and_contains_v2_handlers() {
    assert!(!AGENT_CS.contains('\r'));
    assert!(!AGENT_CS.contains("?."));
    assert!(!AGENT_CS.contains("nameof("));
    assert!(!AGENT_CS.contains("=>"));
    assert!(!AGENT_CS.contains("out var "));
    for marker in [
        "CmdRecvResumable(",
        "CmdSpace(",
        "CheckResumableTxid(",
        "IsOwnedByCurrentUser(",
        "SHA256.Create()",
        "GetDiskFreeSpaceExW(",
        "new DriveInfo(",
        "FlushFileBuffers(",
        "SetFilePointerEx(",
        "SetEndOfFile(",
        "bool skippedFile = false;",
        "resumable mode must be enabled in recv header",
    ] {
        assert!(AGENT_CS.contains(marker), "missing C# v2 marker: {marker}");
    }
}

#[cfg(windows)]
mod windows;
