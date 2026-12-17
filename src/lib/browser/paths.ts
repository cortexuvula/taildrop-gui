/**
 * Path rules for the two-pane browser — a faithful port of the plugin's
 * FilePane.qml:157-183. Remote POSIX paths look like "/home/user/...";
 * remote Windows peers (browse+pull only in M1) present SFTP paths as
 * "/C:/Users/..." — the drive-root rule keeps that shape stable under
 * parent/join so "Up" from "/C:/Users" lands on "/C:/" and then on "/".
 *
 * Pure string functions: no I/O, fully unit-testable, never throw.
 */

/**
 * Normalize a raw Windows drive path (e.g. "C:\\Users\\alice" or "C:\\") into
 * the canonical forward-slash drive form ("/C:/Users/alice", "/C:/").
 * Leaves POSIX paths (including literal backslashes like "/home/u/foo\\bar")
 * completely untouched (Audit Bug #9).
 */
export function normalizeWindowsDrivePath(p: string): string {
  if (!p) return "";
  if (/^[A-Za-z]:(?:[\\/]|$)/.test(p)) {
    const slashed = p.replace(/\\/g, "/");
    const drive = slashed.slice(0, 2);
    const rest = slashed.slice(2).replace(/^\/+|\/+$/g, "");
    return rest ? `/${drive}/${rest}` : `/${drive}/`;
  }
  if (/^\/[A-Za-z]:\/?$/.test(p)) {
    return `/${p.slice(1, 3)}/`;
  }
  return p;
}

/** "" and "/" are both treated as root (the plugin's isRoot). */
export function isRoot(p: string): boolean {
  return p === "" || p === "/";
}

/**
 * Parent folder, plugin-exact:
 *  - raw Windows drive paths ("C:\\Users\\alice") are normalized to "/C:/..."
 *    without altering literal POSIX backslashes ("/home/u/a\\b")
 *  - trailing slashes are stripped first
 *  - anything at depth ≤ 1 goes to "/"
 *  - a bare drive root "/C:" is normalized back to "/C:/"
 */
export function parentOf(p: string): string {
  const norm = normalizeWindowsDrivePath(p || "");
  const s = norm.replace(/\/+$/, "");
  const i = s.lastIndexOf("/");
  if (i <= 0) return "/";
  const parent = s.substring(0, i);
  return /^\/[A-Za-z]:$/.test(parent) ? parent + "/" : parent;
}

/** Last path component (trailing slashes stripped first). */
export function baseName(p: string): string {
  const norm = normalizeWindowsDrivePath(p || "");
  const s = norm.replace(/\/+$/, "");
  return s.substring(s.lastIndexOf("/") + 1);
}

/** Join a folder and a name with exactly one "/" between them. */
export function join(base: string, name: string): string {
  const norm = normalizeWindowsDrivePath(base || "");
  if (!norm || norm === "/") {
    if (/^[A-Za-z]:\/?$/.test(name)) return `/${name.slice(0, 2)}/`;
    return "/" + name;
  }
  return norm.replace(/\/+$/, "") + "/" + name;
}

/**
 * "~" expansion for the path bar (Ctrl+L). "~" alone → home (or "" when
 * home is unknown so the server resolves the target's real home); "~/x" →
 * home-relative join; anything else passes through trimmed.
 */
export function expandHome(input: string, home: string): string {
  const normHome = normalizeWindowsDrivePath(home || "");
  const t = (input || "").trim();
  if (t === "~") return normHome;
  if (t.startsWith("~/")) return join(normHome || "/", t.substring(2));
  return normalizeWindowsDrivePath(t);
}

/** True when "Up" would be a no-op (already at the top). */
export function atRoot(p: string): boolean {
  const norm = normalizeWindowsDrivePath(p || "");
  return isRoot(norm) || parentOf(norm) === norm;
}
