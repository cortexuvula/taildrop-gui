/**
 * One browser pane's state machine — port of FilePane.qml (serial requests +
 * stale-result guard at :110-115, marks-else-cursor selection at :318-331,
 * blocked-pane semantics at :64).
 *
 * Serial + stale guard: every load takes a sequence number; when it resolves,
 * a newer request (or an unmounted pane) means the result is dropped — a slow
 * listing for an old folder can never overwrite the current view.
 *
 * Account pinning: the listing's `user` (resolved once server-side) is stored
 * as loadedUser and passed as as_user on EVERY later action from this pane,
 * so a saved-account change mid-dialog cannot retarget an in-flight pane
 * (report §4.7; the server enforces the same pin).
 */
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import type { BrowserEntry, BrowserError, ProbeInfo } from "../types/browser";
import { LOCAL_TARGET } from "../types/browser";
import * as api from "../lib/browser/api";
import { toBrowserError } from "../lib/browser/guards";
import * as paths from "../lib/browser/paths";
import { logger } from "../lib/logger";

export type SortKey = "name" | "size" | "mtime";

export interface PaneEndpoint {
  target: string;
  path: string;
  user: string | null;
}

/** A listing row: the ".." up-row or a wrapped entry (BrowserEntry.type is
 *  already "dir" | "file", so rows discriminate on rowKind). */
export type PaneRow =
  | { rowKind: "up"; name: string }
  | { rowKind: "entry"; entry: BrowserEntry };

export interface UseBrowserPaneOptions {
  initialTarget: string;
  initialPath?: string;
  /** Saved-account lookup, read at call time through a ref (never stale). */
  userFor: (host: string) => string | null;
  /** Transient status line (6 s auto-clear lives in TwoPaneView). */
  onNotice?: (msg: string, isError?: boolean) => void;
  /** Auto-load on mount (default true). */
  autoLoad?: boolean;
}

export function useBrowserPane(opts: UseBrowserPaneOptions) {
  const { initialTarget, initialPath = "", onNotice, autoLoad = true } = opts;

  const [target, setTarget] = useState(initialTarget);
  const [path, setPath] = useState(initialPath);
  // What the CURRENT listing was loaded from (the pin for later actions):
  const [loadedTarget, setLoadedTarget] = useState("");
  const [listingGeneration, setListingGeneration] = useState(0);
  const [loadedPath, setLoadedPath] = useState("");
  const [loadedUser, setLoadedUser] = useState<string | null>(null);
  // Proof is never a peer-global boolean: bind it to the displayed account.
  const [capability, setCapability] = useState<{
    target: string; user: string | null; generation: number; info: ProbeInfo;
  } | null>(null);
  const [home, setHome] = useState("");
  const [entries, setEntries] = useState<BrowserEntry[]>([]);
  const [skipped, setSkipped] = useState(0);
  const [truncated, setTruncated] = useState(false);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<BrowserError | null>(null);
  const [hidden, setHidden] = useState(false);
  const [{ key: sortKey, asc: sortAsc }, setSort] = useState<{ key: SortKey; asc: boolean }>({ key: "name", asc: true });
  const [filterText, setFilterText] = useState("");
  const [cursor, setCursor] = useState(0);
  const [marks, setMarks] = useState<ReadonlySet<string>>(new Set());
  const [selectAfterLoad, setSelectAfterLoadState] = useState<string | null>(null);
  // Ref mirror so load() (a stable callback) can read the pending name and
  // the rows effect can consume it after the DISPLAYED rows are computed.
  const selectAfterLoadRef = useRef<string | null>(null);
  const setSelectAfterLoad = useCallback((v: string | null) => {
    selectAfterLoadRef.current = v;
    setSelectAfterLoadState(v);
  }, []);
  const [pathEditing, setPathEditing] = useState(false);

  const reqSeq = useRef(0);
  const currentNavGen = useCallback(() => reqSeq.current, []);
  // Audit Bug #22: monotonic selection revision bumped on every mark or cursor
  // change so async copy/Replace completion never wipes newer user marks.
  const selectionRev = useRef(0);
  const currentSelectionRev = useCallback(() => selectionRev.current, []);
  const setCursorTracked = useCallback((next: number | ((prev: number) => number)) => {
    ++selectionRev.current;
    setCursor(next);
  }, []);
  const navigating = useRef(false);
  const backgroundBusy = useRef(false);
  const pendingRefresh = useRef<PaneEndpoint | null>(null);
  const drainRefresh = useRef<() => void>(() => {});
  const [failedRequest, setFailedRequest] = useState<PaneEndpoint | null>(null);
  const mounted = useRef(true);
  const userForRef = useRef(opts.userFor);
  useEffect(() => {
    userForRef.current = opts.userFor;
  }, [opts.userFor]);
  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);

  // Live refs for keyboard handlers that must not re-subscribe per state tick.
  // Updated in an effect (not during render) to stay StrictMode/concurrent-safe.
  const stateRef = useRef({ target, path, loadedTarget, loadedPath, loadedUser, home, error, listingGeneration, failedRequest });
  useEffect(() => {
    stateRef.current = { target, path, loadedTarget, loadedPath, loadedUser, home, error, listingGeneration, failedRequest };
  }, [target, path, loadedTarget, loadedPath, loadedUser, home, error, listingGeneration, failedRequest]);

  const currentListing = useCallback(() => {
    const s = stateRef.current;
    return !navigating.current && !s.error && !!s.loadedTarget &&
      s.target === s.loadedTarget && s.path === s.loadedPath &&
      s.listingGeneration === reqSeq.current;
  }, []);

  const load = useCallback(
    async (nextTarget?: string, nextPath?: string, userOverride?: string | null) => {
      const t = nextTarget ?? stateRef.current.target;
      // "" means home: the server resolves it (realpath(".") for remotes).
      const p = nextPath ?? stateRef.current.path;
      const seq = ++reqSeq.current;
      navigating.current = true;
      const asUser = t === LOCAL_TARGET ? null
        : userOverride === undefined ? userForRef.current(t) : userOverride || null;
      setLoading(true);
      try {
        const listing = await api.browserLs(t, p, asUser);
        if (!mounted.current || seq !== reqSeq.current) return; // stale
        const normPath = t === LOCAL_TARGET ? paths.normalizeWindowsDrivePath(listing.path) : listing.path;
        const normHome = t === LOCAL_TARGET ? paths.normalizeWindowsDrivePath(listing.home) : listing.home;
        setTarget(t);
        setPath(normPath);
        setLoadedTarget(t);
        setListingGeneration(seq);
        setLoadedPath(normPath);
        setLoadedUser(listing.user === "" ? null : listing.user);
        setHome(normHome);
        setEntries(listing.entries);
        setSkipped(listing.skipped);
        setTruncated(listing.truncated === true);
        setError(null);
        setFailedRequest(null);
        ++selectionRev.current;
        setMarks(new Set());
        // Cursor placement for a pending selectAfterLoad (goUp selects the
        // folder we came from; mkdir/rename select the new name) happens in
        // the rows effect below — it must index the DISPLAYED rows (sorted,
        // hidden-filtered, up-row included), not the raw server order.
        if (!selectAfterLoadRef.current) setCursor(0);
      } catch (e) {
        if (!mounted.current || seq !== reqSeq.current) return; // stale
        const err = toBrowserError(e);
        setTarget(t);
        setError(err);
        setFailedRequest({ target: t, path: p, user: asUser });
        logger.debug("useBrowserPane", `load ${t}:${p || "~"} failed:`, err.message);
      } finally {
        if (mounted.current && seq === reqSeq.current) {
          navigating.current = false;
          setLoading(false);
        }
      }
    },
    [],
  );

  useEffect(() => {
    if (autoLoad) void load(initialTarget, initialPath);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // Probe only after a successful, stable listing resolved the account. A
  // new load invalidates pending replies immediately (before effect cleanup).
  useEffect(() => {
    if (loading || error || !loadedTarget || target !== loadedTarget || target === LOCAL_TARGET) return;
    const seq = listingGeneration;
    let cancelled = false;
    void api.browserProbe(loadedTarget, loadedUser).then((info) => {
      if (cancelled || !mounted.current || seq !== reqSeq.current) return;
      if (!info || (info.user || null) !== loadedUser) return;
      setCapability({ target: loadedTarget, user: loadedUser, generation: seq, info });
    }).catch((e) => {
      // Probe/compile failures must not turn a readable pane into an error.
      logger.debug("useBrowserPane", "write capability unavailable:", toBrowserError(e).message);
    });
    return () => { cancelled = true; };
  }, [loading, error, target, loadedTarget, loadedUser, listingGeneration]);

  const probe = !loading && !error && capability?.target === target &&
    target === loadedTarget && capability.user === loadedUser &&
    capability.generation === listingGeneration ? capability.info : null;
  // Classification can stay fail-closed during a same-host reload/account
  // switch; unlike proof, a known Windows endpoint never grants write access.
  const probeFlavor = capability?.target === target ? capability.info.flavor : undefined;

  const refresh = useCallback(() => {
    const { loadedTarget, loadedPath, failedRequest } = stateRef.current;
    if (failedRequest) return load(failedRequest.target, failedRequest.path, failedRequest.user);
    return load(loadedTarget || target, loadedPath || path);
  }, [load, target, path]);

  const goUp = useCallback(() => {
    const { loadedPath, loadedTarget } = stateRef.current;
    if (!currentListing() || paths.isRoot(loadedPath) || error) return;
    setSelectAfterLoad(paths.baseName(loadedPath));
    void load(loadedTarget, paths.parentOf(loadedPath));
  }, [error, load, currentListing]);

  const goHome = useCallback(() => {
    void load(stateRef.current.target, stateRef.current.home || "");
  }, [load]);

  const openEntry = useCallback(
    (entry: BrowserEntry) => {
      if (!currentListing()) return;
      const base = stateRef.current.loadedPath || "/";
      if (entry.type === "dir") {
        setSelectAfterLoad(null);
        void load(stateRef.current.loadedTarget, paths.join(base, entry.name));
      } else {
        // File: open with the default app (remote downloads to cache first).
        void api
          .browserOpen(stateRef.current.loadedTarget, paths.join(base, entry.name), stateRef.current.loadedUser)
          .catch((e) => {
            const err = toBrowserError(e);
            onNotice?.(err.message, true);
          });
      }
    },
    [load, onNotice, currentListing],
  );

  const activateRow = useCallback(
    (row: PaneRow) => {
      if (row.rowKind === "up") goUp();
      else openEntry(row.entry);
    },
    [goUp, openEntry],
  );

  // ---- rows: hidden filter, text filter, sort, up-row ----
  const rows = useMemo<PaneRow[]>(() => {
    let list = entries;
    if (!hidden) list = list.filter((e) => !e.name.startsWith("."));
    if (filterText !== "") {
      const f = filterText.toLowerCase();
      list = list.filter((e) => e.name.toLowerCase().includes(f));
    }
    const sorted = [...list].sort((a, b) => {
      // Folders first, always (plugin behavior).
      if (a.type !== b.type) return a.type === "dir" ? -1 : 1;
      let c = 0;
      if (sortKey === "name") c = a.name.localeCompare(b.name, undefined, { numeric: true });
      else if (sortKey === "size") c = a.size - b.size;
      else c = a.mtime - b.mtime;
      return sortAsc ? c : -c;
    });
    const out: PaneRow[] = sorted.map((e) => ({ rowKind: "entry" as const, entry: e }));
    const atRoot = paths.isRoot(loadedPath || path);
    if (!atRoot) out.unshift({ rowKind: "up" as const, name: ".." });
    return out;
  }, [entries, hidden, filterText, sortKey, sortAsc, loadedPath, path]);

  // Only visible names may participate in an operation, including the render
  // before the pruning effect commits. Removed marks never reappear later.
  const visibleNames = useMemo(() => new Set(rows.flatMap((row) =>
    row.rowKind === "entry" ? [row.entry.name] : [],
  )), [rows]);
  const visibleMarks = useMemo(() => new Set([...marks].filter((name) => visibleNames.has(name))), [marks, visibleNames]);
  useEffect(() => {
    setMarks((prev) => {
      const next = new Set([...prev].filter((name) => visibleNames.has(name)));
      return next.size === prev.size ? prev : next;
    });
  }, [visibleNames]);

  // Clamp the cursor when rows shrink (filter/sort/load).
  useEffect(() => {
    setCursor((c) => Math.min(c, Math.max(0, rows.length - 1)));
  }, [rows.length]);

  // Consume a pending selectAfterLoad against the DISPLAYED rows.
  useEffect(() => {
    const want = selectAfterLoadRef.current;
    if (want == null) return;
    const idx = rows.findIndex(
      (r) => (r.rowKind === "entry" ? r.entry.name : r.name) === want,
    );
    if (idx >= 0) setCursor(idx);
    selectAfterLoadRef.current = null;
    setSelectAfterLoadState(null);
  }, [rows]);

  // ---- selection: marks-else-cursor (FilePane.qml:318-331) ----
  const cursorRow = rows.length > 0 ? rows[Math.min(cursor, rows.length - 1)] : null;
  const cursorNameRef = useRef<string | null>(null);
  useEffect(() => {
    cursorNameRef.current = cursorRow
      ? cursorRow.rowKind === "entry" ? cursorRow.entry.name : cursorRow.name
      : null;
  }, [cursorRow]);

  // A completion refresh never participates in the foreground request sequence.
  // Defer while navigating, then require the exact displayed account and folder.
  const runBackgroundRefresh = useCallback(() => {
    if (!mounted.current || navigating.current || backgroundBusy.current) return;
    // The foreground promise may settle before React commits its listing.
    if (!stateRef.current.error && stateRef.current.listingGeneration !== reqSeq.current) return;
    const endpoint = pendingRefresh.current;
    if (!endpoint) return;
    pendingRefresh.current = null;
    const matches = () => {
      const s = stateRef.current;
      return currentListing() && s.loadedTarget === endpoint.target &&
        s.loadedPath === endpoint.path && (s.loadedUser ?? null) === (endpoint.user ?? null);
    };
    if (!matches()) return;
    const navGen = reqSeq.current;
    backgroundBusy.current = true;
    void api.browserLs(endpoint.target, endpoint.path, endpoint.user).then((listing) => {
      if (!mounted.current || navGen !== reqSeq.current || !matches()) return;
      if (listing.path !== endpoint.path || (listing.user || null) !== endpoint.user) return;
      const surviving = new Set(listing.entries.map((entry) => entry.name));
      setMarks((prev) => new Set([...prev].filter((name) => surviving.has(name))));
      setSelectAfterLoad(cursorNameRef.current);
      setEntries(listing.entries);
      setSkipped(listing.skipped);
      setTruncated(listing.truncated === true);
      setHome(listing.home);
    }).catch((e) => {
      if (mounted.current && navGen === reqSeq.current && matches()) {
        onNotice?.(`Couldn't refresh folder: ${toBrowserError(e).message}`, true);
      }
    }).finally(() => {
      backgroundBusy.current = false;
      drainRefresh.current();
    });
  }, [currentListing, onNotice, setSelectAfterLoad]);

  useEffect(() => {
    drainRefresh.current = runBackgroundRefresh;
    runBackgroundRefresh();
  }, [runBackgroundRefresh, loading, target, path, loadedTarget, loadedPath, loadedUser, error, listingGeneration]);

  const refreshBackground = useCallback((endpoint: PaneEndpoint) => {
    pendingRefresh.current = endpoint;
    drainRefresh.current();
  }, []);
  const selection = useMemo<string[]>(() => {
    if (visibleMarks.size > 0) return Array.from(visibleMarks);
    if (cursorRow && cursorRow.rowKind === "entry") return [cursorRow.entry.name];
    return [];
  }, [visibleMarks, cursorRow]);

  const toggleMark = useCallback(
    (name: string) => {
      ++selectionRev.current;
      setMarks((prev) => {
        const next = new Set(prev);
        if (next.has(name)) next.delete(name);
        else next.add(name);
        return next;
      });
    },
    [],
  );

  const toggleMarkAtCursor = useCallback(
    (advance: boolean) => {
      const row = rows[cursor];
      if (row && row.rowKind === "entry") toggleMark(row.entry.name);
      if (advance) setCursorTracked((c) => Math.min(c + 1, Math.max(0, rows.length - 1)));
    },
    [rows, cursor, toggleMark, setCursorTracked],
  );

  const markAll = useCallback(() => {
    ++selectionRev.current;
    setMarks(
      new Set(
        rows
          .filter((r): r is Extract<PaneRow, { rowKind: "entry" }> => r.rowKind === "entry")
          .map((r) => r.entry.name),
      ),
    );
  }, [rows]);

  const clearMarks = useCallback(() => {
    ++selectionRev.current;
    setMarks(new Set());
  }, []);

  const moveCursor = useCallback(
    (delta: number) => {
      setCursorTracked((c) => Math.max(0, Math.min(c + delta, rows.length - 1)));
    },
    [rows.length, setCursorTracked],
  );

  const cycleSort = useCallback(() => {
    setSort(({ key, asc }) => key === "name" ? { key: "size", asc }
      : key === "size" ? { key: "mtime", asc } : { key: "name", asc: !asc });
  }, []);

  /** Pane is blocked (FilePane.qml:64): fatal error kinds or a target the
   *  current listing never loaded — actions other than retry/machine-switch
   *  are refused until reload succeeds. */
  const blocked =
    error !== null &&
    ((error.kind === "auth" ||
      error.kind === "unreachable" ||
      error.kind === "hostkey" ||
      error.kind === "account") ||
      loadedTarget !== target);

  /** Switch the pane's machine (MachinePicker / "=" mirror uses load()). */
  const setPaneTarget = useCallback(
    (t: string, p?: string) => {
      setTarget(t);
      void load(t, p ?? "");
    },
    [load],
  );

  /** Absolute path of a row name within the loaded listing. */
  const fullPath = useCallback(
    (name: string): string => paths.join(loadedPath || "/", name),
    [loadedPath],
  );

  const toggleHidden = useCallback(() => setHidden((h) => !h), []);

  return useMemo(() => ({
    // state
    target,
    path,
    loadedPath,
    loadedTarget,
    loadedUser,
    listingGeneration,
    failedRequest,
    probe,
    probeFlavor,
    home,
    rows,
    skipped,
    truncated,
    loading,
    error,
    blocked,
    hidden,
    sortKey,
    sortAsc,
    filterText,
    cursor,
    cursorRow,
    marks: visibleMarks,
    selection,
    selectAfterLoad,
    pathEditing,
    isLocal: target === LOCAL_TARGET,
    // actions
    load,
    currentNavGen,
    currentSelectionRev,
    currentListing,
    refresh,
    refreshBackground,
    goUp,
    goHome,
    openEntry,
    activateRow,
    setCursor: setCursorTracked,
    moveCursor,
    toggleMark,
    toggleMarkAtCursor,
    markAll,
    clearMarks,
    setHidden: toggleHidden,
    cycleSort,
    setFilterText,
    setSelectAfterLoad,
    setPathEditing,
    setPaneTarget,
    fullPath,
    paths,
  }), [
    target, path, loadedPath, loadedTarget, loadedUser, listingGeneration,
    failedRequest, probe, probeFlavor, home, rows, skipped, truncated,
    loading, error, blocked, hidden, sortKey, sortAsc, filterText, cursor,
    cursorRow, visibleMarks, selection, selectAfterLoad, pathEditing,
    load, currentNavGen, currentSelectionRev, currentListing, refresh, refreshBackground, goUp,
    goHome, openEntry, activateRow, setCursorTracked, moveCursor, toggleMark,
    toggleMarkAtCursor, markAll, clearMarks, toggleHidden, cycleSort,
    setSelectAfterLoad, setPaneTarget, fullPath,
  ]);
}

export type BrowserPane = ReturnType<typeof useBrowserPane>;
