//! Listing: local scandir + remote SFTP readdir (report §7.1). Produces the
//! `Listing` wire shape the panes render. Two safety rules carried from the
//! plugin here (report §4.8 superseded for the text-forgery class by binary
//! SFTP attrs, but these remain):
//!   - names that cannot be read safely are SKIPPED and COUNTED, never
//!     rendered and never guessed (§4.16). IMPORTANT (B3): russh-sftp
//!     decodes remote filenames LOSSILY (`String::from_utf8_lossy`,
//!     buf.rs:20-24) — a raw non-UTF-8 name arrives as U+FFFD replacements,
//!     NOT as an error. A remote name containing U+FFFD is therefore a
//!     GUESS (the true bytes are unrecoverable, and two distinct raw names
//!     can collapse into one); acting on it would send `ef bf bd` back to
//!     the server and could hit a different file. `safe_remote_name`
//!     rejects it at every remote boundary and it is counted exactly once.
//!   - directory symlinks resolve to `kind: dir` so Enter opens them like
//!     folders (bounded by MAX_LINK_PROBES; §8 "start with links-as-files"
//!     is upgraded here to a bounded follow since it's cheap and matches the
//!     plugin's `-cd`/`pwd` behavior).
//!
//! Paths are data: nothing here shells out or concatenates into a command.

use std::path::{Path, PathBuf};

use crate::browser::guards;
use crate::browser::transport::{RemoteNode, SftpTransport};
use crate::browser::{
    BrowserError, Entry, EntryKind, Listing, MAX_LINK_PROBES, MAX_LISTING_ENTRIES,
};

/// Synthetic sentinel node name emitted by bounded `read_dir_paged` when capped
/// to report skipped/duplicate counts in O(1) memory without retaining rejected
/// `RemoteNode` entries (Audit Bug #14). Contains `\0`, which can never occur in
/// a valid filename.
pub(crate) const SKIPPED_COUNT_SENTINEL: &str = "\0__taildrop_skipped_count__";

/// True when a name is safe to show and act on: non-empty, not `.`/`..`,
/// no `/`, no control characters. Mirrors the plugin's `safe_name`.
pub fn safe_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && guards::control_char_problem(name).is_none()
}

/// Remote-only extension of [`safe_name`] (B3): any U+FFFD means the name
/// came through russh-sftp's lossy decode — the real bytes are unknown and
/// the name is a guess. Skip + count exactly once; never actionable.
/// (A server literally sending U+FFFD is indistinguishable from the lossy
/// case — treating both as unsafe is the fail-closed direction.)
pub fn safe_remote_name(name: &str) -> bool {
    safe_name(name) && !name.contains('\u{FFFD}')
}

fn mtime_of(sys: &std::fs::Metadata) -> i64 {
    sys.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(unix)]
fn perm_of(meta: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o7777
}

#[cfg(not(unix))]
fn perm_of(meta: &std::fs::Metadata) -> u32 {
    if meta.permissions().readonly() {
        0o444
    } else {
        0o644
    }
}

/// Local listing. `path` empty or `~` means the user's home. Skips (and
/// counts) names that can't be read safely; resolves directory symlinks
/// within a bounded probe budget; enforces [`MAX_LISTING_ENTRIES`].
pub fn list_local(path: &str) -> Result<Listing, BrowserError> {
    list_local_with_cap(path, MAX_LISTING_ENTRIES)
}

/// Normalize a local Windows drive path (`C:\Users\alice`, `C:\`, `\\?\C:\...`,
/// or `/C:/Users/alice`) into the browser's canonical forward-slash drive form
/// (`/C:/Users/alice`, `/C:/`) so `paths.ts` Up/parent/join navigation works
/// identically for local and remote Windows panes (Audit Bug #9).
pub fn normalize_local_windows_path(raw: &str) -> String {
    let trimmed = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!("//{unc}")
    } else {
        raw.strip_prefix(r"\\?\").unwrap_or(raw).to_string()
    };
    let slashed = trimmed.replace('\\', "/");
    let without_leading = slashed.strip_prefix('/').unwrap_or(&slashed);
    let bytes = without_leading.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let drive = &without_leading[..2];
        let rest = without_leading[2..].trim_matches('/');
        if rest.is_empty() {
            return format!("/{drive}/");
        }
        return format!("/{drive}/{rest}");
    }
    if slashed.trim_matches('/').is_empty() {
        "/".to_string()
    } else {
        slashed
    }
}

/// Convert a browser-normalized local path back to a native OS `PathBuf`
/// (`windows = true`: `/C:/Users/alice` -> `C:\Users\alice`, `/C:/` -> `C:\`;
/// `windows = false`: pass through verbatim so POSIX backslashes are never
/// altered — Audit Bug #9).
pub fn to_local_os_path_for(path: &str, windows: bool) -> PathBuf {
    if !windows {
        return PathBuf::from(path);
    }
    let stripped = path.strip_prefix('/').unwrap_or(path);
    let bytes = stripped.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let drive = &stripped[..2];
        let rest = stripped[2..].replace('/', "\\");
        if rest.is_empty() || rest == "\\" {
            return PathBuf::from(format!("{drive}\\"));
        }
        let rest_clean = rest.trim_start_matches('\\');
        return PathBuf::from(format!("{drive}\\{rest_clean}"));
    }
    PathBuf::from(path.replace('/', "\\"))
}

pub fn to_local_os_path(path: &str) -> PathBuf {
    to_local_os_path_for(path, cfg!(windows))
}

#[cfg(any(windows, test))]
fn build_windows_drive_listing(
    drives: impl IntoIterator<Item = (char, i64, u32)>,
    max_entries: usize,
    user: String,
    home: String,
) -> Listing {
    let mut entries = Vec::new();
    let mut truncated = false;
    for (letter, mtime, perm) in drives {
        if entries.len() >= max_entries {
            truncated = true;
            break;
        }
        entries.push(Entry {
            name: format!("{letter}:"),
            kind: EntryKind::Dir,
            link: false,
            size: 0,
            mtime,
            perm,
        });
    }
    Listing {
        path: "/".to_string(),
        entries,
        skipped: 0,
        user,
        home,
        truncated,
    }
}

#[cfg(windows)]
fn list_windows_drives(max_entries: usize, user: String, home: String) -> Listing {
    let drives = ('A'..='Z').filter_map(|letter| {
        let root = format!("{letter}:\\");
        let meta = std::fs::metadata(&root).ok()?;
        Some((letter, mtime_of(&meta), perm_of(&meta)))
    });
    build_windows_drive_listing(drives, max_entries, user, home)
}

fn map_local_open_err(requested: &str, e: std::io::Error) -> BrowserError {
    let kind = match e.kind() {
        std::io::ErrorKind::NotFound => crate::browser::ErrorKind::Notfound,
        std::io::ErrorKind::PermissionDenied => crate::browser::ErrorKind::Denied,
        _ => crate::browser::ErrorKind::Other,
    };
    BrowserError::new(kind, format!("Can't open {requested}: {e}"))
}

fn list_local_with_cap(path: &str, max_entries: usize) -> Result<Listing, BrowserError> {
    let home = local_home();
    let expanded = expand_home(path, &home);
    let requested = if cfg!(windows) {
        normalize_local_windows_path(&expanded)
    } else {
        expanded
    };
    let user = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_default();

    // Bug #29: On Windows, `"/"` is the virtual root listing existing logical
    // drive roots (`C:`, `D:`, ...) so going Up from `/C:/` or `/D:/` never
    // drops drive letters or jumps onto the process CWD drive.
    #[cfg(windows)]
    if requested == "/" {
        return Ok(list_windows_drives(max_entries, user, home));
    }

    let dir = to_local_os_path(&requested);
    // Bug #30: Canonicalize real directories before building `Listing.path` so
    // `..`, `.`, relative paths, and parent symlinks collapse to the true
    // absolute folder (matching `list_remote`'s `realpath` behavior).
    let canon_dir = std::fs::canonicalize(&dir).map_err(|e| map_local_open_err(&requested, e))?;
    let resolved = if cfg!(windows) {
        normalize_local_windows_path(&canon_dir.to_string_lossy())
    } else {
        canon_dir.to_string_lossy().to_string()
    };

    let rd = std::fs::read_dir(&canon_dir).map_err(|e| map_local_open_err(&resolved, e))?;

    let mut entries = Vec::new();
    let mut skipped = 0u32;
    let mut link_probes = 0usize;
    let mut truncated = false;
    for item in rd {
        let de = match item {
            Ok(de) => de,
            Err(_) => {
                skipped += 1;
                continue;
            }
        };
        // A non-UTF-8 filename can never be rendered safely — skip+count.
        let name = match de.file_name().into_string() {
            Ok(n) => n,
            Err(_) => {
                skipped += 1;
                continue;
            }
        };
        if !safe_name(&name) {
            // `.`/`..` are structural, not "unsafe" — don't count them.
            if name != "." && name != ".." {
                skipped += 1;
            }
            continue;
        }
        if entries.len() >= max_entries {
            // At least one additional valid entry exists beyond the display cap.
            truncated = true;
            break;
        }
        // Take symlink_metadata directly for the link flag, then follow
        // directory symlinks below within the probe budget.
        let lm = match std::fs::symlink_metadata(de.path()) {
            Ok(m) => m,
            Err(_) => {
                skipped += 1;
                continue;
            }
        };
        let is_link = lm.file_type().is_symlink();
        let mut is_dir = lm.is_dir();
        if is_link && !is_dir && link_probes < MAX_LINK_PROBES {
            link_probes += 1;
            if let Ok(target) = std::fs::metadata(de.path()) {
                is_dir = target.is_dir();
            }
        }
        let size = if is_dir { 0 } else { lm.len() };
        entries.push(Entry {
            name,
            kind: if is_dir {
                EntryKind::Dir
            } else {
                EntryKind::File
            },
            link: is_link,
            size,
            mtime: mtime_of(&lm),
            perm: perm_of(&lm),
        });
    }

    Ok(Listing {
        path: resolved,
        entries,
        skipped,
        user,
        home,
        truncated,
    })
}

/// Expand a leading `~` against `home` (the pane's own machine home). Empty
/// path means home itself.
pub fn expand_home(path: &str, home: &str) -> String {
    if path.is_empty() {
        return home.to_string();
    }
    if path == "~" {
        return home.to_string();
    }
    if let Some(rest) = path.strip_prefix("~/") {
        return format!("{}/{}", home.trim_end_matches('/'), rest);
    }
    path.to_string()
}

/// Remote listing over the transport. `path` empty means the session home
/// (resolved via realpath("."), the plugin's Windows-safe home discovery).
/// Directory symlinks resolve to `kind: dir` within a bounded probe budget;
/// returned entries are capped at [`MAX_LISTING_ENTRIES`].
pub async fn list_remote(
    t: &dyn SftpTransport,
    path: &str,
    home_hint: &str,
    user: &str,
) -> Result<Listing, BrowserError> {
    list_remote_with_cap(t, path, home_hint, user, MAX_LISTING_ENTRIES).await
}

async fn list_remote_with_cap(
    t: &dyn SftpTransport,
    path: &str,
    home_hint: &str,
    user: &str,
    max_entries: usize,
) -> Result<Listing, BrowserError> {
    let resolved = if path.is_empty() {
        t.realpath(".")
            .await
            .unwrap_or_else(|_| home_hint.to_string())
    } else {
        // Ask the server to canonicalize so `..`, `//`, and symlinks in the
        // path collapse to the true folder (the pane shows the real path).
        t.realpath(path).await.unwrap_or_else(|_| path.to_string())
    };

    let nodes = t.read_dir_limited(&resolved, max_entries).await?;
    let cap = nodes.len().min(max_entries);
    let mut entries = Vec::with_capacity(cap);
    // The transport appends its skipped-count sentinel after cap + 1 valid
    // nodes. Read that count before truncation stops the presentation loop.
    let mut skipped = nodes
        .iter()
        .filter(|node| node.name == SKIPPED_COUNT_SENTINEL)
        .fold(0u32, |count, node| {
            count.saturating_add(node.size.min(u32::MAX as u64) as u32)
        });
    let mut link_probes = 0usize;
    let mut seen = std::collections::HashSet::with_capacity(cap);
    let mut truncated = false;
    for node in nodes {
        if node.name == SKIPPED_COUNT_SENTINEL {
            continue;
        }
        if !safe_remote_name(&node.name) {
            if node.name != "." && node.name != ".." {
                skipped += 1;
            }
            continue;
        }
        // Duplicate names in one listing are a server defect — keep only the
        // first, count the rest as skipped (plugin: names present exactly once).
        if !seen.insert(node.name.clone()) {
            skipped += 1;
            continue;
        }
        if entries.len() >= max_entries {
            // At least one more valid, non-duplicate entry exists beyond cap.
            truncated = true;
            break;
        }
        let mut is_dir = node.is_dir;
        let is_link = node.is_symlink;
        if is_link && !is_dir && link_probes < MAX_LINK_PROBES {
            link_probes += 1;
            let child = join(&resolved, &node.name);
            if let Ok(Some(st)) = t.stat(&child).await {
                is_dir = st.is_dir;
            }
        }
        entries.push(entry_from_node(node, is_dir));
    }

    let home = if home_hint.is_empty() {
        resolved.clone()
    } else {
        home_hint.to_string()
    };
    Ok(Listing {
        path: resolved,
        entries,
        skipped,
        user: user.to_string(),
        home,
        truncated,
    })
}

fn entry_from_node(node: RemoteNode, is_dir: bool) -> Entry {
    Entry {
        name: node.name,
        kind: if is_dir {
            EntryKind::Dir
        } else {
            EntryKind::File
        },
        link: node.is_symlink,
        size: node.size,
        mtime: node.mtime,
        perm: node.perm,
    }
}

/// POSIX-style join used for link probing (SFTP always uses `/`).
pub fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() || dir == "/" {
        format!("/{name}")
    } else {
        format!("{}/{}", dir.trim_end_matches('/'), name)
    }
}

/// The home folder used by local listing and delete guards: normalized to
/// `/C:/Users/...` on Windows so local panes match the browser path contract
/// (Audit Bug #9).
pub fn local_home() -> String {
    let raw = dirs::home_dir()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    if cfg!(windows) && !raw.is_empty() {
        normalize_local_windows_path(&raw)
    } else {
        raw
    }
}

/// Convenience for tests and open(): is this path inside `dir`?
pub fn path_within(dir: &Path, path: &Path) -> bool {
    path.starts_with(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_name_rules() {
        assert!(safe_name("report.pdf"));
        assert!(safe_name("with space"));
        assert!(safe_name("café"));
        assert!(safe_name("literal*?["));
        assert!(!safe_name(""));
        assert!(!safe_name("."));
        assert!(!safe_name(".."));
        assert!(!safe_name("a/b"));
        assert!(!safe_name("line\nbreak"));
        assert!(!safe_name("tab\tx"));
    }

    /// Audit Bug #9: local Windows drive paths normalize to `/C:/...` for the
    /// browser UI and convert back to native `C:\...` at OS boundaries without
    /// altering literal backslashes on POSIX paths.
    #[test]
    fn u4_audit_bug9_local_windows_path_roundtrip_and_posix_preservation() {
        assert_eq!(
            normalize_local_windows_path(r"C:\Users\alice\Documents"),
            "/C:/Users/alice/Documents"
        );
        assert_eq!(normalize_local_windows_path(r"C:\"), "/C:/");
        assert_eq!(
            normalize_local_windows_path(r"\\?\D:\Work\Sub\"),
            "/D:/Work/Sub"
        );
        assert_eq!(
            to_local_os_path_for("/C:/Users/alice/Documents", true),
            PathBuf::from(r"C:\Users\alice\Documents")
        );
        assert_eq!(to_local_os_path_for("/C:/", true), PathBuf::from(r"C:\"));
        assert_eq!(to_local_os_path_for("/C:", true), PathBuf::from(r"C:\"));
        // POSIX literal backslashes stay completely untouched.
        assert_eq!(
            to_local_os_path_for(r"/tmp/dir\with\backslash", false),
            PathBuf::from(r"/tmp/dir\with\backslash")
        );
    }

    #[test]
    fn expand_home_rules() {
        assert_eq!(expand_home("", "/home/alice"), "/home/alice");
        assert_eq!(expand_home("~", "/home/alice"), "/home/alice");
        assert_eq!(expand_home("~/docs", "/home/alice"), "/home/alice/docs");
        assert_eq!(expand_home("~/docs", "/home/alice/"), "/home/alice/docs");
        assert_eq!(expand_home("/etc", "/home/alice"), "/etc");
        // A name that merely starts with ~ but isn't ~/ is left alone.
        assert_eq!(expand_home("~bob/x", "/home/alice"), "~bob/x");
    }

    #[test]
    fn join_rules() {
        assert_eq!(join("/a", "b"), "/a/b");
        assert_eq!(join("/a/", "b"), "/a/b");
        assert_eq!(join("/", "b"), "/b");
        assert_eq!(join("", "b"), "/b");
    }

    #[test]
    fn local_listing_skips_unsafe_and_counts() {
        let dir = tempdir("listing");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("ok.txt"), b"hi").unwrap();
        std::fs::create_dir(dir.join("sub")).unwrap();
        // A name with a newline is unsafe to render — must be skipped+counted.
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let bad = std::ffi::OsStr::from_bytes(b"line\nbreak");
            let _ = std::fs::write(Path::new(&dir).join(bad), b"x");
        }
        let path = dir.to_string_lossy().to_string();
        let listing = list_local(&path).unwrap();
        assert!(listing
            .entries
            .iter()
            .any(|e| e.name == "ok.txt" && e.kind == EntryKind::File));
        assert!(listing
            .entries
            .iter()
            .any(|e| e.name == "sub" && e.kind == EntryKind::Dir));
        // No unsafe name reached the entries.
        assert!(listing.entries.iter().all(|e| safe_name(&e.name)));
        #[cfg(unix)]
        assert!(
            listing.skipped >= 1,
            "newline name should be skipped+counted"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_listing_dir_symlink_resolves_to_dir() {
        #[cfg(unix)]
        {
            let dir = tempdir("links");
            std::fs::create_dir_all(dir.join("real")).unwrap();
            std::os::unix::fs::symlink(dir.join("real"), dir.join("link")).unwrap();
            let listing = list_local(&dir.to_string_lossy()).unwrap();
            let link = listing.entries.iter().find(|e| e.name == "link").unwrap();
            assert!(link.link, "link flag set");
            assert_eq!(link.kind, EntryKind::Dir, "dir symlink opens like a dir");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn safe_remote_name_rejects_the_lossy_replacement_char() {
        // B3: russh-sftp decodes raw bytes 63 61 66 e9 as "caf\u{FFFD}".
        assert!(!safe_remote_name("caf\u{FFFD}"));
        assert!(!safe_remote_name("\u{FFFD}"));
        assert!(!safe_remote_name("a\u{FFFD}b"));
        // Ordinary unicode names stay safe (U+FFFD is the ONLY extra reject).
        assert!(safe_remote_name("café"));
        assert!(safe_remote_name("报告.pdf"));
        assert!(safe_remote_name("emoji-🎉.txt"));
        // The LOCAL rule is unchanged: a literal U+FFFD is valid UTF-8 on
        // disk, where the real bytes are known and never guessed.
        assert!(safe_name("caf\u{FFFD}"));
        // Everything safe_name rejects stays rejected.
        assert!(!safe_remote_name(""));
        assert!(!safe_remote_name(".."));
        assert!(!safe_remote_name("a/b"));
        assert!(!safe_remote_name("a\nb"));
    }

    #[test]
    fn local_listing_enforces_entry_cap_and_handles_broken_symlink() {
        let dir = tempdir("listing-cap");
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..10 {
            std::fs::write(dir.join(format!("f-{i:02}.txt")), b"x").unwrap();
        }
        let path = dir.to_string_lossy().to_string();
        let capped = list_local_with_cap(&path, 4).unwrap();
        assert_eq!(capped.entries.len(), 4);
        assert!(
            capped.truncated,
            "over-cap local listing must mark truncated"
        );
        let exact = list_local_with_cap(&path, 10).unwrap();
        assert_eq!(exact.entries.len(), 10);
        assert!(
            !exact.truncated,
            "exact-cap local listing must not mark truncated"
        );
        let zero = list_local_with_cap(&path, 0).unwrap();
        assert_eq!(zero.entries.len(), 0);
        assert!(zero.truncated);

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.join("missing-target"), dir.join("dangling")).unwrap();
            let all = list_local(&path).unwrap();
            let dangling = all
                .entries
                .iter()
                .find(|e| e.name == "dangling")
                .expect("dangling symlink listed via symlink_metadata without double-stat");
            assert!(dangling.link);
            assert_eq!(dangling.kind, EntryKind::File);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Bug #29: Windows `"/"` virtual listing enumerates logical drive roots
    /// (`C:`, `D:`, ...) as directory entries with `Listing.path = "/"`, and
    /// `to_local_os_path_for` + `normalize_local_windows_path` round-trip drive
    /// roots cleanly.
    #[test]
    fn bug29_windows_virtual_drive_root_listing_and_roundtrip() {
        let listing = build_windows_drive_listing(
            [('C', 100, 0o755), ('D', 200, 0o755)],
            10,
            "alice".into(),
            "/C:/Users/alice".into(),
        );
        assert_eq!(listing.path, "/");
        assert!(!listing.truncated);
        assert_eq!(listing.skipped, 0);
        assert_eq!(listing.entries.len(), 2);
        assert_eq!(listing.entries[0].name, "C:");
        assert_eq!(listing.entries[0].kind, EntryKind::Dir);
        assert_eq!(listing.entries[1].name, "D:");
        assert_eq!(listing.entries[1].kind, EntryKind::Dir);

        let capped = build_windows_drive_listing(
            [('C', 0, 0o755), ('D', 0, 0o755)],
            1,
            "alice".into(),
            "/C:/Users/alice".into(),
        );
        assert_eq!(capped.entries.len(), 1);
        assert!(capped.truncated);

        assert_eq!(normalize_local_windows_path("/"), "/");
        assert_eq!(normalize_local_windows_path(r"\"), "/");
        assert_eq!(normalize_local_windows_path("//"), "/");
        assert_eq!(normalize_local_windows_path(r"\\?\C:\"), "/C:/");
        assert_eq!(
            normalize_local_windows_path(r"\\?\UNC\server\share\dir"),
            "//server/share/dir"
        );
        assert_eq!(to_local_os_path_for("/C:", true), PathBuf::from(r"C:\"));
        assert_eq!(to_local_os_path_for("/C:/", true), PathBuf::from(r"C:\"));

        #[cfg(windows)]
        {
            let real = list_local("/").expect("Windows list_local(\"/\") lists drives");
            assert_eq!(real.path, "/");
            assert!(
                !real.entries.is_empty(),
                "Windows host must report at least one logical drive"
            );
            assert!(real
                .entries
                .iter()
                .all(|e| e.kind == EntryKind::Dir && e.name.len() == 2 && e.name.ends_with(':')));
        }
    }

    /// Bug #30: `list_local` canonicalizes `..` and relative paths so
    /// `Listing.path` never retains uncanonicalized traversal segments.
    #[test]
    fn bug30_local_listing_canonicalizes_dotdot_and_relative_paths() {
        let dir = tempdir("bug30-canon");
        let sub = dir.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(dir.join("marker.txt"), b"ok").unwrap();

        let expected = std::fs::canonicalize(&dir).unwrap();
        let expected_str = if cfg!(windows) {
            normalize_local_windows_path(&expected.to_string_lossy())
        } else {
            expected.to_string_lossy().to_string()
        };

        let dotdot = format!("{}/..", sub.to_string_lossy());
        let listing = list_local(&dotdot).expect("dotdot local listing succeeds");
        assert_eq!(listing.path, expected_str);
        assert!(
            !listing.path.split('/').any(|s| s == "." || s == ".."),
            "canonical Listing.path must not contain `.` or `..`: {}",
            listing.path
        );
        assert!(listing.entries.iter().any(|e| e.name == "marker.txt"));

        let rel = list_local(".").expect("relative `.` listing succeeds");
        assert!(
            rel.path.starts_with('/'),
            "relative `.` must canonicalize to an absolute browser path: {}",
            rel.path
        );
        assert!(
            !rel.path.split('/').any(|s| s == "." || s == ".."),
            "relative `.` must not retain dot segments: {}",
            rel.path
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    struct StubListingTransport {
        nodes: Vec<RemoteNode>,
        stat_calls: std::sync::atomic::AtomicUsize,
        exts: std::collections::BTreeMap<String, String>,
    }

    #[async_trait::async_trait]
    impl SftpTransport for StubListingTransport {
        async fn realpath(&self, path: &str) -> Result<String, BrowserError> {
            Ok(path.to_string())
        }
        async fn read_dir(&self, _: &str) -> Result<Vec<RemoteNode>, BrowserError> {
            Ok(self.nodes.clone())
        }
        async fn stat(&self, _: &str) -> Result<Option<RemoteNode>, BrowserError> {
            self.stat_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(None)
        }
        async fn lstat(&self, _: &str) -> Result<Option<RemoteNode>, BrowserError> {
            Ok(None)
        }
        async fn mkdir(&self, _: &str, _: u32) -> Result<(), BrowserError> {
            unreachable!()
        }
        async fn remove_file(&self, _: &str) -> Result<(), BrowserError> {
            unreachable!()
        }
        async fn remove_dir(&self, _: &str) -> Result<(), BrowserError> {
            unreachable!()
        }
        async fn rename(&self, _: &str, _: &str) -> Result<(), BrowserError> {
            unreachable!()
        }
        async fn posix_rename(&self, _: &str, _: &str) -> Result<(), BrowserError> {
            unreachable!()
        }
        async fn hardlink(&self, _: &str, _: &str) -> Result<(), BrowserError> {
            unreachable!()
        }
        async fn symlink(&self, _: &str, _: &str) -> Result<(), BrowserError> {
            unreachable!()
        }
        async fn read_link(&self, _: &str) -> Result<String, BrowserError> {
            unreachable!()
        }
        async fn open_read(
            &self,
            _: &str,
        ) -> Result<Box<dyn crate::browser::transport::RemoteReader>, BrowserError> {
            unreachable!()
        }
        async fn create_exclusive(
            &self,
            _: &str,
            _: u32,
        ) -> Result<Box<dyn crate::browser::transport::RemoteWriter>, BrowserError> {
            unreachable!()
        }
        async fn set_attrs(
            &self,
            _: &str,
            _: Option<u32>,
            _: Option<i64>,
        ) -> Result<(), BrowserError> {
            unreachable!()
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

    fn stub_file_node(name: String, is_symlink: bool) -> RemoteNode {
        RemoteNode {
            name,
            is_dir: false,
            is_symlink,
            is_regular: !is_symlink,
            is_unknown: false,
            size: 1,
            mtime: 0,
            perm: 0o644,
        }
    }

    #[tokio::test]
    async fn remote_listing_enforces_entry_cap_and_stops_probing() {
        let mut nodes = vec![
            stub_file_node("bad\nname".into(), false),
            stub_file_node("dup".into(), false),
            stub_file_node("dup".into(), false),
        ];
        for i in 0..8 {
            nodes.push(stub_file_node(format!("link-{i}"), true));
        }
        let t = StubListingTransport {
            nodes,
            stat_calls: std::sync::atomic::AtomicUsize::new(0),
            exts: Default::default(),
        };
        let listing = list_remote_with_cap(&t, "/dir", "/home", "alice", 3)
            .await
            .unwrap();
        assert_eq!(listing.entries.len(), 3);
        assert!(
            listing.truncated,
            "over-cap remote listing must mark truncated"
        );
        assert_eq!(listing.skipped, 2, "unsafe + duplicate counted before cap");
        // Only the 2 symlinks that fit within the cap of 3 (after "dup") are probed.
        assert_eq!(
            t.stat_calls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "must stop probing symlinks once entry cap is reached"
        );
        // Exact-cap listing with no extra valid entries is NOT truncated.
        let exact = list_remote_with_cap(&t, "/dir", "/home", "alice", 9)
            .await
            .unwrap();
        assert_eq!(exact.entries.len(), 9);
        assert!(!exact.truncated);
    }

    #[tokio::test]
    async fn oracle_truncated_listing_keeps_transport_skipped_count() {
        let mut sentinel = stub_file_node(SKIPPED_COUNT_SENTINEL.into(), false);
        sentinel.size = 499;
        let t = StubListingTransport {
            nodes: vec![
                stub_file_node("dup.txt".into(), false),
                stub_file_node("one.txt".into(), false),
                sentinel,
            ],
            stat_calls: std::sync::atomic::AtomicUsize::new(0),
            exts: Default::default(),
        };
        let listing = list_remote_with_cap(&t, "/dir", "/home", "alice", 1)
            .await
            .unwrap();
        assert!(listing.truncated);
        assert_eq!(listing.entries.len(), 1);
        assert_eq!(
            listing.skipped, 499,
            "truncation must not discard the transport's trailing count"
        );
    }

    #[tokio::test]
    async fn remote_listing_enforces_max_listing_entries() {
        let nodes: Vec<RemoteNode> = (0..MAX_LISTING_ENTRIES + 5)
            .map(|i| stub_file_node(format!("n-{i}"), false))
            .collect();
        let t = StubListingTransport {
            nodes,
            stat_calls: std::sync::atomic::AtomicUsize::new(0),
            exts: Default::default(),
        };
        let listing = list_remote(&t, "/big", "/home", "alice").await.unwrap();
        assert_eq!(listing.entries.len(), MAX_LISTING_ENTRIES);
        assert!(listing.truncated);
    }

    fn tempdir(tag: &str) -> PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "taildrop-m1-{tag}-{}-{nonce:x}",
            std::process::id()
        ))
    }
}
