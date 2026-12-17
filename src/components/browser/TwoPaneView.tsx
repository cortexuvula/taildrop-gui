/**
 * TwoPaneView — the Files view: two FilePanes, center toolbar, keyboard
 * router (port of App.qml:435-490), dialog host with SCOPE-LOCK capture +
 * revalidation (App.qml:371-383 — blocker-level invariant), status line
 * with 6 s auto-clear (App.qml:114-120), and the copy queue.
 *
 * Copy direction: the ACTIVE pane is the source, the other is the
 * destination (plugin "c" behavior); toolbar buttons make both directions
 * explicit. Windows writes require host/account-scoped agent proof; the
 * server independently revalidates every write.
 */
import { useCallback, useEffect, useMemo, useRef, useState, type MutableRefObject } from "react";
import type { CopyJobSnapshot, CopyRequest } from "../../types/browser";
import { LOCAL_TARGET } from "../../types/browser";
import { useBrowserHosts } from "../../hooks/useBrowserHosts";
import { useBrowserPane, type BrowserPane, type PaneEndpoint } from "../../hooks/useBrowserPane";
import { useBrowserTransfers } from "../../hooks/useBrowserTransfers";
import * as api from "../../lib/browser/api";
import {
  canWriteTo,
  toBrowserError,
} from "../../lib/browser/guards";
import { join as joinPath } from "../../lib/browser/paths";
import { FilePane } from "./FilePane";
import { TransferQueue } from "./TransferQueue";
import { ConfirmDialog, HelpDialog, KnownHostsDialog, NameDialog } from "./dialogs";

type PaneId = "left" | "right";

/** Context captured when a dialog opens; revalidated on confirm. */
interface DialogScope {
  target: string;
  path: string;
  user: string | null;
}

/** The same exact endpoint check applies to both ends of Replace. */
function endpointMatches(p: BrowserPane, { target, path, user }: DialogScope): boolean {
  return p.loadedTarget === target && p.loadedPath === path &&
    (p.loadedUser ?? null) === (user ?? null);
}

function listingReady(p: BrowserPane): boolean {
  return !p.loading && !p.error && !p.blocked && !!p.loadedTarget &&
    p.target === p.loadedTarget && p.path === p.loadedPath &&
    p.currentNavGen() === p.listingGeneration;
}

type DialogState =
  | { kind: "mkdir"; paneId: PaneId; scope: DialogScope }
  | { kind: "rename"; paneId: PaneId; scope: DialogScope; name: string }
  | { kind: "delete"; paneId: PaneId; scope: DialogScope; names: string[] }
  | { kind: "user"; paneId: PaneId; host: string; initial: string }
  | { kind: "help" }
  | { kind: "hosts" }
  | {
      kind: "replace";
      job: CopyJobSnapshot;
      dstPaneId: PaneId;
      dstScope: DialogScope;
      srcPaneId: PaneId;
    };

export interface TwoPaneViewProps {
  /** Keep mounted but hidden when the Send tab is active so pane state persists. */
  hidden?: boolean;
  /** Sidebar selection seeds the RIGHT pane (report §7.3). */
  seedSelectionRevision?: number;
  seedPeer?: {
    id: string;
    hostname: string;
    dns_name: string;
    ips: string[];
  } | null;
}

interface TransferQueueBridge {
  startCopy: (req: CopyRequest) => Promise<number>;
  replaceJob: (job: CopyJobSnapshot) => Promise<number>;
}

/**
 * Isolated host for `useBrowserTransfers` (Holistic Finding #23):
 * 4 Hz progress events re-render only the queue strip, never `TwoPaneView` or
 * unchanged `FilePane`s.
 */
function TransferQueueHost({
  bridgeRef,
  nameFor,
  onReplace,
  onDestinationChanged,
}: {
  bridgeRef: MutableRefObject<TransferQueueBridge | null>;
  nameFor: (target: string) => string;
  onReplace: (job: CopyJobSnapshot) => void;
  onDestinationChanged: (endpoint: PaneEndpoint) => void;
}) {
  const transfers = useBrowserTransfers();
  const observedJobs = useRef(new Map<number, CopyJobSnapshot>());
  const startedJobIds = useRef(new Set<number>());
  const finishedJobIds = useRef(new Set<number>());
  const runningJobIds = useRef(new Set<number>());
  const onDestChangedRef = useRef(onDestinationChanged);
  onDestChangedRef.current = onDestinationChanged;

  const finishObservedJob = useCallback((job: CopyJobSnapshot) => {
    if (job.state === "queued" || job.state === "running" || finishedJobIds.current.has(job.id)) return;
    finishedJobIds.current.add(job.id);
    startedJobIds.current.delete(job.id);
    const changed = job.destinationChanged ?? (
      job.state === "done" || (job.state === "failed" && job.kind !== "exists") ||
      (job.state === "cancelled" && runningJobIds.current.has(job.id))
    );
    runningJobIds.current.delete(job.id);
    if (!changed) return;
    onDestChangedRef.current({
      target: job.request.dstTarget,
      path: job.request.dstDir,
      user: job.request.dstUser ?? null,
    });
  }, []);

  const trackStartedJob = useCallback((jobId: number) => {
    startedJobIds.current.add(jobId);
    const observed = observedJobs.current.get(jobId);
    if (observed) finishObservedJob(observed);
  }, [finishObservedJob]);

  useEffect(() => {
    for (const job of transfers.jobs) {
      const prior = observedJobs.current.get(job.id);
      if (job.state === "running") runningJobIds.current.add(job.id);
      if (startedJobIds.current.has(job.id) || prior?.state === "queued" || prior?.state === "running") {
        finishObservedJob(job);
      }
      observedJobs.current.set(job.id, job);
    }
  }, [transfers.jobs, finishObservedJob]);

  bridgeRef.current = {
    startCopy: (req) => transfers.startCopy(req, trackStartedJob),
    replaceJob: (job) => transfers.replaceJob(job, trackStartedJob),
  };

  return (
    <TransferQueue
      jobs={transfers.jobs}
      pendingCancels={transfers.pendingCancels}
      cancelErrors={transfers.cancelErrors}
      liveError={transfers.liveError}
      snapshotError={transfers.snapshotError}
      onRefresh={() => void transfers.resync()}
      nameFor={nameFor}
      onCancel={(id) => void transfers.cancel(id)}
      onReplace={onReplace}
      onDismiss={transfers.dismiss}
    />
  );
}

const STATUS_MS = 6000;

export function TwoPaneView({ hidden = false, seedPeer, seedSelectionRevision }: TwoPaneViewProps) {
  const hosts = useBrowserHosts();
  const transfersBridgeRef = useRef<TransferQueueBridge | null>(null);
  const [activePane, setActivePane] = useState<PaneId>("left");
  const [dialog, setDialog] = useState<DialogState | null>(null);
  const [status, setStatus] = useState<{ msg: string; isError: boolean } | null>(null);
  const [filterPane, setFilterPane] = useState<PaneId | null>(null);
  const statusTimer = useRef<number | null>(null);
  const rootRef = useRef<HTMLDivElement>(null);

  const notice = useCallback((msg: string, isError = false) => {
    setStatus({ msg, isError });
    if (statusTimer.current !== null) window.clearTimeout(statusTimer.current);
    statusTimer.current = window.setTimeout(() => {
      statusTimer.current = null;
      setStatus(null);
    }, STATUS_MS);
  }, []);

  useEffect(() => {
    return () => {
      if (statusTimer.current !== null) {
        window.clearTimeout(statusTimer.current);
        statusTimer.current = null;
      }
    };
  }, []);

  // Ensure no modal dialog stays open (holding inertness/Escape) when tabbed away.
  useEffect(() => {
    if (hidden) setDialog(null);
  }, [hidden]);

  const userFor = hosts.userFor;
  const machines = useMemo(() => hosts.machines(), [hosts.machines]);

  const left = useBrowserPane({
    initialTarget: LOCAL_TARGET,
    userFor,
    onNotice: notice,
  });
  const right = useBrowserPane({
    initialTarget: LOCAL_TARGET,
    userFor,
    onNotice: notice,
  });

  const paneById = useCallback(
    (id: PaneId): BrowserPane => (id === "left" ? left : right),
    [left, right],
  );
  const panesRef = useRef({ left, right });
  useEffect(() => { panesRef.current = { left, right }; }, [left, right]);
  const otherId = (id: PaneId): PaneId => (id === "left" ? "right" : "left");

  // Seed the right pane from the persisted last-remote (once, on config load).
  const rightSeeded = useRef(false);
  useEffect(() => {
    if (rightSeeded.current) return;
    if (hosts.loading) return;
    rightSeeded.current = true;
    const last = hosts.config.last;
    if (last && last !== LOCAL_TARGET) {
      right.setPaneTarget(last);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [hosts.loading, hosts.config.last]);

  // Sidebar peer selection seeds the right pane (match by hostname/dns/ip).
  const lastSeedSelection = useRef<string | number | null>(null);
  useEffect(() => {
    if (hidden) return;
    const selection = seedSelectionRevision ?? seedPeer?.id;
    if (!seedPeer || selection === lastSeedSelection.current) return;
    if (hosts.loading) return; // wait for peers, effect re-runs on load flip
    const match = machines.find(
      (p) =>
        !p.isSelf && p.browsable && (p.name === seedPeer.hostname ||
        (p.dns !== "" && p.dns.replace(/\.$/, "") === seedPeer.dns_name.replace(/\.$/, "")) ||
        (p.ip !== "" && seedPeer.ips.includes(p.ip))),
    );
    if (match) {
      lastSeedSelection.current = selection ?? null;
      right.setPaneTarget(match.host);
      void hosts.setLast(match.host);
      setActivePane("right");
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [hidden, seedPeer, seedSelectionRevision, hosts.loading, machines]);

  const handleDestinationChanged = useCallback((endpoint: PaneEndpoint) => {
    for (const pane of Object.values(panesRef.current)) pane.refreshBackground(endpoint);
  }, []);

  const nameFor = useCallback(
    (target: string): string => {
      if (target === LOCAL_TARGET) return "This computer";
      const m = machines.find((x) => x.host === target);
      return m?.name || target;
    },
    [machines],
  );

  const writableFor = useCallback((p: BrowserPane): boolean => {
    if (!listingReady(p)) return false;
    const peer = machines.find((m) => m.host === p.loadedTarget);
    // Unknown peer OS must not briefly enable Windows writes before probing.
    if (p.loadedTarget !== LOCAL_TARGET && !peer?.os && !p.probe) return false;
    return canWriteTo(p.loadedTarget, peer, p.probe?.winAgent === true, p.probeFlavor);
  }, [machines]);

  const requireWritable = useCallback((p: BrowserPane): boolean => {
    if (writableFor(p)) return true;
    if (!listingReady(p)) {
      notice("Wait for the folder to finish loading", true);
      return false;
    }
    notice(`Writes to ${nameFor(p.target)} are unavailable for this account — browse and pull only until safety capability is proven`, true);
    return false;
  }, [writableFor, nameFor, notice]);

  // ---- dialog openers (capture scope NOW) ----
  const scopeOf = (p: BrowserPane): DialogScope => ({
    target: p.loadedTarget,
    path: p.loadedPath,
    user: p.loadedUser,
  });

  const openMkdir = useCallback(
    (paneId: PaneId) => {
      const p = paneById(paneId);
      if (p.blocked || p.error || !requireWritable(p)) return;
      setDialog({ kind: "mkdir", paneId, scope: scopeOf(p) });
    },
    [paneById, requireWritable],
  );

  const openRename = useCallback(
    (paneId: PaneId) => {
      const p = paneById(paneId);
      if (p.blocked || p.error || !requireWritable(p)) return;
      if (p.selection.length !== 1) {
        notice("Select exactly one item to rename", true);
        return;
      }
      setDialog({ kind: "rename", paneId, scope: scopeOf(p), name: p.selection[0] });
    },
    [paneById, notice, requireWritable],
  );

  const openDelete = useCallback(
    (paneId: PaneId) => {
      const p = paneById(paneId);
      if (p.blocked || p.error || !requireWritable(p)) return;
      if (p.selection.length === 0) {
        notice("Nothing selected", true);
        return;
      }
      setDialog({ kind: "delete", paneId, scope: scopeOf(p), names: [...p.selection] });
    },
    [paneById, notice, requireWritable],
  );

  const openChangeUser = useCallback(
    (paneId: PaneId, host: string) => {
      if (host === LOCAL_TARGET) return;
      setDialog({
        kind: "user",
        paneId,
        host,
        initial: hosts.userFor(host) ?? "",
      });
    },
    [hosts],
  );

  const openReplace = useCallback(
    (job: CopyJobSnapshot) => {
      // The replace dialog acts through the panes it was opened over:
      // dst pane must still show the destination folder; the SOURCE pane
      // must still sit on the job's source (App.qml replace staleness).
      const req = job.request;
      const dstScope = { target: req.dstTarget, path: req.dstDir, user: req.dstUser ?? null };
      const srcScope = { target: req.srcTarget, path: req.srcDir, user: req.srcUser ?? null };
      const dstIdx = (["left", "right"] as const).find((id) => {
        const p = paneById(id);
        return listingReady(p) && endpointMatches(p, dstScope);
      });
      const srcIdx = (["left", "right"] as const).find((id) => {
        const p = paneById(id);
        return listingReady(p) && endpointMatches(p, srcScope);
      });
      if (!dstIdx || !srcIdx || !job.names?.length) {
        notice("That dialog no longer applies — its folder isn't open anymore", true);
        return;
      }
      setDialog({
        kind: "replace",
        job,
        dstPaneId: dstIdx,
        dstScope,
        srcPaneId: srcIdx,
      });
    },
    [paneById, notice],
  );

  // ---- scope revalidation (the blocker-level invariant) ----
  const scopeStale = (paneId: PaneId, scope: DialogScope): boolean => {
    const p = paneById(paneId);
    return !listingReady(p) || !endpointMatches(p, scope);
  };

  const closeDialog = useCallback(() => setDialog(null), []);

  // ---- confirmed actions (all revalidate, then act, then reload) ----
  const confirmDialog = (value?: string) => {
    if (!dialog) return;
    const d = dialog;
    setDialog(null);
    if (d.kind === "user") {
      const user = (value ?? "").trim();
      const original = paneById(d.paneId);
      const startNavGen = original.currentNavGen();
      void hosts
        .setUser(d.host, user === "" ? null : user)
        .then(() => {
          notice(
            user === ""
              ? `Using the default account for ${d.host}`
              : `Account for ${d.host} set to ${user}`,
          );
          const p = panesRef.current[d.paneId];
          if (p.currentNavGen() === startNavGen && p.target === d.host) {
            // Load "" so the server resolves the new account's own home folder
            // instead of retrying the previous user's private directory.
            void p.load(d.host, "", user === "" ? null : user);
          }
        })
        .catch((e) => notice(toBrowserError(e).message, true));
      return;
    }
    if (d.kind === "replace") {
      // Revalidate BOTH ends against the job request (App.qml replace path).
      const src = paneById(d.srcPaneId);
      const req = d.job.request;
      const dst = paneById(d.dstPaneId);
      const stale = !listingReady(src) || !listingReady(dst) ||
        !endpointMatches(src, { target: req.srcTarget, path: req.srcDir, user: req.srcUser ?? null }) ||
        !endpointMatches(dst, { target: req.dstTarget, path: req.dstDir, user: req.dstUser ?? null });
      if (stale) {
        notice("That dialog no longer applies — a folder moved", true);
        return;
      }
      if (!requireWritable(paneById(d.dstPaneId))) return;
      const bridge = transfersBridgeRef.current;
      if (!bridge) return;
      // Audit Bug #22: snapshot source endpoint + nav/selection revisions so
      // Replace completion only clears marks if the pane did not move or change
      // selection while the RPC was in flight.
      const srcPaneId = d.srcPaneId;
      const srcSnap = {
        target: src.loadedTarget || src.target,
        path: src.loadedPath || src.path,
        navGen: src.currentNavGen(),
        selRev: src.currentSelectionRev(),
      };
      void bridge
        .replaceJob(d.job)
        .then(() => {
          const cur = panesRef.current[srcPaneId];
          if (
            cur.currentNavGen() === srcSnap.navGen &&
            cur.currentSelectionRev() === srcSnap.selRev &&
            (cur.loadedTarget || cur.target) === srcSnap.target &&
            (cur.loadedPath || cur.path) === srcSnap.path
          ) {
            cur.clearMarks();
          }
          notice("Replace queued");
        })
        .catch((e) => notice(toBrowserError(e).message, true));
      return;
    }
    // help / hosts dialogs close on their own (no confirm path) — never reach
    // the scope-stale revalidation below, which needs paneId/scope.
    if (d.kind === "help" || d.kind === "hosts") return;
    // mkdir / rename / delete: pane must still sit where the dialog opened.
    if (scopeStale(d.paneId, d.scope)) {
      notice("That dialog no longer applies — the folder changed", true);
      return;
    }
    const p = paneById(d.paneId);
    if (!requireWritable(p)) return;
    const asUser = d.scope.user;
    const startNavGen = p.currentNavGen();
    const stillCurrent = () => {
      const current = panesRef.current[d.paneId];
      return current.currentNavGen() === startNavGen && listingReady(current) && endpointMatches(current, d.scope);
    };
    if (d.kind === "mkdir") {
      const name = (value ?? "").trim();
      void api
        .browserMkdir(d.scope.target, joinPath(d.scope.path, name), asUser)
        .then(() => {
          panesRef.current[otherId(d.paneId)].refreshBackground(d.scope);
          if (!stillCurrent()) return;
          p.setSelectAfterLoad(name);
          return p.load(d.scope.target, d.scope.path, asUser);
        })
        .catch((e) => notice(toBrowserError(e).message, true));
    } else if (d.kind === "rename") {
      const next = (value ?? "").trim();
      void api
        .browserRename(
          d.scope.target,
          joinPath(d.scope.path, d.name),
          joinPath(d.scope.path, next),
          asUser,
        )
        .then(() => {
          panesRef.current[otherId(d.paneId)].refreshBackground(d.scope);
          if (!stillCurrent()) return;
          p.setSelectAfterLoad(next);
          return p.load(d.scope.target, d.scope.path, asUser);
        })
        .catch((e) => notice(toBrowserError(e).message, true));
    } else if (d.kind === "delete") {
      const full = d.names.map((n) => joinPath(d.scope.path, n));
      const startSelRev = p.currentSelectionRev();
      void api
        .browserDelete(d.scope.target, full, asUser)
        .then((out) => {
          panesRef.current[otherId(d.paneId)].refreshBackground(d.scope);
          const cur = panesRef.current[d.paneId];
          if (stillCurrent() && cur.currentSelectionRev() === startSelRev) {
            cur.clearMarks();
          }
          notice(
            out.trashed
              ? `Moved ${out.done} ${out.done === 1 ? "item" : "items"} to Trash`
              : `Deleted ${out.done} ${out.done === 1 ? "item" : "items"}`,
          );
          if (stillCurrent()) cur.refreshBackground(d.scope);
        })
        .catch((e) => {
          const err = toBrowserError(e);
          notice(err.message, true);
          // Partial progress: refresh both panes without wiping newer marks.
          panesRef.current[otherId(d.paneId)].refreshBackground(d.scope);
          if (stillCurrent()) panesRef.current[d.paneId].refreshBackground(d.scope);
        });
    }
  };

  // ---- copy (active pane → other) ----
  const copyFrom = useCallback(
    (srcId: PaneId) => {
      const src = paneById(srcId);
      const dst = paneById(otherId(srcId));
      if (!listingReady(src)) {
        notice("Wait for a current, error-free source listing", true);
        return;
      }
      if (dst.blocked || dst.error) {
        notice("Fix the destination pane's error first", true);
        return;
      }
      if (!listingReady(dst)) {
        notice("Wait for the folder to finish loading", true);
        return;
      }
      if (src.selection.length === 0) {
        notice("Nothing selected", true);
        return;
      }
      const srcTarget = src.loadedTarget || src.target;
      const dstTarget = dst.loadedTarget || dst.target;
      // S-3 (Codie M2a): instant UI mirror of the engine's same-host-two-
      // account refusal — one connection can't be two accounts. The engine
      // preflight (transfer/mod.rs) + queue row stay the authoritative path.
      if (
        srcTarget === dstTarget &&
        srcTarget !== LOCAL_TARGET &&
        (src.loadedUser ?? null) !== (dst.loadedUser ?? null)
      ) {
        notice(
          `${nameFor(srcTarget)} is shown as two different accounts (${src.loadedUser ?? ""} and ${dst.loadedUser ?? ""}) — a copy needs one account for both sides`,
          true,
        );
        return;
      }
      // M2a: remote→remote is ALLOWED — the engine streams it through the
      // app on two independent sessions (the M1 B5 mirror refusal is gone;
      // the server preflight still enforces same-host-two-account and
      // Windows capability checks authoritatively).
      if (!requireWritable(dst)) return;
      if (
        src.loadedTarget === dstTarget &&
        src.loadedPath === (dst.loadedPath || dst.path)
      ) {
        notice("Source and destination are the same folder", true);
        return;
      }
      const req: CopyRequest = {
        srcTarget,
        srcUser: src.loadedUser,
        srcDir: src.loadedPath || src.path,
        dstTarget,
        dstUser: dst.loadedUser,
        dstDir: dst.loadedPath || dst.path,
        names: [...src.selection],
        replace: false,
      };
      const bridge = transfersBridgeRef.current;
      if (!bridge) return;
      // Audit Bug #22: snapshot source endpoint + nav/selection revisions so
      // copy queuing only clears marks if the pane did not navigate or change
      // selection while the RPC was in flight.
      const srcSnap = {
        target: srcTarget,
        path: req.srcDir,
        navGen: src.currentNavGen(),
        selRev: src.currentSelectionRev(),
      };
      void bridge
        .startCopy(req)
        .then(() => {
          const cur = panesRef.current[srcId];
          if (
            cur.currentNavGen() === srcSnap.navGen &&
            cur.currentSelectionRev() === srcSnap.selRev &&
            (cur.loadedTarget || cur.target) === srcSnap.target &&
            (cur.loadedPath || cur.path) === srcSnap.path
          ) {
            cur.clearMarks();
          }
          notice(
            `Queued ${req.names.length} ${req.names.length === 1 ? "item" : "items"} → ${nameFor(dstTarget)}`,
          );
        })
        .catch((e) => notice(toBrowserError(e).message, true));
    },
    [paneById, requireWritable, nameFor, notice],
  );

  // ---- keyboard router (App.qml:435-490 port) ----
  const handleKeyDown = (e: React.KeyboardEvent) => {
    if (hidden) return; // inactive tab must never react to shortcuts
    if (dialog) return; // dialogs own their keys
    const t = e.target as HTMLElement;
    if (e.defaultPrevented || t.closest('.machine-picker, .machine-popover, .browser-overlay')) return;
    if (t.closest('input, textarea, select, [contenteditable]:not([contenteditable="false"])')) return;
    const focusedId = t.closest<HTMLElement>('.file-pane')?.dataset.paneId as PaneId | undefined;
    const paneId = focusedId ?? activePane;
    const v = paneById(paneId);
    const key = e.key;

    if (key === "Tab") return; // lists participate in the native control order
    if (key === "F6" && !e.ctrlKey && !e.metaKey && !e.altKey) {
      e.preventDefault();
      const next = otherId(paneId);
      setActivePane(next);
      const pane = rootRef.current?.querySelector<HTMLElement>(`.file-pane[data-pane-id="${next}"]`);
      (pane?.querySelector<HTMLElement>('.pane-list') ?? pane)?.focus();
      return;
    }
    // File actions must never replace native button/link activation. A plain
    // pane container also accepts shortcuts for programmatic focus recovery.
    if (t.closest('button, a, summary, [role="button"], [role="combobox"], [role="menuitem"]')) return;
    if (!t.closest('.pane-list') && !t.matches('.file-pane')) return;
    if (key === "Escape") {
      // Cascade: marks → filter → status (App.qml:455-460).
      if (v.marks.size > 0) v.clearMarks();
      else if (v.filterText !== "" || filterPane === paneId) {
        v.setFilterText("");
        setFilterPane((current) => current === paneId ? null : current);
      } else if (status) setStatus(null);
      return;
    }
    if (e.ctrlKey || e.metaKey) {
      if (key === "a" || key === "A") {
        e.preventDefault();
        v.markAll();
      } else if (key === "l" || key === "L") {
        e.preventDefault();
        v.setPathEditing(true);
      } else if (key === "r" || key === "R") {
        e.preventDefault();
        void v.refresh();
        void hosts.refresh();
      } else if (key === "h" || key === "H") {
        e.preventDefault();
        v.setHidden();
      }
      return;
    }
    if (e.altKey) return;

    switch (key) {
      case "ArrowDown":
      case "j":
        e.preventDefault();
        v.moveCursor(1);
        break;
      case "ArrowUp":
      case "k":
        e.preventDefault();
        v.moveCursor(-1);
        break;
      case "PageDown":
        e.preventDefault();
        v.moveCursor(10);
        break;
      case "PageUp":
        e.preventDefault();
        v.moveCursor(-10);
        break;
      case "Home":
      case "g":
        e.preventDefault();
        v.setCursor(0);
        break;
      case "End":
      case "G":
        e.preventDefault();
        v.setCursor(Math.max(0, v.rows.length - 1));
        break;
      case "Enter":
      case "ArrowRight":
      case "l":
        e.preventDefault();
        if (v.cursorRow) v.activateRow(v.cursorRow);
        break;
      case "Backspace":
      case "ArrowLeft":
      case "h":
        e.preventDefault();
        v.goUp();
        break;
      case " ":
      case "Insert":
        e.preventDefault();
        v.toggleMarkAtCursor(true);
        break;
      case "F5":
      case "c":
      case "y":
        e.preventDefault();
        copyFrom(paneId);
        break;
      case "F7":
      case "n":
        e.preventDefault();
        openMkdir(paneId);
        break;
      case "F2":
      case "R":
        e.preventDefault();
        openRename(paneId);
        break;
      case "Delete":
      case "F8":
      case "D":
        e.preventDefault();
        openDelete(paneId);
        break;
      case "r":
        e.preventDefault();
        void v.refresh();
        break;
      case "o": {
        e.preventDefault();
        const row = v.cursorRow;
        if (listingReady(v) && row && row.rowKind === "entry" && row.entry.type === "file") {
          void api
            .browserOpen(v.loadedTarget, v.fullPath(row.entry.name), v.loadedUser)
            .catch((err) => notice(toBrowserError(err).message, true));
        }
        break;
      }
      case ".":
        e.preventDefault();
        v.setHidden();
        break;
      case "s":
        e.preventDefault();
        v.cycleSort();
        break;
      case "m": {
        e.preventDefault();
        const btn = rootRef.current?.querySelector<HTMLButtonElement>(
          `.file-pane[data-pane-id="${paneId}"] .machine-picker-button`,
        );
        btn?.focus();
        btn?.click();
        break;
      }
      case "~":
        e.preventDefault();
        v.goHome();
        break;
      case "/":
        e.preventDefault();
        setFilterPane(paneId);
        break;
      case "=": {
        e.preventDefault();
        const other = paneById(otherId(paneId));
        other.setPaneTarget(v.loadedTarget || v.target, v.loadedPath || v.path);
        break;
      }
      case "?":
      case "F1":
        // M2a: help overlay (plugin App.qml:487 — "?" or F1).
        e.preventDefault();
        setDialog({ kind: "help" });
        break;
      default:
        break;
    }
  };

  const setLast = hosts.setLast;
  const onFocusLeft = useCallback(() => setActivePane("left"), []);
  const onFocusRight = useCallback(() => setActivePane("right"), []);
  const onPickLeft = useCallback((host: string) => {
    panesRef.current.left.setPaneTarget(host);
    if (host !== LOCAL_TARGET) void setLast(host);
  }, [setLast]);
  const onPickRight = useCallback((host: string) => {
    panesRef.current.right.setPaneTarget(host);
    if (host !== LOCAL_TARGET) void setLast(host);
  }, [setLast]);
  const onChangeUserLeft = useCallback((host: string) => openChangeUser("left", host), [openChangeUser]);
  const onChangeUserRight = useCallback((host: string) => openChangeUser("right", host), [openChangeUser]);
  const onMkdirLeft = useCallback(() => openMkdir("left"), [openMkdir]);
  const onMkdirRight = useCallback(() => openMkdir("right"), [openMkdir]);
  const onRenameLeft = useCallback(() => openRename("left"), [openRename]);
  const onRenameRight = useCallback(() => openRename("right"), [openRename]);
  const onDeleteLeft = useCallback(() => openDelete("left"), [openDelete]);
  const onDeleteRight = useCallback(() => openDelete("right"), [openDelete]);
  const onFilterCloseLeft = useCallback(() => setFilterPane((f) => (f === "left" ? null : f)), []);
  const onFilterCloseRight = useCallback(() => setFilterPane((f) => (f === "right" ? null : f)), []);

  const leftWritable = writableFor(left);
  const rightWritable = writableFor(right);

  return (
    <div
      className="browser-view"
      hidden={hidden}
      ref={rootRef}
      onKeyDown={handleKeyDown}
      data-testid="browser-view"
    >
      {hosts.error && (
        <div className="status-error" role="alert">
          Couldn't refresh machines or accounts: {hosts.error}{" "}
          <button type="button" onClick={() => void hosts.refresh()}>Retry discovery</button>
        </div>
      )}
      <div className="browser-panes">
        <FilePane
          paneId="left"
          viewHidden={hidden}
          pane={left}
          machines={machines}
          active={activePane === "left"}
          writable={leftWritable}
          userFor={userFor}
          onFocusPane={onFocusLeft}
          onPickMachine={onPickLeft}
          onChangeUser={onChangeUserLeft}
          onMkdir={onMkdirLeft}
          onRename={onRenameLeft}
          onDelete={onDeleteLeft}
          filterOpen={filterPane === "left"}
          onFilterClose={onFilterCloseLeft}
        />
        <div className="browser-toolbar" role="toolbar" aria-label="Copy direction">
          <button
            type="button"
            className="toolbar-btn"
            title="Copy from left to right (c with left active)"
            disabled={!listingReady(left) || !rightWritable}
            onClick={() => copyFrom("left")}
          >
            Copy →
          </button>
          <button
            type="button"
            className="toolbar-btn"
            title="Copy from right to left"
            disabled={!listingReady(right) || !leftWritable}
            onClick={() => copyFrom("right")}
          >
            ← Copy
          </button>
          <button
            type="button"
            className="toolbar-btn"
            data-testid="known-hosts-button"
            title="Manage pinned host keys"
            onClick={() => setDialog({ kind: "hosts" })}
          >
            Known hosts
          </button>
        </div>
        <FilePane
          paneId="right"
          viewHidden={hidden}
          pane={right}
          machines={machines}
          active={activePane === "right"}
          writable={rightWritable}
          userFor={userFor}
          onFocusPane={onFocusRight}
          onPickMachine={onPickRight}
          onChangeUser={onChangeUserRight}
          onMkdir={onMkdirRight}
          onRename={onRenameRight}
          onDelete={onDeleteRight}
          filterOpen={filterPane === "right"}
          onFilterClose={onFilterCloseRight}
        />
      </div>

      <div className="browser-status" role="status" aria-live="polite">
        {status && <span className={status.isError ? "status-error" : "status-ok"}>{status.msg}</span>}
      </div>

      <TransferQueueHost
        bridgeRef={transfersBridgeRef}
        nameFor={nameFor}
        onReplace={openReplace}
        onDestinationChanged={handleDestinationChanged}
      />

      {dialog?.kind === "mkdir" && (
        <NameDialog
          title="New folder"
          initial=""
          confirmLabel="Create"
          placeholder="Folder name"
          onConfirm={(v) => confirmDialog(v)}
          onClose={closeDialog}
        />
      )}
      {dialog?.kind === "rename" && (
        <NameDialog
          title={`Rename "${dialog.name}"`}
          initial={dialog.name}
          confirmLabel="Rename"
          onConfirm={(v) => confirmDialog(v)}
          onClose={closeDialog}
        />
      )}
      {dialog?.kind === "user" && (
        <NameDialog
          title={`Account on ${dialog.host}`}
          initial={dialog.initial}
          confirmLabel="Save"
          allowEmpty
          placeholder="empty = default account"
          onConfirm={(v) => confirmDialog(v)}
          onClose={closeDialog}
        />
      )}
      {dialog?.kind === "delete" && (
        <ConfirmDialog
          title={`Delete ${dialog.names.length} ${dialog.names.length === 1 ? "item" : "items"}?`}
          body={
            dialog.scope.target === LOCAL_TARGET
              ? `${dialog.names.slice(0, 3).join(", ")}${dialog.names.length > 3 ? ` +${dialog.names.length - 3} more` : ""} will be moved to the Trash. You can restore them from there.`
              : `${dialog.names.slice(0, 3).join(", ")}${dialog.names.length > 3 ? ` +${dialog.names.length - 3} more` : ""} will be PERMANENTLY deleted on ${nameFor(dialog.scope.target)}. This cannot be undone.`
          }
          confirmLabel="Delete"
          danger
          onConfirm={() => confirmDialog()}
          onClose={closeDialog}
        />
      )}
      {dialog?.kind === "help" && <HelpDialog onClose={closeDialog} />}
      {dialog?.kind === "hosts" && <KnownHostsDialog onClose={closeDialog} />}
      {dialog?.kind === "replace" && (
        <ConfirmDialog
          title="Replace existing items?"
          body={`${
            dialog.job.names?.length
              ? dialog.job.names.slice(0, 3).join(", ") +
                (dialog.job.names.length > 3 ? ` +${dialog.job.names.length - 3} more` : "")
              : dialog.job.label
          } already exist in ${dialog.job.request.dstUser ? `${dialog.job.request.dstUser}@` : ""}${nameFor(dialog.job.request.dstTarget)}:${
            dialog.job.request.dstDir
          }. Replacing overwrites them — for folders, matching files inside are replaced and the rest merged.`}
          confirmLabel="Replace"
          danger
          onConfirm={() => confirmDialog()}
          onClose={closeDialog}
        />
      )}
    </div>
  );
}
