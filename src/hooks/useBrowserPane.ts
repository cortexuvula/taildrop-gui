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
  const [probeGen, setProbeGen] = useState(0);
  const [probing, setProbing] = useState(false);
  const probeSeq = useRef(0);
  const settledProbeGen = useRef(0);
  const lastProbedIdentity = useRef<{ target: string; user: string | null } | null>(null);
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
  // Scoped pending selection: `seq: null` is armed for the next load(); once
  // load() starts it binds to that load's `seq` so in-flight sort/filter/hidden
  // changes never consume it early and errors/newer loads clear it cleanly.
  const selectAfterLoadRef = useRef<{ seq: number | null; name: string } | null>(null);
  const setSelectAfterLoad = useCallback((v: string | null) => {
    selectAfterLoadRef.current = v == null ? null : { seq: null, name: v };
    setSelectAfterLoadState(v);
  }, []);
  const [bgRefreshGen, setBgRefreshGen] = useState(0);
  const bgRefreshSeq = useRef(0);
  const pendingBgCursorRef = useRef<{ gen: number; name: string } | null>(null);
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
  const pendingRefreshes = useRef<Map<string, PaneEndpoint>>(new Map());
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
    async (
      nextTarget?: string,
      nextPath?: string,
      userOverride?: string | null,
      loadOpts?: { forceProbe?: boolean },
    ) => {
      const t = nextTarget ?? stateRef.current.target;
      // "" means home: the server resolves it (realpath(".") for remotes).
      const p = nextPath ?? stateRef.current.path;
      const seq = ++reqSeq.current;
      navigating.current = true;
      pendingBgCursorRef.current = null;
      // Bind an armed selectAfterLoad to this exact load sequence; clear any
      // leftover pending selection from an earlier superseded/failed load.
      if (selectAfterLoadRef.current && selectAfterLoadRef.current.seq === null) {
        selectAfterLoadRef.current = { seq, name: selectAfterLoadRef.current.name };
      } else if (selectAfterLoadRef.current) {
        selectAfterLoadRef.current = null;
        setSelectAfterLoadState(null);
      }
      if (t !== lastProbedIdentity.current?.target) {
        lastProbedIdentity.current = null;
      }
      const asUser = t === LOCAL_TARGET ? null
        : userOverride === undefined ? userForRef.current(t) : userOverride || null;
      setLoading(true);
      try {
        const listing = await api.browserLs(t, p, asUser);
        if (!mounted.current || seq !== reqSeq.current) return; // stale
        const normPath = t === LOCAL_TARGET ? paths.normalizeWindowsDrivePath(listing.path) : listing.path;
        const normHome = t === LOCAL_TARGET ? paths.normalizeWindowsDrivePath(listing.home) : listing.home;
        const resolvedUser = listing.user === "" ? null : listing.user;
        const hadError = stateRef.current.error !== null;
        const identityChanged =
          !lastProbedIdentity.current ||
          lastProbedIdentity.current.target !== t ||
          lastProbedIdentity.current.user !== resolvedUser;
        if (t === LOCAL_TARGET) {
          lastProbedIdentity.current = null;
          const nextProbeGen = ++probeSeq.current;
          settledProbeGen.current = nextProbeGen;
          setProbeGen(nextProbeGen);
          setCapability(null);
          setProbing(false);
        } else if (identityChanged || hadError || loadOpts?.forceProbe) {
          lastProbedIdentity.current = { target: t, user: resolvedUser };
          const nextProbeGen = ++probeSeq.current;
          setProbeGen(nextProbeGen);
          setProbing(true);
        }
        setTarget(t);
        setPath(normPath);
        setLoadedTarget(t);
        setListingGeneration(seq);
        setLoadedPath(normPath);
        setLoadedUser(resolvedUser);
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
        if (selectAfterLoadRef.current?.seq !== seq) setCursor(0);
      } catch (e) {
        if (!mounted.current || seq !== reqSeq.current) return; // stale
        const err = toBrowserError(e);
        if (selectAfterLoadRef.current?.seq === seq) {
          selectAfterLoadRef.current = null;
          setSelectAfterLoadState(null);
        }
        lastProbedIdentity.current = null;
        setProbing(false);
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

  // Probe only when (loadedTarget, loadedUser) changes, after error recovery,
  // or on explicit refresh() — never on every subfolder cd/goUp.
  useEffect(() => {
    if (loading || error || !loadedTarget || target !== loadedTarget || target === LOCAL_TARGET) return;
    if (settledProbeGen.current === probeGen) {
      setProbing(false);
      return;
    }
    const gen = probeGen;
    let cancelled = false;
    setProbing(true);
    void api.browserProbe(loadedTarget, loadedUser).then((info) => {
      if (cancelled || !mounted.current || gen !== probeSeq.current) return;
      settledProbeGen.current = gen;
      if (info && (info.user || null) === loadedUser) {
        setCapability({ target: loadedTarget, user: loadedUser, generation: gen, info });
      }
      setProbing(false);
    }).catch((e) => {
      if (cancelled || !mounted.current || gen !== probeSeq.current) return;
      settledProbeGen.current = gen;
      setProbing(false);
      // Probe/compile failures must not turn a readable pane into an error.
      logger.debug("useBrowserPane", "write capability unavailable:", toBrowserError(e).message);
    });
    return () => { cancelled = true; };
  }, [loading, error, target, loadedTarget, loadedUser, probeGen]);

  const probe = !loading && !error && capability?.target === target &&
    target === loadedTarget && capability.user === loadedUser &&
    capability.generation === probeGen ? capability.info : null;
  // Classification can stay fail-closed during a same-host reload/account
  // switch; unlike proof, a known Windows endpoint never grants write access.
  const probeFlavor = capability?.target === target ? capability.info.flavor : undefined;

  const refresh = useCallback(() => {
    const { loadedTarget, loadedPath, failedRequest } = stateRef.current;
    if (failedRequest) return load(failedRequest.target, failedRequest.path, undefined, { forceProbe: true });
    return load(loadedTarget || target, loadedPath || path, undefined, { forceProbe: true });
  }, [load, target, path]);

  const goUp = useCallback(() => {
    const { loadedPath, loadedTarget } = stateRef.current;
    if (!currentListing() || paths.isRoot(loadedPath) || error) return;
    setSelectAfterLoad(paths.baseName(loadedPath));
    void load(loadedTarget, paths.parentOf(loadedPath));
  }, [error, load, currentListing, setSelectAfterLoad]);

  const goHome = useCallback(() => {
    void load(stateRef.current.target, "");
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

  // Consume a pending selectAfterLoad ONLY when its bound load generation has
  // committed to the DISPLAYED rows (so in-flight sort/filter/hidden changes
  // never eat it prematurely).
  useEffect(() => {
    const pending = selectAfterLoadRef.current;
    if (!pending || pending.seq === null || pending.seq !== listingGeneration) return;
    const idx = rows.findIndex(
      (r) => (r.rowKind === "entry" ? r.entry.name : r.name) === pending.name,
    );
    setCursor(idx >= 0 ? idx : 0);
    selectAfterLoadRef.current = null;
    setSelectAfterLoadState(null);
  }, [rows, listingGeneration]);

  // Restore cursor row after a background refresh without touching selectAfterLoad.
  useEffect(() => {
    const pending = pendingBgCursorRef.current;
    if (!pending || pending.gen !== bgRefreshGen) return;
    const idx = rows.findIndex(
      (r) => (r.rowKind === "entry" ? r.entry.name : r.name) === pending.name,
    );
    if (idx >= 0) setCursor(idx);
    pendingBgCursorRef.current = null;
  }, [rows, bgRefreshGen]);

  // ---- selection: marks-else-cursor (FilePane.qml:318-331) ----
  const cursorRow = rows.length > 0 ? rows[Math.min(cursor, rows.length - 1)] : null;
  const cursorNameRef = useRef<string | null>(null);
  useEffect(() => {
    cursorNameRef.current = cursorRow
      ? cursorRow.rowKind === "entry" ? cursorRow.entry.name : cursorRow.name
      : null;
  }, [cursorRow]);

  const endpointMatchesState = useCallback((endpoint: PaneEndpoint) => {
    const s = stateRef.current;
    return currentListing() && s.loadedTarget === endpoint.target &&
      s.loadedPath === endpoint.path && (s.loadedUser ?? null) === (endpoint.user ?? null);
  }, [currentListing]);

  // A completion refresh never participates in the foreground request sequence.
  // Defer while navigating, then require the exact displayed account and folder.
  const runBackgroundRefresh = useCallback(() => {
    if (!mounted.current || navigating.current || backgroundBusy.current) return;
    // The foreground promise may settle before React commits its listing.
    if (!stateRef.current.error && stateRef.current.listingGeneration !== reqSeq.current) return;
    if (pendingRefreshes.current.size === 0) return;
    let endpoint: PaneEndpoint | null = null;
    for (const candidate of pendingRefreshes.current.values()) {
      if (endpointMatchesState(candidate)) {
        endpoint = candidate;
        break;
      }
    }
    // Navigation has settled, so non-matching queued endpoints belong to other
    // folders/panes and can be cleared safely.
    pendingRefreshes.current.clear();
    if (!endpoint) return;
    const navGen = reqSeq.current;
    backgroundBusy.current = true;
    void api.browserLs(endpoint.target, endpoint.path, endpoint.user).then((listing) => {
      if (!mounted.current || navGen !== reqSeq.current || !endpointMatchesState(endpoint)) return;
      const normPath = endpoint.target === LOCAL_TARGET ? paths.normalizeWindowsDrivePath(listing.path) : listing.path;
      const normHome = endpoint.target === LOCAL_TARGET ? paths.normalizeWindowsDrivePath(listing.home) : listing.home;
      if (normPath !== endpoint.path || (listing.user || null) !== endpoint.user) return;
      const surviving = new Set(listing.entries.map((entry) => entry.name));
      setMarks((prev) => new Set([...prev].filter((name) => surviving.has(name))));
      if (cursorNameRef.current != null) {
        const nextBgGen = ++bgRefreshSeq.current;
        pendingBgCursorRef.current = { gen: nextBgGen, name: cursorNameRef.current };
        setBgRefreshGen(nextBgGen);
      }
      setEntries(listing.entries);
      setSkipped(listing.skipped);
      setTruncated(listing.truncated === true);
      setHome(normHome);
    }).catch((e) => {
      if (mounted.current && navGen === reqSeq.current && endpointMatchesState(endpoint)) {
        onNotice?.(`Couldn't refresh folder: ${toBrowserError(e).message}`, true);
      }
    }).finally(() => {
      backgroundBusy.current = false;
      drainRefresh.current();
    });
  }, [endpointMatchesState, onNotice]);

  useEffect(() => {
    drainRefresh.current = runBackgroundRefresh;
    runBackgroundRefresh();
  }, [runBackgroundRefresh, loading, target, path, loadedTarget, loadedPath, loadedUser, error, listingGeneration]);

  const refreshBackground = useCallback((endpoint: PaneEndpoint) => {
    // Ignore non-matching endpoints once navigation has settled so broadcast
    // updates for the opposite pane never clobber a queued refresh here.
    const settled = !navigating.current &&
      (stateRef.current.error !== null || stateRef.current.listingGeneration === reqSeq.current);
    if (settled && !endpointMatchesState(endpoint)) return;
    const key = `${endpoint.target}\0${endpoint.user ?? ""}\0${endpoint.path}`;
    pendingRefreshes.current.set(key, endpoint);
    drainRefresh.current();
  }, [endpointMatchesState]);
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
    probing,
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
    failedRequest, probe, probeFlavor, probing, home, rows, skipped, truncated,
    loading, error, blocked, hidden, sortKey, sortAsc, filterText, cursor,
    cursorRow, visibleMarks, selection, selectAfterLoad, pathEditing,
    load, currentNavGen, currentSelectionRev, currentListing, refresh, refreshBackground, goUp,
    goHome, openEntry, activateRow, setCursorTracked, moveCursor, toggleMark,
    toggleMarkAtCursor, markAll, clearMarks, toggleHidden, cycleSort,
    setSelectAfterLoad, setPaneTarget, fullPath,
  ]);
}

export type BrowserPane = Omit<ReturnType<typeof useBrowserPane>, "probing"> & {
  probing?: boolean;
};
