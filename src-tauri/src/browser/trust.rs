//! Host-key trust store — invariant §4.15: accept-new on first contact,
//! refuse on change. Port of the M0 spike's proven pinning flow.
//!
//! Per-flavor pin files (M0: capability hints cannot classify the serving
//! endpoint — this Mac advertises cap/ssh but serves OpenSSH; and the
//! Tailscale custom known_hosts convention must not be blindly merged with
//! OpenSSH trust):
//!
//!   <app config dir>/browser-trust/pins.tailscale-ssh.json
//!   <app config dir>/browser-trust/pins.openssh.json
//!   <app config dir>/browser-trust/pins.openssh-windows.json
//!
//! Directory 0700, files 0600, atomic tmp+rename writes. Keys are stored as
//! their OpenSSH public-key text ("ssh-ed25519 AAAA…"), which includes the
//! algorithm — a changed algorithm for the same host is a changed pin.
//! Certificate host keys are refused (spike behavior).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::browser::{BrowserError, ErrorKind, ServerFlavor};

/// Serializes check-and-record across concurrent connects (the spike's
/// TRUST_LOCK), so two panes hitting one host can't both "accept-new".
static TRUST_LOCK: Mutex<()> = Mutex::new(());

/// The accept-new / pinned-match / refuse decision, pure so it is testable
/// without a filesystem. `Ok(true)` = new pin (record it), `Ok(false)` =
/// pinned key matched, `Err` = changed key, refuse the connection.
pub fn pin_decision(previous: Option<&str>, offered: &str) -> Result<bool, BrowserError> {
    match previous {
        None => Ok(true),
        Some(k) if k == offered => Ok(false),
        Some(_) => Err(BrowserError::new(
            ErrorKind::Hostkey,
            "hostkey: changed key refused — the server's host key no longer matches the pinned key. \
             If this change is legitimate (reinstall, Tailscale-managed rotation), remove the pin \
             from the browser-trust store and reconnect.",
        )),
    }
}

pub struct TrustStore {
    dir: PathBuf,
}

impl TrustStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn pin_file(&self, flavor: ServerFlavor) -> PathBuf {
        self.dir.join(format!("pins.{}.json", flavor.as_str()))
    }

    fn store_lock_path(&self) -> PathBuf {
        self.dir.join("pins.store.lock")
    }

    /// Acquire a single store-wide interprocess lock across all three flavor
    /// pin files (Holistic Finding #1) so cross-flavor binding checks,
    /// accept-new writes, and user-authorized forgets linearize atomically.
    fn acquire_store_lock(&self) -> Result<std::fs::File, BrowserError> {
        ensure_trust_dir(&self.dir)?;
        let f = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(self.store_lock_path())
            .map_err(|e| BrowserError::new(ErrorKind::Hostkey, format!("trust lock open: {e}")))?;
        f.lock()
            .map_err(|e| BrowserError::new(ErrorKind::Hostkey, format!("trust lock: {e}")))?;
        Ok(f)
    }

    const ALL_FLAVORS: [ServerFlavor; 3] = [
        ServerFlavor::TailscaleSsh,
        ServerFlavor::Openssh,
        ServerFlavor::OpensshWindows,
    ];

    /// Inspect which flavor (if any) currently binds `host` across all three
    /// pin stores (Holistic Finding #1). Fails closed with `Hostkey` if
    /// multiple flavor stores contain pins for the same host.
    pub fn bound_flavor(&self, host: &str) -> Result<Option<(ServerFlavor, String)>, BrowserError> {
        let _guard = TRUST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        if !self.dir.exists() {
            return Ok(None);
        }
        let file_lock = self.acquire_store_lock()?;
        let res = self.bound_flavor_locked(host);
        let _ = file_lock.unlock();
        res
    }

    fn bound_flavor_locked(
        &self,
        host: &str,
    ) -> Result<Option<(ServerFlavor, String)>, BrowserError> {
        let mut found: Vec<(ServerFlavor, String)> = Vec::new();
        for f in Self::ALL_FLAVORS {
            let pins = load_pins(&self.pin_file(f))?;
            if let Some(key) = pins.get(host) {
                found.push((f, key.clone()));
            }
        }
        match found.len() {
            0 => Ok(None),
            1 => Ok(found.into_iter().next()),
            _ => {
                let names: Vec<&str> = found.iter().map(|(f, _)| f.as_str()).collect();
                Err(BrowserError::new(
                    ErrorKind::Hostkey,
                    format!(
                        "hostkey: conflicting host-key pins for {host} across multiple flavors ({}). \
                         Remove the obsolete pin(s) in Known Hosts before reconnecting.",
                        names.join(", ")
                    ),
                ))
            }
        }
    }

    /// Check the offered key against the cross-flavor pin binding for `host`;
    /// record it on first contact. Returns true when a NEW pin was recorded
    /// (accept-new), false on a pinned match. Refuses both changed keys AND
    /// banner-driven flavor switches (`Hostkey`) before authentication so an
    /// unauthenticated banner can never bypass an existing pin (Holistic #1).
    pub fn check_and_record(
        &self,
        flavor: ServerFlavor,
        host: &str,
        offered_openssh: &str,
    ) -> Result<bool, BrowserError> {
        let _guard = TRUST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let file_lock = self.acquire_store_lock()?;
        let res = (|| {
            if let Some((pinned_flavor, _pinned_key)) = self.bound_flavor_locked(host)? {
                if pinned_flavor != flavor {
                    return Err(BrowserError::new(
                        ErrorKind::Hostkey,
                        format!(
                            "hostkey: changed server flavor refused — {host} is pinned as {} \
                             but presented {}. If this change is legitimate, remove the existing \
                             pin in Known Hosts and reconnect.",
                            pinned_flavor.as_str(),
                            flavor.as_str()
                        ),
                    ));
                }
            }
            let file = self.pin_file(flavor);
            let mut pins = load_pins(&file)?;
            let is_new = pin_decision(pins.get(host).map(String::as_str), offered_openssh)?;
            if is_new {
                pins.insert(host.to_string(), offered_openssh.to_string());
                save_pins(&self.dir, &file, &pins)?;
            }
            Ok(is_new)
        })();
        let _ = file_lock.unlock();
        res
    }

    /// Remove a single pin (user-authorized rotation/flavor migration recovery;
    /// M2a: wired to the Known-hosts dialog via `browser_forget_host_key`).
    pub fn forget(&self, flavor: ServerFlavor, host: &str) -> Result<(), BrowserError> {
        let _guard = TRUST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let file_lock = self.acquire_store_lock()?;
        let res = (|| {
            let file = self.pin_file(flavor);
            let mut pins = load_pins(&file)?;
            pins.remove(host);
            save_pins(&self.dir, &file, &pins)
        })();
        let _ = file_lock.unlock();
        res
    }

    /// Every pin across the three per-flavor stores (M2a pin-management UI,
    /// M1 gap 4): (flavor, host, stored OpenSSH key line), flavor order
    /// fixed, hosts sorted within a flavor (BTreeMap iteration). A corrupt
    /// store fails closed with the same Hostkey error the connect path
    /// produces — the management surface never guesses around damage.
    pub fn all_pins(&self) -> Result<Vec<(ServerFlavor, String, String)>, BrowserError> {
        let _guard = TRUST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        if !self.dir.exists() {
            return Ok(Vec::new());
        }
        let file_lock = self.acquire_store_lock()?;
        let res = (|| {
            let mut out = Vec::new();
            for flavor in Self::ALL_FLAVORS {
                for (host, key) in load_pins(&self.pin_file(flavor))? {
                    out.push((flavor, host, key));
                }
            }
            Ok(out)
        })();
        let _ = file_lock.unlock();
        res
    }
}

/// SHA256 fingerprint of a stored OpenSSH public-key line, in the familiar
/// `ssh-keygen -l` shape ("SHA256:<base64>"). `None` when the stored pin
/// can't be parsed — the management UI shows a fallback, while the pin
/// itself still enforces byte-exact at connect time (never weakened here).
pub fn fingerprint(openssh_line: &str) -> Option<String> {
    use russh::keys::{HashAlg, PublicKey};
    let key = PublicKey::from_openssh(openssh_line.trim()).ok()?;
    Some(key.fingerprint(HashAlg::Sha256).to_string())
}

fn load_pins(file: &Path) -> Result<BTreeMap<String, String>, BrowserError> {
    match std::fs::read(file) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| {
            BrowserError::new(
                ErrorKind::Hostkey,
                format!(
                    "hostkey: trust store {} is corrupt ({e}); refusing to guess",
                    file.display()
                ),
            )
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(BrowserError::new(
            ErrorKind::Hostkey,
            format!("hostkey: cannot read trust store: {e}"),
        )),
    }
}

fn ensure_trust_dir(dir: &Path) -> Result<(), BrowserError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|e| BrowserError::new(ErrorKind::Other, format!("trust dir: {e}")))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)
            .map_err(|e| BrowserError::new(ErrorKind::Other, format!("trust dir: {e}")))?;
    }
    Ok(())
}

fn save_pins(dir: &Path, file: &Path, pins: &BTreeMap<String, String>) -> Result<(), BrowserError> {
    ensure_trust_dir(dir)?;
    // Crash-leftover recovery (W2): sweep stale tmp files for THIS flavor
    // before writing. The mtime guard (older than 1 h) means a concurrent
    // live writer's tmp is never touched; callers hold TRUST_LOCK so
    // in-process writers are serialized. Best effort — a sweep failure must
    // not block a legitimate pin write.
    if let Ok(rd) = std::fs::read_dir(dir) {
        let stem = file.file_stem().and_then(|t| t.to_str()).unwrap_or("pins");
        let prefix = format!("{stem}.tmp-");
        let cutoff = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        for e in rd.flatten() {
            let name = e.file_name();
            if name.to_string_lossy().starts_with(&prefix)
                && e.metadata()
                    .and_then(|m| m.modified())
                    .map(|m| m < cutoff)
                    .unwrap_or(false)
            {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    // Atomic write: exclusive-create tmp (0600), write, sync, rename. The
    // tmp name carries pid + random suffix: a crash leftover with the same
    // recycled pid can never collide with create_new (W2).
    let tmp = {
        use rand::Rng as _;
        let nonce: u32 = rand::rng().random();
        file.with_extension(format!("tmp-{}-{:08x}", std::process::id(), nonce))
    };
    {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        use std::io::Write;
        let mut f = opts
            .open(&tmp)
            .map_err(|e| BrowserError::new(ErrorKind::Other, format!("trust write: {e}")))?;
        let payload = serde_json::to_vec_pretty(pins)
            .map_err(|e| BrowserError::new(ErrorKind::Other, format!("trust encode: {e}")))?;
        f.write_all(&payload)
            .and_then(|_| f.sync_all())
            .map_err(|e| {
                let _ = std::fs::remove_file(&tmp);
                BrowserError::new(ErrorKind::Other, format!("trust write: {e}"))
            })?;
    }
    std::fs::rename(&tmp, file).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        BrowserError::new(ErrorKind::Other, format!("trust commit: {e}"))
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_first_key() {
        assert!(pin_decision(None, "ssh-ed25519 A").unwrap());
    }

    #[test]
    fn accepts_pinned_key() {
        assert!(!pin_decision(Some("ssh-ed25519 A"), "ssh-ed25519 A").unwrap());
    }

    #[test]
    fn refuses_changed_key() {
        let e = pin_decision(Some("ssh-ed25519 A"), "ssh-ed25519 B").unwrap_err();
        assert_eq!(e.kind, ErrorKind::Hostkey);
    }

    #[test]
    fn refuses_changed_algorithm_same_blob_shape() {
        // The stored string includes the algorithm, so a swap is a change.
        assert!(pin_decision(Some("ssh-ed25519 AAAA"), "ssh-rsa AAAA").is_err());
    }

    #[test]
    fn store_roundtrip_isolated_dirs() {
        for flavor in [
            ServerFlavor::TailscaleSsh,
            ServerFlavor::Openssh,
            ServerFlavor::OpensshWindows,
        ] {
            let dir = tempfile_like(format!("trust-{}", flavor.as_str()));
            let store = TrustStore::new(&dir);
            // First contact: accept-new.
            assert!(store
                .check_and_record(flavor, "host-a", "ssh-ed25519 AAA")
                .unwrap());
            // Same key: pinned match.
            assert!(!store
                .check_and_record(flavor, "host-a", "ssh-ed25519 AAA")
                .unwrap());
            // Changed key: refuse.
            assert!(store
                .check_and_record(flavor, "host-a", "ssh-ed25519 BBB")
                .is_err());
            // A different host pins independently.
            assert!(store
                .check_and_record(flavor, "host-b", "ssh-ed25519 CCC")
                .unwrap());
            // Holistic #1 (P0): an unauthenticated banner offering another
            // flavor for an already-pinned host MUST be refused (no accept-new
            // escape into another flavor's empty store).
            let other = match flavor {
                ServerFlavor::TailscaleSsh => ServerFlavor::Openssh,
                _ => ServerFlavor::TailscaleSsh,
            };
            let cross_err = store
                .check_and_record(other, "host-a", "ssh-ed25519 DDD")
                .expect_err("switching server flavor for a pinned host must be refused");
            assert_eq!(cross_err.kind, ErrorKind::Hostkey);
            assert!(cross_err.message.contains("changed server flavor refused"));

            // forget() authorizes both legitimate key rotation AND flavor migration.
            store.forget(flavor, "host-a").unwrap();
            assert!(store
                .check_and_record(other, "host-a", "ssh-ed25519 DDD")
                .unwrap());
            store.forget(other, "host-a").unwrap();
            assert!(store
                .check_and_record(flavor, "host-a", "ssh-ed25519 BBB")
                .unwrap());
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[cfg(unix)]
    #[test]
    fn pin_file_is_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile_like("trust-perms".to_string());
        let store = TrustStore::new(&dir);
        store
            .check_and_record(ServerFlavor::Openssh, "h", "ssh-ed25519 A")
            .unwrap();
        let meta = std::fs::metadata(store.pin_file(ServerFlavor::Openssh)).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        let dmeta = std::fs::metadata(&dir).unwrap();
        assert_eq!(dmeta.permissions().mode() & 0o777, 0o700);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_store_fails_closed() {
        let dir = tempfile_like("trust-corrupt".to_string());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("pins.openssh.json"), b"{not json").unwrap();
        let store = TrustStore::new(&dir);
        let e = store
            .check_and_record(ServerFlavor::Openssh, "h", "ssh-ed25519 A")
            .unwrap_err();
        assert_eq!(e.kind, ErrorKind::Hostkey);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// M2a (pin-management UI): the fingerprint helper returns the exact
    /// `ssh-keygen -l` shape. EXTERNALLY-VERIFIED vector: ssh-keygen on the
    /// public half of the fixture's HOST_KEY_PEM prints precisely this
    /// SHA256 value (independent implementation, not a self-consistency
    /// check).
    #[test]
    fn fingerprint_matches_ssh_keygen_vector() {
        let key = russh::keys::decode_secret_key(crate::browser::fake::HOST_KEY_PEM, None)
            .expect("fixture key decodes");
        let line = key
            .public_key()
            .to_openssh()
            .expect("pubkey openssh encoding");
        assert_eq!(
            fingerprint(line.trim()).as_deref(),
            Some("SHA256:WnFigd6vxW1unbyFJHKepROv0zUUHGzEQZiaKA2ez/4"),
            "must equal ssh-keygen -l output for the same key"
        );
        // Unparseable pins degrade to None (UI fallback), never a panic and
        // never a guessed fingerprint.
        assert_eq!(fingerprint("not a key"), None);
        assert_eq!(fingerprint(""), None);
        assert_eq!(fingerprint("ssh-ed25519 !!!not-base64!!!"), None);
    }

    /// M2a (pin-management UI): all_pins enumerates every flavor store in a
    /// stable order and forget() removes exactly one row.
    #[test]
    fn all_pins_lists_every_flavor_store_sorted() {
        let dir = tempfile_like("trust-allpins".to_string());
        let store = TrustStore::new(&dir);
        store
            .check_and_record(ServerFlavor::Openssh, "zeta", "ssh-ed25519 Z")
            .unwrap();
        store
            .check_and_record(ServerFlavor::TailscaleSsh, "alpha", "ssh-ed25519 A")
            .unwrap();
        store
            .check_and_record(ServerFlavor::Openssh, "beta", "ssh-ed25519 B")
            .unwrap();
        store
            .check_and_record(ServerFlavor::OpensshWindows, "win", "ssh-ed25519 W")
            .unwrap();
        let pins = store.all_pins().unwrap();
        let shape: Vec<(ServerFlavor, &str, &str)> = pins
            .iter()
            .map(|(f, h, k)| (*f, h.as_str(), k.as_str()))
            .collect();
        assert_eq!(
            shape,
            vec![
                (ServerFlavor::TailscaleSsh, "alpha", "ssh-ed25519 A"),
                (ServerFlavor::Openssh, "beta", "ssh-ed25519 B"),
                (ServerFlavor::Openssh, "zeta", "ssh-ed25519 Z"),
                (ServerFlavor::OpensshWindows, "win", "ssh-ed25519 W"),
            ],
            "flavor order fixed, hosts sorted within a flavor"
        );
        // Forget removes exactly the one (flavor, host) row — the same host
        // pinned under another flavor is untouched.
        store.forget(ServerFlavor::Openssh, "beta").unwrap();
        let pins = store.all_pins().unwrap();
        assert_eq!(pins.len(), 3);
        assert!(pins
            .iter()
            .all(|(f, h, _)| !(*f == ServerFlavor::Openssh && h == "beta")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// M2a: a corrupt store fails the LISTING closed too (Hostkey error, the
    /// connect-path behavior) — the dialog never shows a partial guess.
    #[test]
    fn all_pins_corrupt_store_fails_closed() {
        let dir = tempfile_like("trust-allpins-corrupt".to_string());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("pins.openssh.json"), b"{not json").unwrap();
        let store = TrustStore::new(&dir);
        let e = store.all_pins().unwrap_err();
        assert_eq!(e.kind, ErrorKind::Hostkey);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// W2: crash leftovers must never block a legitimate pin write (random
    /// suffix can't collide even with a recycled pid), and STALE leftovers
    /// (mtime > 1 h) are swept while fresh ones — possibly a concurrent live
    /// writer's — are left alone.
    #[test]
    fn tmp_leftovers_never_block_writes_and_stale_ones_are_swept() {
        let dir = tempfile_like("trust-tmp".to_string());
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("pins.openssh.json");

        // Crash leftover with OUR pid in the OLD naming scheme: the pre-W2
        // create_new would have failed with "File exists" on pid reuse.
        let recycled = dir.join(format!("pins.openssh.tmp-{}", std::process::id()));
        std::fs::write(&recycled, b"crash").unwrap();
        // Stale leftover (mtime 2 h ago): must be swept.
        let stale = dir.join("pins.openssh.tmp-999999-deadbeef");
        std::fs::write(&stale, b"stale").unwrap();
        set_mtime_for_test(
            &stale,
            std::time::SystemTime::now() - std::time::Duration::from_secs(7200),
        );
        // Fresh leftover: must survive (could be a concurrent live writer).
        let fresh = dir.join("pins.openssh.tmp-999999-0000beef");
        std::fs::write(&fresh, b"fresh").unwrap();

        let mut pins = BTreeMap::new();
        pins.insert("host".to_string(), "ssh-ed25519 AAA".to_string());
        save_pins(&dir, &file, &pins).expect("write succeeds despite leftovers");
        assert!(file.exists());
        assert!(!stale.exists(), "stale leftover swept");
        assert!(fresh.exists(), "fresh leftover untouched");
        assert!(recycled.exists(), "crash leftover (fresh mtime) untouched");
        // No tmp file from THIS write survived (renamed onto the pin file).
        let tmps: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.contains(".tmp-"))
            .collect();
        assert_eq!(
            tmps.len(),
            2,
            "recycled-pid + fresh leftovers remain (stale one swept): {tmps:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Portable mtime setter (std `FileTimes` — same semantics on every
    /// platform, so the W2 sweep test also runs on Windows; the previous
    /// libc `utimensat` version was Unix-only). Sets atime+mtime, matching
    /// the old `timespec [ts, ts]` behavior.
    fn set_mtime_for_test(path: &Path, when: std::time::SystemTime) {
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .expect("open file for mtime change");
        let times = std::fs::FileTimes::new()
            .set_accessed(when)
            .set_modified(when);
        f.set_times(times).expect("set mtime");
    }

    /// Unique temp dir under the system temp root (isolated per test).
    fn tempfile_like(tag: String) -> PathBuf {
        let mut p = std::env::temp_dir();
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        p.push(format!(
            "taildrop-m1-{tag}-{}-{nonce:x}",
            std::process::id()
        ));
        p
    }

    /// Finding #29: `TrustStore` acquires a per-flavor interprocess `File::lock()`
    /// so concurrent writers (and an externally held OS lock) serialize cleanly
    /// without losing host-key pins.
    #[test]
    fn u3_f29_trust_store_uses_interprocess_file_lock_and_preserves_pins() {
        let dir = tempfile_like("u3-f29".into());
        let store = TrustStore::new(&dir);
        let lock_path = store.store_lock_path();
        ensure_trust_dir(&dir).unwrap();
        let external_lock = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        external_lock.lock().unwrap();

        let dir_clone = dir.clone();
        let started = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let finished = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let started_c = std::sync::Arc::clone(&started);
        let finished_c = std::sync::Arc::clone(&finished);
        let worker = std::thread::spawn(move || {
            let s = TrustStore::new(&dir_clone);
            started_c.store(true, std::sync::atomic::Ordering::SeqCst);
            s.check_and_record(ServerFlavor::Openssh, "peer-a", "ssh-ed25519 AAAA")
                .unwrap();
            finished_c.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        while !started.load(std::sync::atomic::Ordering::SeqCst) {
            std::thread::yield_now();
        }
        std::thread::sleep(std::time::Duration::from_millis(60));
        assert!(
            !finished.load(std::sync::atomic::Ordering::SeqCst),
            "TrustStore must block while interprocess OS lock is held"
        );
        // Simulate another process writing peer-b while holding the OS lock, then unlock.
        let mut pins = BTreeMap::new();
        pins.insert("peer-b".to_string(), "ssh-ed25519 BBBB".to_string());
        save_pins(&dir, &store.pin_file(ServerFlavor::Openssh), &pins).unwrap();
        external_lock.unlock().unwrap();
        drop(external_lock);
        worker.join().unwrap();

        let all = store.all_pins().unwrap();
        assert_eq!(
            all.len(),
            2,
            "both peer-a and peer-b pins must survive: {all:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
