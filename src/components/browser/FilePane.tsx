/**
 * One file pane: MachinePicker + path bar (Ctrl+L, ~ expansion) + listing
 * with responsive column drop (FilePane.qml:67-71 — narrow panes drop the
 * date first, then the size) + footer counts + error pane with kind-specific
 * recovery (FilePane.qml:732-808: auth/account → Change user, all → Retry).
 *
 * Remote-supplied names render ONLY as React text children — the plugin's
 * PlainText rule (no rich-text interpretation of file names).
 *
 * Windows peers remain browse + pull only until this pane's host/account
 * has proven agent capability. The server independently revalidates writes.
 */
import { memo, useEffect, useId, useLayoutEffect, useMemo, useRef, useState } from "react";
import type { BrowserPeer, BrowserError } from "../../types/browser";
import type { BrowserPane, PaneEndpoint, PaneRow } from "../../hooks/useBrowserPane";
import { MachinePicker } from "./MachinePicker";
import { expandHome } from "../../lib/browser/paths";
import { formatSize } from "../../lib/format";

/** Fixed row height (px) for virtualized large directory listings (Holistic #23). */
export const PANE_ROW_HEIGHT = 28;
const VIRTUALIZE_THRESHOLD = 100;
const VIRTUAL_OVERSCAN = 12;
const DEFAULT_VIEWPORT_HEIGHT = 560;

// Module-level formatters reused across all rows (Holistic #23).
const DATE_FMT_SAME_YEAR = new Intl.DateTimeFormat(undefined, {
  month: "short",
  day: "numeric",
});
const DATE_FMT_OTHER_YEAR = new Intl.DateTimeFormat(undefined, {
  month: "short",
  day: "numeric",
  year: "numeric",
});

export interface FilePaneProps {
  paneId: "left" | "right";
  viewHidden?: boolean;
  pane: BrowserPane;
  machines: BrowserPeer[];
  active: boolean;
  /** Shared with keyboard, copy, and confirmation gates in TwoPaneView. */
  writable: boolean;
  userFor: (host: string) => string | null;
  onFocusPane: () => void;
  onPickMachine: (host: string) => void;
  onChangeUser: (host: string) => void;
  onMkdir: () => void;
  onRename: () => void;
  onDelete: () => void;
  /** Inline filter input (the "/" key) — filters rows by substring. */
  filterOpen: boolean;
  onFilterClose: () => void;
}

function formatDate(mtimeSecs: number, currentYear: number): string {
  if (!Number.isFinite(mtimeSecs) || mtimeSecs <= 0) return "";
  const d = new Date(mtimeSecs * 1000);
  if (!Number.isFinite(d.getTime())) return "";
  return d.getFullYear() === currentYear
    ? DATE_FMT_SAME_YEAR.format(d)
    : DATE_FMT_OTHER_YEAR.format(d);
}

function rowGlyph(row: PaneRow): string {
  if (row.rowKind === "up") return "↑";
  if (row.entry.link) return "🔗";
  return row.entry.type === "dir" ? "🗀" : "🗎";
}

function FilePaneImpl({
  paneId,
  viewHidden,
  pane,
  machines,
  active,
  writable,
  userFor,
  onFocusPane,
  onPickMachine,
  onChangeUser,
  onMkdir,
  onRename,
  onDelete,
  filterOpen,
  onFilterClose,
}: FilePaneProps) {
  const paneRef = useRef<HTMLElement>(null);
  const listRef = useRef<HTMLDivElement>(null);
  const optionId = useId();
  const pathInputRef = useRef<HTMLInputElement>(null);
  const [pathDraft, setPathDraft] = useState("");
  const [scrollTop, setScrollTop] = useState(0);
  const [viewportHeight, setViewportHeight] = useState(DEFAULT_VIEWPORT_HEIGHT);

  const hasCurrentListing = pane.target === pane.loadedTarget && !pane.error;
  const effectiveHome = hasCurrentListing ? pane.home : "";
  const displayedPath = hasCurrentListing
    ? (pane.loadedPath || "/")
    : pane.failedRequest?.target === pane.target
      ? (pane.failedRequest.path || "~")
      : pane.loadedTarget === "" && pane.path
        ? pane.path
        : "~";

  // Live error-pane UI fix: never show write-capability warning banner or
  // read-only indicator when loading, probing, or showing an error.
  const writesBlocked = !writable && pane.target !== "local" && !pane.loading && !pane.probing && !pane.error;
  const totalRows = pane.rows.length;
  const virtualized = totalRows > VIRTUALIZE_THRESHOLD;
  const activeCursor = totalRows > 0 ? Math.min(pane.cursor, totalRows - 1) : 0;

  // Measure the list viewport for virtualized rendering.
  useEffect(() => {
    const el = listRef.current;
    if (!el) return;
    const sync = () => {
      if (el.clientHeight > 0) setViewportHeight(el.clientHeight);
    };
    sync();
    if (typeof ResizeObserver === "undefined") return;
    const ro = new ResizeObserver(sync);
    ro.observe(el);
    return () => ro.disconnect();
  }, [pane.error]);

  // Reset scroll offset when navigating to a different folder/target.
  useEffect(() => {
    const el = listRef.current;
    if (el) el.scrollTop = 0;
    setScrollTop(0);
  }, [pane.loadedTarget, pane.loadedPath, pane.filterText]);

  // Keep the cursor row visible (virtualized scroll math or native scrollIntoView).
  useEffect(() => {
    const el = listRef.current;
    if (!el || totalRows === 0) return;
    if (virtualized) {
      const vh = el.clientHeight > 0 ? el.clientHeight : viewportHeight;
      const top = activeCursor * PANE_ROW_HEIGHT;
      const bottom = top + PANE_ROW_HEIGHT;
      let nextTop = el.scrollTop;
      if (top < nextTop) nextTop = top;
      else if (bottom > nextTop + vh) nextTop = Math.max(0, bottom - vh);
      if (nextTop !== el.scrollTop) {
        el.scrollTop = nextTop;
        setScrollTop(nextTop);
      }
      return;
    }
    const rowEl = el.querySelector<HTMLElement>(`[data-index="${activeCursor}"]`);
    rowEl?.scrollIntoView?.({ block: "nearest" });
  }, [activeCursor, totalRows, virtualized, viewportHeight]);

  // Keep keyboard focus inside the active pane when entering/leaving ErrorPane
  // synchronously on DOM commit so focus never drops transiently to document.body.
  const prevHadError = useRef(Boolean(pane.error));
  useLayoutEffect(() => {
    const hasError = Boolean(pane.error);
    const transitioned = prevHadError.current !== hasError;
    prevHadError.current = hasError;
    if (!transitioned || viewHidden) return;
    const ae = document.activeElement;
    const focusLost = !ae || ae === document.body || ae === document.documentElement;
    const focusInThisPane = !!(ae && paneRef.current?.contains(ae));
    if (!active && !focusInThisPane) return;
    if (!focusLost && !focusInThisPane) return;
    if (hasError) {
      paneRef.current?.focus();
    } else {
      listRef.current?.focus();
    }
  }, [pane.error, active, viewHidden]);

  // Seed pathDraft and focus/select ONLY on pathEditing false -> true so an
  // earlier in-flight load() resolving never overwrites user typing.
  const prevPathEditing = useRef(false);
  useEffect(() => {
    const started = pane.pathEditing && !prevPathEditing.current;
    prevPathEditing.current = pane.pathEditing;
    if (started) {
      setPathDraft(displayedPath);
      pathInputRef.current?.focus();
      pathInputRef.current?.select();
    }
  }, [pane.pathEditing, displayedPath]);

  const commitPathEdit = () => {
    const expanded = expandHome(pathDraft, effectiveHome);
    pane.setPathEditing(false);
    (listRef.current ?? paneRef.current)?.focus();
    void pane.load(undefined, expanded);
  };

  const entryCount = useMemo(
    () => pane.rows.reduce((acc, r) => acc + (r.rowKind === "entry" ? 1 : 0), 0),
    [pane.rows],
  );
  const currentYear = new Date().getFullYear();
  const renderedIndices = useMemo(() => {
    if (!virtualized) {
      return null;
    }
    const visibleCount = Math.max(1, Math.ceil((viewportHeight || DEFAULT_VIEWPORT_HEIGHT) / PANE_ROW_HEIGHT));
    const start = Math.max(0, Math.floor(scrollTop / PANE_ROW_HEIGHT) - VIRTUAL_OVERSCAN);
    const end = Math.min(totalRows, Math.floor(scrollTop / PANE_ROW_HEIGHT) + visibleCount + VIRTUAL_OVERSCAN);
    const indices: number[] = [];
    if (activeCursor < start) indices.push(activeCursor);
    for (let i = start; i < end; i++) indices.push(i);
    if (activeCursor >= end && activeCursor < totalRows) indices.push(activeCursor);
    return indices;
  }, [virtualized, viewportHeight, scrollTop, totalRows, activeCursor]);
  const failed = pane.failedRequest;
  const failedTarget = failed?.target ?? pane.target;

  const renderRow = (row: PaneRow, i: number, positioned: boolean) => {
    const isEntry = row.rowKind === "entry";
    const name = isEntry ? row.entry.name : row.name;
    const marked = isEntry && pane.marks.has(name);
    return (
      <div
        key={`${isEntry ? "e" : "u"}-${name}`}
        className={`pane-row ${i === pane.cursor ? "cursor" : ""} ${marked ? "marked" : ""}`}
        role="option"
        id={`${optionId}-${i}`}
        aria-selected={marked || (i === pane.cursor && pane.marks.size === 0)}
        aria-setsize={totalRows}
        aria-posinset={i + 1}
        data-index={i}
        data-name={name}
        data-kind={isEntry ? row.entry.type : "up"}
        style={positioned ? {
          position: "absolute",
          top: i * PANE_ROW_HEIGHT,
          left: 0,
          right: 0,
          height: PANE_ROW_HEIGHT,
        } : undefined}
        onClick={(e) => {
          onFocusPane();
          listRef.current?.focus();
          if (e.detail === 2) {
            pane.activateRow(row); // double click activates
          } else if (marked) {
            pane.toggleMark(name); // click on a marked row unmarks
            pane.setCursor(i);
          } else {
            pane.setCursor(i);
          }
        }}
      >
        <span className="col-glyph" aria-hidden="true">
          {rowGlyph(row)}
        </span>
        <span className="col-name">{name}</span>
        {isEntry && row.entry.type === "file" && (
          <span className="col-size">{formatSize(row.entry.size)}</span>
        )}
        {isEntry && <span className="col-time">{formatDate(row.entry.mtime, currentYear)}</span>}
      </div>
    );
  };

  return (
    <section
      ref={paneRef}
      className={`file-pane ${active ? "active" : ""}`}
      data-testid={`pane-${paneId}`}
      data-active={active}
      data-pane-id={paneId}
      tabIndex={-1}
      onMouseDown={onFocusPane}
      onFocus={onFocusPane}
      aria-label={`File pane ${paneId}`}
    >
      <header className="pane-header">
        <MachinePicker
          paneId={paneId}
          viewHidden={viewHidden}
          machines={machines}
          target={pane.target}
          userFor={userFor}
          onPick={onPickMachine}
          onChangeUser={onChangeUser}
        />
        {pane.pathEditing ? (
          <input
            ref={pathInputRef}
            className="path-input"
            type="text"
            value={pathDraft}
            aria-label="Folder path"
            onChange={(e) => setPathDraft(e.target.value)}
            onKeyDown={(e) => {
              e.stopPropagation(); // pane router must not see edit keys
              if (e.key === "Enter") {
                e.preventDefault();
                commitPathEdit();
              } else if (e.key === "Escape") {
                e.preventDefault();
                pane.setPathEditing(false);
                (listRef.current ?? paneRef.current)?.focus();
              }
            }}
            onBlur={() => pane.setPathEditing(false)}
          />
        ) : (
          <button
            type="button"
            className="path-display"
            title={`${displayedPath} — Ctrl+L to edit`}
            onClick={() => {
              onFocusPane();
              pane.setPathEditing(true);
            }}
          >
            <bdi dir="ltr">{displayedPath}</bdi>
          </button>
        )}
        <button
          type="button"
          className="pane-icon-btn"
          title="Refresh (r)"
          aria-label="Refresh"
          onClick={() => {
            onFocusPane();
            void pane.refresh();
          }}
          disabled={pane.blocked && !pane.error}
        >
          ⟳
        </button>
      </header>

      {filterOpen && (
        <div className="pane-filter">
          <span aria-hidden="true">/</span>
          <input
            autoFocus
            type="text"
            aria-label="Filter names"
            value={pane.filterText}
            onChange={(e) => pane.setFilterText(e.target.value)}
            onKeyDown={(e) => {
              e.stopPropagation();
              if (e.key === "Escape") {
                e.preventDefault();
                pane.setFilterText("");
                onFilterClose();
                (listRef.current ?? paneRef.current)?.focus();
              } else if (e.key === "Enter") {
                e.preventDefault();
                onFilterClose();
                (listRef.current ?? paneRef.current)?.focus();
              }
            }}
            onBlur={onFilterClose}
          />
        </div>
      )}

      {pane.filterText !== "" && (
        <div className="pane-filter-chip" role="status">
          <span>Filter: {pane.filterText}</span>
          <button type="button" className="pane-action" aria-label="Clear filter" onClick={() => {
            pane.setFilterText("");
            (listRef.current ?? paneRef.current)?.focus();
          }}>Clear</button>
        </div>
      )}

      {pane.truncated && !pane.error && (
        <div className="pane-notice pane-partial" role="status">
          <span>Partial results: this folder has more items than can be displayed. Open a subfolder or enter a more specific folder path; filtering only searches the displayed items.</span>
          <button type="button" className="pane-action" onClick={() => pane.setPathEditing(true)}>Edit folder path</button>
        </div>
      )}

      {writesBlocked && (
        <div className="pane-notice" role="status">
          Remote writes unavailable: browse and pull only until this host/account's safety capability is proven.
        </div>
      )}

      {pane.error ? (
        <ErrorPane
          error={pane.error}
          machineName={machines.find((m) => m.host === failedTarget)?.name ?? failedTarget}
          failedRequest={failed}
          loading={pane.loading}
          onRetry={() => {
            paneRef.current?.focus();
            if (failed) void pane.load(failed.target, failed.path);
          }}
          onReturn={pane.loadedTarget && pane.loadedPath ? () => {
            paneRef.current?.focus();
            void pane.load(pane.loadedTarget, pane.loadedPath, pane.loadedUser);
          } : undefined}
          onChangeUser={() => onChangeUser(failedTarget)}
          showChangeUser={
            failedTarget !== "local" &&
            (pane.error.kind === "auth" ||
              pane.error.kind === "account" ||
              pane.error.kind === "hostkey" ||
              pane.error.kind === "unreachable" ||
              pane.error.kind === "denied")
          }
        />
      ) : (
        <div
          className="pane-list"
          ref={listRef}
          role="listbox"
          aria-multiselectable="true"
          aria-label={`Files on ${pane.target}`}
          aria-activedescendant={totalRows > 0 ? `${optionId}-${activeCursor}` : undefined}
          aria-busy={pane.loading}
          tabIndex={0}
          onFocus={onFocusPane}
          onScroll={virtualized ? (e) => setScrollTop(e.currentTarget.scrollTop) : undefined}
        >
          {pane.loading && <div className="pane-loading" aria-hidden="true">Loading…</div>}
          {!pane.loading && entryCount === 0 && (
            <div className="pane-empty">{pane.filterText !== "" ? "No items match filter" : "This folder is empty"}</div>
          )}
          {virtualized && renderedIndices ? (
            <div
              className="pane-virtual-spacer"
              style={{ height: totalRows * PANE_ROW_HEIGHT, position: "relative" }}
            >
              {renderedIndices.map((i) => renderRow(pane.rows[i], i, true))}
            </div>
          ) : (
            pane.rows.map((row, i) => renderRow(row, i, false))
          )}
        </div>
      )}

      <footer className="pane-footer">
        <span>
          {entryCount} {entryCount === 1 ? "item" : "items"}
          {pane.marks.size > 0 && ` · ${pane.marks.size} marked`}
        </span>
        {pane.skipped > 0 && (
          <span className="footer-skipped" title="Names that can't be read safely (control characters, duplicates, or non-UTF-8)">
            {pane.skipped} hidden from listing
          </span>
        )}
        {pane.loadedUser && pane.target !== "local" && (
          <span className="footer-user">{pane.loadedUser}@</span>
        )}
        {writesBlocked && (
          <span className="footer-ro">read-only</span>
        )}
        <span className="pane-actions">
          <button type="button" className="pane-action" onClick={() => { onFocusPane(); onMkdir(); }} disabled={!writable} title="New folder (n)">
            New folder
          </button>
          <button type="button" className="pane-action" onClick={() => { onFocusPane(); onRename(); }} disabled={!writable || pane.selection.length !== 1} title="Rename (R)">
            Rename
          </button>
          <button type="button" className="pane-action danger" onClick={() => { onFocusPane(); onDelete(); }} disabled={!writable || pane.selection.length === 0} title="Delete (D)">
            Delete
          </button>
        </span>
      </footer>
    </section>
  );
}

export const FilePane = memo(FilePaneImpl);

/** Kind-specific error pane (FilePane.qml:732-808 port). */
export function ErrorPane({
  error,
  machineName,
  failedRequest,
  loading = false,
  onRetry,
  onReturn,
  onChangeUser,
  showChangeUser,
}: {
  error: BrowserError;
  machineName: string;
  failedRequest?: PaneEndpoint | null;
  loading?: boolean;
  onRetry: () => void;
  onReturn?: () => void;
  onChangeUser: () => void;
  showChangeUser: boolean;
}) {
  let title = "Can't show this folder";
  if (error.kind === "auth") title = `Sign-in refused by ${machineName}`;
  else if (error.kind === "unreachable") title = `Can't reach ${machineName}`;
  else if (error.kind === "hostkey") title = `Security: ${machineName}'s host key changed`;
  else if (error.kind === "account") title = "Account problem";
  else if (error.kind === "denied") title = "Permission denied";
  else if (error.kind === "notfound") title = "Folder not found";

  return (
    <div className="pane-error" role="alert" data-kind={error.kind} aria-busy={loading}>
      <div className="pane-error-icon" aria-hidden="true">⚠</div>
      <p className="pane-error-title">{title}</p>
      <p className="pane-error-message">{error.message}</p>
      {failedRequest && (
        <p className="pane-error-location">
          {failedRequest.user ? `${failedRequest.user}@` : failedRequest.target === "local" ? "" : "Default account · "}{failedRequest.target}:{failedRequest.path || "~ (home folder)"}
        </p>
      )}
      {error.kind === "hostkey" && (
        <p className="pane-error-hint">
          The key this machine presents no longer matches the one you accepted.
          Refusing to connect is intentional — verify the change out of band
          before trusting it, then remove the old pin via Known hosts in the
          toolbar and reconnect.
        </p>
      )}
      <div className="pane-error-actions">
        {showChangeUser && (
          <button type="button" className="btn-secondary" disabled={loading} onClick={onChangeUser}>
            Change user
          </button>
        )}
        <button type="button" className="btn-primary" disabled={loading} onClick={onRetry}>
          Retry
        </button>
        {onReturn && (
          <button type="button" className="btn-secondary" disabled={loading} onClick={onReturn}>
            Return to previous folder
          </button>
        )}
      </div>
    </div>
  );
}
